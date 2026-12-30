#!/usr/bin/env python3
"""Live optional-adapter palette smoke on owned X11/D-Bus/XDG surfaces.

Reuses probe.py's bounded traversal and independent GTK callback control.
No speech, text-range editing, physical presentation or Wayland claim.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

import probe


def photo_fixture(path, container, model="Fixture Camera", color=(226, 20, 25)):
    from PIL import Image, ImageCms, TiffImagePlugin

    exif = Image.Exif()
    exif[271] = "Fixture"
    exif[272] = model
    exif[274] = 6
    exif[34665] = {
        36867: "2024:02:29 08:09:10", 36881: "+11:00", 37521: "125", 42036: "35 mm",
    }
    exif[34853] = {
        1: "S", 2: tuple(TiffImagePlugin.IFDRational(x) for x in (33, 51, 30)),
        3: "E", 4: tuple(TiffImagePlugin.IFDRational(x) for x in (151, 12, 53)),
    }
    profile = ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes()
    Image.new("RGB", (400, 200), color).save(
        path, container, exif=exif, icc_profile=profile)
    return len(profile)



def empty_photo_result(root, paths, roles):
    """Require one fresh complete empty dialog with no known result controls."""
    requested = {path.name: {roles.PUSH_BUTTON} for path in paths}
    requested['搜索图片'] = {roles.DIALOG}
    nodes = probe.named_many(root, requested, fresh=True)
    dialog = nodes.pop('搜索图片', None)
    if dialog is not None and not nodes and dialog.get_description() == '0 项匹配 · 已检查 4/4':
        return dialog
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--evidence-dir', type=Path, required=True)
    parser.add_argument('--image-metadata', action='store_true')
    parser.add_argument('--image-search', action='store_true')
    parser.add_argument('--under-bus', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix='jwm-atspi-bus-') as directory:
            env = dict(os.environ, GIO_USE_VFS='local')
            env.pop('AT_SPI_BUS_ADDRESS', None)
            for key in ('HOME', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME',
                        'XDG_STATE_HOME', 'XDG_RUNTIME_DIR'):
                path = Path(directory) / key
                path.mkdir(mode=0o700)
                env[key] = str(path)
            return subprocess.call(['dbus-run-session', '--', sys.executable, __file__,
                                    *sys.argv[1:], '--under-bus'], env=env)
    import gi
    gi.require_version('Atspi', '2.0')
    gi.require_version('GdkPixbuf', '2.0')
    from gi.repository import Atspi, Gio, GLib, GdkPixbuf
    args.evidence_dir.mkdir(parents=True, exist_ok=True)
    processes = []
    with tempfile.TemporaryDirectory(prefix='jwm-palette-atspi-') as directory:
        work = Path(directory)
        env = dict(os.environ)
        for name in ('WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'NO_AT_BRIDGE',
                     'AT_SPI_BUS_ADDRESS', 'GTK_MODULES', 'GTK_A11Y'):
            env.pop(name, None)
        for name, key in [('home', 'HOME'), ('data', 'XDG_DATA_HOME'),
                          ('config', 'XDG_CONFIG_HOME'), ('cache', 'XDG_CACHE_HOME'),
                          ('state', 'XDG_STATE_HOME'), ('run', 'XDG_RUNTIME_DIR')]:
            (work / name).mkdir(mode=0o700)
            env[key] = str(work / name)
        env.update(JWM_ATSPI_ISOLATED='1', GSETTINGS_BACKEND='memory',
                   WINIT_UNIX_BACKEND='x11', GDK_BACKEND='x11', XDG_SESSION_TYPE='x11')
        log = (args.evidence_dir / 'processes.log').open('w')
        read_fd, write_fd = os.pipe()
        server = subprocess.Popen(['Xvfb', '-displayfd', str(write_fd), '-screen', '0',
                                   '1280x900x24', '-nolisten', 'tcp'], pass_fds=(write_fd,),
                                  stdout=log, stderr=log)
        processes.append(server)
        os.close(write_fd)
        with os.fdopen(read_fd) as stream:
            env['DISPLAY'] = ':' + stream.readline().strip()
        # AT-SPI's client must use the same isolated display and runtime.
        os.environ.update(env)

        def cmd(*parts):
            return subprocess.check_output(parts, env=env, text=True).strip()

        def launch(*parts):
            child = subprocess.Popen(parts, env=env, stdout=log, stderr=log)
            processes.append(child)
            return child

        def application(pid):
            desktop = Atspi.get_desktop(0)
            desktop.clear_cache()
            return next((node for node in probe.children(desktop)
                         if node.get_process_id() == pid), None)

        def find(pid, label, roles):
            try:
                return probe.named(application(pid), label, roles, fresh=True)
            except probe.TreeTransition:
                return None
            except GLib.Error as error:
                if probe.retired_atspi_node(error):
                    return None
                raise

        def required(get, description):
            result = probe.wait(get, 10)
            if result is None:
                raise probe.ProbeError(description)
            return result

        def window(pid):
            try:
                ids = cmd('xdotool', 'search', '--onlyvisible', '--pid', str(pid)).splitlines()
                return ids[0] if len(ids) == 1 else None
            except subprocess.CalledProcessError:
                return None

        def send(wid, *parts):
            if cmd('xdotool', 'getwindowfocus') != wid:
                raise probe.ProbeError('owned-window-lost-focus')
            cmd('xdotool', *parts)

        def capture(wid, name):
            path = args.evidence_dir / name
            cmd('import', '-window', wid, str(path))
            return GdkPixbuf.Pixbuf.new_from_file(str(path))

        def bounds(wid):
            pix = capture(wid, 'viewer-current.png')
            pixels, stride, channels = pix.get_pixels(), pix.get_rowstride(), pix.get_n_channels()
            points = [(x, y) for y in range(pix.get_height()) for x in range(pix.get_width())
                      if pixels[y*stride+x*channels] > 180
                      and pixels[y*stride+x*channels+1] < 80
                      and pixels[y*stride+x*channels+2] < 80]
            return None if not points else (max(x for x, _ in points)-min(x for x, _ in points)+1,
                                            max(y for _, y in points)-min(y for _, y in points)+1)

        roles = Atspi.Role
        try:
            assert Atspi.init() == 0
            Atspi.set_timeout(1500, 3000)
            conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            conn.call_sync('org.a11y.Bus', '/org/a11y/bus',
                           'org.freedesktop.DBus.Properties', 'Set',
                           GLib.Variant('(ssv)', ('org.a11y.Status', 'ScreenReaderEnabled',
                                                 GLib.Variant('b', True))),
                           None, Gio.DBusCallFlags.NONE, 3000, None)
            receipt = work / 'gtk-action'
            control = launch(sys.executable, str(Path(__file__).with_name('probe.py')),
                             '--gtk', str(receipt))
            button = required(lambda: find(control.pid, probe.CONTROL, {roles.PUSH_BUTTON}),
                              'gtk-control-missing')
            assert probe.activate(button)
            required(lambda: receipt.exists() and receipt.read_text() == 'activated\n',
                     'gtk-action-not-observed')
            source = work / 'palette-note.md'
            original = '# Heading\nbody\n'
            source.write_text(original)
            image = work / 'palette.png'
            pix = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, 400, 200)
            pix.fill(0xf01414ff)
            pix.savev(str(image), 'png', [], [])
            results = []
            for binary, fixture, query, title in [
                ('jwm-notes', source, 'preview', '切换 Markdown 预览'),
                ('jwm-image-viewer', image, 'rotate', '顺时针旋转图片')]:
                child = launch(str(args.bin_dir.resolve() / binary), '--', str(fixture))
                wid = required(lambda: window(child.pid), binary+'-window-missing')
                cmd('xdotool', 'windowfocus', '--sync', wid)
                if binary == 'jwm-image-viewer':
                    send(wid, 'key', '1')
                    required(lambda: bounds(wid) == (400, 200), 'viewer-initial-pixels')
                before = capture(wid, binary+'-before.png').get_pixels()
                send(wid, 'key', 'ctrl+k')
                field = required(lambda: find(child.pid, '搜索命令', {roles.ENTRY, roles.TEXT}),
                                 binary+'-query-missing')
                assert field.get_component_iface().grab_focus()
                required(lambda: field.get_state_set().contains(Atspi.StateType.FOCUSED),
                         binary+'-query-focus-missing')
                send(wid, 'type', '--clearmodifiers', '--delay', '30', query)
                # The adapter exposes focus and named buttons, not AT-SPI text ranges.
                # Filtering must remove the unrelated initial Open command.
                required(lambda: find(child.pid, title, {roles.PUSH_BUTTON}) is not None
                         and find(child.pid, '打开文件', {roles.PUSH_BUTTON}) is None,
                         binary+'-filtered-results-missing')
                result = required(lambda: find(child.pid, title, {roles.PUSH_BUTTON}),
                                  binary+'-result-missing')
                capture(wid, binary+'-palette.png')
                assert probe.activate(result)
                required(lambda: find(child.pid, '搜索命令', {roles.ENTRY, roles.TEXT}) is None,
                         binary+'-palette-did-not-close')
                if binary == 'jwm-image-viewer':
                    required(lambda: bounds(wid) == (200, 400), 'viewer-rotation-not-painted')
                else:
                    required(lambda: find(child.pid, probe.EDITOR,
                                          {roles.TEXT, roles.ENTRY, roles.DOCUMENT_TEXT}),
                             'notes-editor-not-restored-after-command')
                    required(lambda: capture(wid, 'notes-preview.png').get_pixels() != before,
                             'notes-preview-not-painted')
                    assert source.read_text() == original
                    send(wid, 'key', 'ctrl+Home', 'Right', 'Right', 'Right', 'ctrl+k')
                    required(lambda: find(child.pid, '搜索命令', {roles.ENTRY, roles.TEXT}),
                             'notes-second-query-missing')
                    send(wid, 'key', 'Escape', 'x', 'ctrl+s')
                    required(lambda: source.read_text() == '# Hxeading\nbody\n',
                             'notes-cursor-save-not-observed')
                results.append({'app': binary, 'query': query, 'result': title,
                                'atspi_activation': True, 'painted_state_change': True})
                child.terminate()
                child.wait(timeout=5)
            metadata_cases = []
            if args.image_metadata:
                for container, suffix in [('JPEG', 'jpg'), ('PNG', 'png')]:
                    photo = work / ('metadata.' + suffix)
                    icc_bytes = photo_fixture(photo, container)
                    original = photo.read_bytes()
                    child = launch(str(args.bin_dir.resolve() / 'jwm-image-viewer'),
                                   '--', str(photo))
                    wid = required(lambda: window(child.pid), 'metadata-window-missing')
                    cmd('xdotool', 'windowfocus', '--sync', wid)
                    required(lambda: bounds(wid) is not None, 'photo-not-painted')
                    send(wid, 'key', '1')
                    required(lambda: bounds(wid) == (200, 400), 'exif-oriented-photo-not-painted')
                    if container == 'JPEG':
                        send(wid, 'key', 'ctrl+k')
                        required(lambda: find(child.pid, '搜索命令', {roles.ENTRY, roles.TEXT}),
                                 'metadata-query-missing')
                        send(wid, 'type', '--clearmodifiers', 'gps')
                        command = required(lambda: find(child.pid, '查看图片信息', {roles.PUSH_BUTTON}),
                                           'metadata-result-missing')
                        assert probe.activate(command)
                    else:
                        send(wid, 'key', 'i')
                    expected = [
                        photo.name, container, '400 × 200', 'Fixture Camera', '35 mm',
                        '2024-02-29 08:09:10.125 +11:00', 'EXIF 方向　6',
                        '-33.858333, 151.214722', f'ICC　RGB · {icc_bytes} B',
                    ]

                    def description():
                        dialog = find(child.pid, '图片信息', {roles.DIALOG})
                        return dialog.get_description() if dialog is not None else None

                    def verified():
                        details = description()
                        return details if details and all(x in details for x in expected) else None

                    details = required(verified, container+' metadata fields missing')
                    capture(wid, 'viewer-metadata-'+suffix+'.png')
                    send(wid, 'key', 'Escape')
                    required(lambda: description() is None, 'metadata-modal-did-not-close')
                    assert photo.read_bytes() == original
                    override = work / ('replacement.' + suffix)
                    photo_fixture(override, container)
                    os.replace(override, photo)
                    send(wid, 'key', 'i')
                    required(lambda: '图片在载入期间已更改' in (description() or ''),
                             'metadata used replaced file rather than displayed version')
                    assert 'Fixture Camera' not in description()
                    metadata_cases.append({'format': container, 'fields': details,
                                           'file_preserved': True, 'replacement_refused': True})
                    child.terminate()
                    child.wait(timeout=5)
            search_witness = None
            if args.image_search:
                from PIL import Image

                catalog = work / 'search-catalog'
                catalog.mkdir()
                initial = catalog / 'first.jpg'
                choice = catalog / 'wanted.png'
                other = catalog / 'other.png'
                unknown = catalog / 'no-metadata.png'
                photo_fixture(initial, 'JPEG', model='Fixture Cedar')
                photo_fixture(choice, 'PNG', model='Fixture Orchid', color=(20, 230, 25))
                photo_fixture(other, 'PNG', model='Fixture Tulip', color=(20, 25, 230))
                Image.new("RGB", (400, 200), (230, 190, 20)).save(unknown)
                preserved = {path: path.read_bytes() for path in (initial, choice, other, unknown)}
                owned_viewer = work / 'search-viewer'
                shutil.copy2(args.bin_dir.resolve() / 'jwm-image-viewer', owned_viewer)
                child = launch(str(owned_viewer), '--', *map(str, preserved))
                wid = required(lambda: window(child.pid), 'photo-search-window-missing')
                cmd('xdotool', 'windowfocus', '--sync', wid)
                entry_roles = {roles.ENTRY, roles.TEXT}
                row_roles = {roles.PUSH_BUTTON}

                def current_image(component):
                    pix = capture(wid, 'viewer-search-current.png')
                    x, y = pix.get_width() // 2, pix.get_height() // 2 + 25
                    i = y * pix.get_rowstride() + x * pix.get_n_channels()
                    rgb = pix.get_pixels()[i:i + 3]
                    return rgb[component] > 180 and all(
                        rgb[index] < 90 for index in range(3) if index != component)

                def begin_search(query):
                    send(wid, 'key', 'ctrl+f')
                    editor = required(lambda: find(child.pid, '图片搜索', entry_roles),
                                      'photo-search-entry-missing')
                    assert editor.get_component_iface().grab_focus()
                    send(wid, 'type', '--clearmodifiers', query)
                    return editor

                def result_posted(name):
                    dialog = find(child.pid, '搜索图片', {roles.DIALOG})
                    if dialog is None or '已检查 4/4' not in dialog.get_description():
                        return None
                    return find(child.pid, name, row_roles)

                required(lambda: current_image(0), 'photo-search-initial-pixels-missing')
                new_executable = work / 'replacement-executable'
                shutil.copy2(shutil.which('false'), new_executable)
                os.replace(new_executable, owned_viewer)
                editor = begin_search('CAMERA:orchid date:2024-02 gps:yes icc:rgb')
                row = required(lambda: result_posted(choice.name), 'photo-metadata-query-missed')
                assert editor.get_component_iface().grab_focus()
                assert not find(child.pid, other.name, row_roles)
                assert not find(child.pid, unknown.name, row_roles)
                capture(wid, 'viewer-search-precise.png')
                assert probe.activate(row)
                required(lambda: current_image(1), 'selected-photo-pixels-missing')

                # Exercise a completed populated generation, then a settled
                # incomplete field, then recovery in the same search input.
                begin_search('name:first')
                first = required(lambda: result_posted(initial.name),
                                 'empty-field-start-image-missed')
                assert probe.activate(first)
                required(lambda: current_image(0), 'empty-field-start-pixels-missing')
                editor = begin_search('name:other')
                required(lambda: result_posted(other.name), 'empty-field-populated-result-missed')
                assert editor.get_component_iface().grab_focus()
                send(wid, 'key', 'ctrl+a')
                send(wid, 'type', '--clearmodifiers', 'camera:')

                def complete_empty():
                    try:
                        return empty_photo_result(application(child.pid), preserved, roles)
                    except probe.TreeTransition:
                        return None
                    except GLib.Error as error:
                        if probe.retired_atspi_node(error):
                            return None
                        raise

                required(complete_empty, 'empty-field-did-not-publish-complete-empty-result')
                # Read back the exact input with the real editor Copy action
                # on this isolated X11 clipboard. A seeded sentinel prevents
                # a previous clipboard value from satisfying the witness.
                subprocess.run(['xclip', '-selection', 'clipboard', '-i'],
                               input=b'picture-search-empty-field-sentinel',
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                               env=env, timeout=3, check=True)
                send(wid, 'key', 'ctrl+a')
                send(wid, 'key', 'ctrl+c')

                def copied_empty_field():
                    result = subprocess.run(['xclip', '-selection', 'clipboard', '-o'],
                                            capture_output=True, env=env, timeout=3)
                    return result.returncode == 0 and result.stdout == b'camera:'

                required(copied_empty_field, 'empty-field-exact-query-not-copied')
                send(wid, 'key', 'End')
                send(wid, 'key', 'Return')
                required(complete_empty, 'empty-field-return-activated-a-stale-row')
                capture(wid, 'viewer-search-empty-field.png')

                send(wid, 'type', '--clearmodifiers', 'orchid')
                recovered = required(lambda: result_posted(choice.name),
                                     'empty-field-recovery-query-missed')
                assert not any(find(child.pid, path.name, row_roles)
                               for path in (initial, other, unknown))
                assert probe.activate(recovered)
                required(lambda: current_image(1), 'empty-field-recovery-pixels-missing')

                begin_search('camera:orchid')
                send(wid, 'key', 'ctrl+a')
                send(wid, 'type', '--clearmodifiers', 'name:first')
                required(lambda: result_posted(initial.name), 'latest-photo-query-missed')
                assert not find(child.pid, choice.name, row_roles)
                send(wid, 'key', 'Escape')
                required(lambda: current_image(1), 'cancelling-photo-search-changed-picture')
                assert all(path.read_bytes() == body for path, body in preserved.items())

                begin_search('lens:35 camera:orchid')
                stale = required(lambda: result_posted(choice.name), 'photo-version-query-missed')
                replacement = catalog / 'replacement.png'
                photo_fixture(replacement, 'PNG', model='Fixture Orchid', color=(20, 25, 230))
                os.replace(replacement, choice)
                assert probe.activate(stale)

                def refused():
                    owner = find(child.pid, 'JWM Image Viewer', {roles.FRAME, roles.WINDOW})
                    return owner and '图片在载入期间已更改' in owner.get_description()

                required(refused, 'photo-search-used-replacement')
                assert not current_image(2)
                capture(wid, 'viewer-search-replacement-refused.png')
                search_witness = {'scope': 4, 'combined_metadata_query': True,
                                  'opened_expected_pixels': True, 'latest_query_only': True,
                                  'empty_field_complete': True, 'empty_field_query_copied': True,
                                  'empty_field_return_no_stale_action': True,
                                  'empty_field_recovery_pixels': True,
                                  'cancel_preserved_pixels': True, 'replacement_refused': True,
                                  'pinned_worker_after_executable_replacement': True}
                child.terminate()
                child.wait(timeout=5)
            report = {'backend': 'owned-X11', 'gtk_positive_control': 'action-observed',
                      'cases': results, 'notes_cursor_and_save': True,
                      'query_validation': 'focused platform typing and filtered semantic results',
                      'atspi_text_ranges_and_editing': 'not-supported-by-current-adapter',
                      'speech': 'not-tested', 'wayland': 'not-tested',
                      'binary_sha256': {name: hashlib.sha256((args.bin_dir.resolve() / name).read_bytes()).hexdigest()
                                        for name in ('jwm-notes', 'jwm-image-viewer')}}
            if metadata_cases:
                report['image_metadata'] = metadata_cases
            if search_witness is not None:
                report['image_search'] = search_witness
            (args.evidence_dir / 'report.json').write_text(json.dumps(report, ensure_ascii=False, indent=2) + '\n')
            print(json.dumps(report, ensure_ascii=False))
            return 0
        finally:
            for child in reversed(processes):
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=5)
            log.close()


if __name__ == '__main__':
    raise SystemExit(main())
