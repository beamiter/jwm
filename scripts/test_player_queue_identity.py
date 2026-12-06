#!/usr/bin/env python3
"""Queue identity acceptance, with evidence separated by test mechanism.

NativeCoreOrder executes the shipping Lua against a real mpv core and forces
input/observer callback order in a test-only Lua wrapper. Its canvas and pointer
coordinates are synthetic, so these cases are NOT native X11 input evidence.
QueueX11 executes unwrapped shipping Lua on a private Xvfb and uses actual XTEST
mouse input plus mpv key input. No test touches the user's display or sound.

Set JWM_QUEUE_EVIDENCE_DIR to retain JSON snapshots and mpv logs on success or
failure. Missing dependencies are failures, never silently skipped gates.
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import wave

import test_player_ui as player_ui

ROOT = Path(__file__).resolve().parents[1]


class NativeCoreOrder(unittest.TestCase):
    def run_case(self, scenario):
        with tempfile.TemporaryDirectory(prefix='jwm-queue-core-') as directory:
            path = Path(directory)
            media = path / 'same-name.wav'
            with wave.open(str(media), 'wb') as stream:
                stream.setnchannels(1)
                stream.setsampwidth(2)
                stream.setframerate(8000)
                stream.writeframes(b'\0\0' * 8000 * 20)
            evidence = path / 'evidence.json'
            log = path / 'mpv.log'
            console = path / 'mpv-console.log'
            environment = {**os.environ,
                           'JWM_QUEUE_CASE': scenario,
                           'JWM_QUEUE_MEDIA': str(media),
                           'JWM_QUEUE_UI_SOURCE': os.environ.get('JWM_QUEUE_UI_SOURCE',
                               str(ROOT / 'bridge/src/player/ui.lua')),
                           'JWM_QUEUE_EVIDENCE': str(evidence)}
            ui_source = Path(environment['JWM_QUEUE_UI_SOURCE'])
            ui_sha256 = hashlib.sha256(ui_source.read_bytes()).hexdigest()
            try:
                with console.open('w') as output:
                    result = subprocess.run([
                        'mpv', '--no-config', '--terminal=yes', '--input-terminal=no', '--load-scripts=no',
                        '--ao=null', '--vo=null', '--idle=yes', '--pause',
                        '--log-file=' + str(log),
                        '--script=' + str(ROOT / 'scripts/fixtures/player_queue_identity.lua'),
                        str(media), str(media)], env=environment, stdout=output,
                        stderr=subprocess.STDOUT, timeout=15)
                self.assertTrue(evidence.is_file(), log.read_text())
                data = json.loads(evidence.read_text())
                data['ui_sha256'] = ui_sha256
                data['ui_source_unchanged'] = hashlib.sha256(ui_source.read_bytes()).hexdigest() == ui_sha256
                data['github_sha'] = os.environ.get('GITHUB_SHA')
                evidence.write_text(json.dumps(data, indent=2))
                self.assertTrue(data['ui_source_unchanged'], 'UI source changed during native acceptance')
                self.assertTrue(data.get('success'), json.dumps(data, indent=2))
                self.assertEqual(result.returncode, 0, log.read_text())
                self.assertNotIn('Lua error', log.read_text())
            except subprocess.TimeoutExpired as error:
                tail = log.read_text(errors='replace')[-12000:] if log.exists() else '<no mpv log>'
                print(f'{scenario}: mpv exceeded the fixture deadline\n{tail}', flush=True)
                raise AssertionError(f'{scenario}: mpv exceeded the fixture deadline') from error
            finally:
                retained = os.environ.get('JWM_QUEUE_EVIDENCE_DIR')
                if retained:
                    destination = Path(retained) / scenario
                    destination.mkdir(parents=True, exist_ok=True)
                    for item in (evidence, log, console, path / 'evidence.json.tmp'):
                        if item.exists():
                            shutil.copyfile(item, destination / item.name)

    def test_repeated_reorders_before_observer(self):
        self.run_case('reorder-enter-observer-last')

    def test_current_target_differs_from_playing_entry(self):
        self.run_case('current-is-not-playing')

    def test_current_restored_between_clear_and_select(self):
        self.run_case('current-clear-restore')

    def test_target_moved_between_current_clear_and_select(self):
        self.run_case('current-clear-move')

    def test_lookup_miss_does_not_stop_playing_without_current(self):
        self.run_case('no-current-lookup-miss')

    def test_playlist_clear_retains_playing_entry_and_rejects_stale_input(self):
        self.run_case('playlist-clear-preserves-playing')

    def test_repeated_reorders_after_observer(self):
        self.run_case('reorder-enter-observer-first')

    def test_stale_mouse_resolves_moved_id(self):
        self.run_case('stale-mouse-moved')

    def test_reorder_between_lookup_and_write(self):
        self.run_case('lookup-reorder')

    def test_same_name_replacement_between_lookup_and_write(self):
        self.run_case('lookup-replace')

    def test_clear_between_lookup_and_write(self):
        self.run_case('lookup-clear')

    def test_reorder_between_selection_and_resume(self):
        self.run_case('resume-reorder')

    def test_same_name_replacement_between_selection_and_resume(self):
        self.run_case('resume-replace')

    def test_current_change_between_selection_and_resume(self):
        self.run_case('resume-current-change')

    def test_clear_between_selection_and_resume(self):
        self.run_case('resume-clear')

    def test_stale_mouse_rejects_removed_same_name(self):
        self.run_case('stale-mouse-removed')

    def test_removed_enter_before_observer(self):
        self.run_case('removed-enter-before-observer')

    def test_removed_enter_after_observer(self):
        self.run_case('removed-enter-after-observer')

    def test_clear_rejects_stale_mouse(self):
        self.run_case('clear-stale-mouse')

    def test_clear_rejects_enter(self):
        self.run_case('clear-before-enter')

    def test_empty_append_does_not_activate_unseen_first_row(self):
        self.run_case('empty-append-before-observer')


class QueueX11(unittest.TestCase):
    # Reuse the established private-display harness without inheriting or
    # re-enumerating its unrelated tests. It loads the unwrapped shipping UI.
    stop = staticmethod(player_ui.PlayerUI.stop)
    command = player_ui.PlayerUI.command
    wait = player_ui.PlayerUI.wait
    click = player_ui.PlayerUI.click
    move_pointer = player_ui.PlayerUI.move_pointer
    wait_queue_focus_pixel = player_ui.PlayerUI.wait_queue_focus_pixel
    wait_playback_restart = player_ui.PlayerUI.wait_playback_restart
    assert_lua_healthy = player_ui.PlayerUI.assert_lua_healthy

    def setUp(self):
        try:
            player_ui.PlayerUI.setUp(self)
        except Exception:
            self.retain_evidence()
            raise
        self.addCleanup(self.retain_evidence)

    def retain_evidence(self):
        retained = os.environ.get('JWM_QUEUE_EVIDENCE_DIR')
        if retained:
            destination = Path(retained) / 'unwrapped-x11'
            destination.mkdir(parents=True, exist_ok=True)
            state = {'mode': 'unwrapped-shipping-ui/private-x11', 'test': self.id()}
            state['ui_sha256'] = hashlib.sha256((ROOT / 'bridge/src/player/ui.lua').read_bytes()).hexdigest()
            state['github_sha'] = os.environ.get('GITHUB_SHA')
            state['mpv_events'] = getattr(self, 'events', [])
            try:
                if hasattr(self, 'reader'):
                    for prop in ('playlist', 'playlist-pos', 'playlist-playing-pos',
                                 'pause', 'idle-active', 'mpv-version'):
                        state[prop] = self.command('get_property', prop)
                    pixels = subprocess.check_output([
                        'ffmpeg', '-v', 'error', '-f', 'x11grab', '-draw_mouse', '0',
                        '-video_size', '960x600', '-i', self.display_name,
                        '-frames:v', '1', '-f', 'image2pipe', '-vcodec', 'png', '-'], timeout=5)
                    (destination / 'framebuffer.png').write_bytes(pixels)
            except (AssertionError, OSError, ValueError, subprocess.SubprocessError) as error:
                state['capture_error'] = str(error)
            (destination / 'state.json').write_text(json.dumps(state, indent=2))
            for name in ('mpv.log', 'mpv-detail.log'):
                if hasattr(self, 'path'):
                    source = self.path / name
                    if source.exists():
                        shutil.copyfile(source, destination / name)

    def test_repeated_reorder_same_name_replacement_and_clear(self):
        self.command('set_property', 'pause', True)
        for _ in range(10):
            self.command('loadfile', str(self.path / 'one.mp4'), 'append')
        initial = self.wait('playlist', lambda value: len(value or []) == 12)
        original, target = initial[0]['id'], initial[1]['id']
        self.command('script-message', 'jwm-queue')
        self.move_pointer(400, 250)
        self.wait_queue_focus_pixel(0)
        self.command('keypress', 'DOWN')
        self.wait_queue_focus_pixel(1)
        for destination in (11, 3, 10, 2, 12):
            rows = self.command('get_property', 'playlist')
            position = next(i for i, row in enumerate(rows) if row['id'] == target)
            self.command('playlist-move', position, destination)
            live = self.command('get_property', 'playlist')
            self.assertEqual(next(row['id'] for row in live if row.get('playing')), original)
            self.assertTrue(self.command('get_property', 'pause'))
        transition = len(self.events)
        self.command('keypress', 'ENTER')
        self.wait('playlist', lambda rows: any(row.get('playing') and row['id'] == target
                                             for row in rows or []))
        self.wait('pause', lambda value: value is False)
        self.wait_playback_restart(target, transition)
        self.command('set_property', 'pause', True)

        # Return focus and playback to a known first row, then remove the
        # selected duplicate while keeping the original decoder entry alive.
        self.command('keypress', 'HOME')
        self.wait_queue_focus_pixel(0)
        transition = len(self.events)
        self.command('keypress', 'ENTER')
        live = self.wait('playlist', lambda rows: rows and rows[0].get('playing'))
        original = live[0]['id']
        self.wait_playback_restart(original, transition)
        self.command('set_property', 'pause', True)
        self.command('keypress', 'DOWN')
        self.wait_queue_focus_pixel(1)
        removed = live[1]['id']
        self.command('playlist-remove', 1)
        self.command('loadfile', str(self.path / 'one.mp4'), 'append')
        live = self.command('get_property', 'playlist')
        replacement = live[-1]['id']
        self.assertNotEqual(removed, replacement)
        self.assertEqual(live[-1]['filename'], live[0]['filename'])
        self.command('playlist-move', len(live)-1, 1)
        live = self.command('get_property', 'playlist')
        self.assertEqual(live[1]['id'], replacement)
        self.assertEqual(next(row['id'] for row in live if row.get('playing')), original)
        self.assertTrue(self.command('get_property', 'pause'))

        # A new XTEST click deliberately selects the newly rendered second
        # row. This is not a stale-click claim; callback-order cases above
        # deterministically test pre-observer stale clicks and refusals.
        self.move_pointer(400, 250)
        self.command('keypress', 'HOME')
        self.wait_queue_focus_pixel(0)
        transition = len(self.events)
        self.click(700, 160)
        self.wait('playlist', lambda rows: any(row.get('playing') and row['id'] == replacement
                                             for row in rows or []))
        self.wait('pause', lambda value: value is False)
        self.wait_playback_restart(replacement, transition)
        self.command('set_property', 'pause', True)
        self.command('stop')
        self.wait('playlist-count', lambda value: value == 0)
        self.wait('idle-active', bool)
        self.command('keypress', 'ENTER')
        self.assertEqual(self.command('get_property', 'playlist'), [])
        self.assertTrue(self.command('get_property', 'pause'))
        self.command('loadfile', str(self.path / 'one.mp4'), 'append')
        live = self.wait('playlist', lambda rows: len(rows or []) == 1)
        self.assertNotIn(live[0]['id'], (original, target, removed, replacement))
        self.command('keypress', 'HOME')
        self.wait_queue_focus_pixel(0)
        self.command('keypress', 'ENTER')
        self.wait('playlist', lambda rows: rows and rows[0].get('playing'))
        self.wait('pause', lambda value: value is False)
        self.assert_lua_healthy()


if __name__ == '__main__':
    unittest.main()
