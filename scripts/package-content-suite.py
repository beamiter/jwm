#!/usr/bin/env python3
"""Create a deterministic optional archive from four explicitly supplied native binaries."""
import argparse
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile
import uuid

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("content_installer", ROOT / "scripts/install-content-suite.py")
installer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--source-date-epoch", type=int, default=int(os.environ.get("SOURCE_DATE_EPOCH", "0")))
    parser.add_argument("--build-profile", default="supplied-binaries")
    parser.add_argument("--source-commit", help="Source revision from the supplied binary build record")
    parser.add_argument("--source-diff-sha256", help="Frozen source diff hash from that build record")
    for app in installer.APPS:
        parser.add_argument("--" + app, type=Path, required=True)
    args = parser.parse_args()
    installer.version_name(args.version)
    if args.source_date_epoch < 0:
        parser.error("SOURCE_DATE_EPOCH must be nonnegative")
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    architectures = set()
    for app in installer.APPS:
        binary = getattr(args, app.replace("-", "_")).resolve()
        with binary.open("rb") as stream:
            header = stream.read(20)
        if len(header) != 20 or header[:4] != b"\x7fELF" or header[4] not in (1, 2) or header[5] not in (1, 2):
            parser.error(f"Expected a built ELF native application: {binary}")
        machine = int.from_bytes(header[18:20], "little" if header[5] == 1 else "big")
        architectures.add((header[4], machine))
    if len(architectures) != 1:
        parser.error("The supplied applications have different ELF architectures")
    elf_class, machine = architectures.pop()
    architecture = {3: "i686", 40: "arm", 62: "x86_64", 183: "aarch64"}.get(machine, f"elf{elf_class}-machine{machine}")
    name = f"jwm-content-{args.version}-linux-{architecture}"
    archive = output / (name + ".tar.gz")
    with tempfile.TemporaryDirectory(prefix="jwm-content-package-") as temporary:
        root = Path(temporary) / name
        (root / "bin").mkdir(parents=True)
        (root / "share/applications").mkdir(parents=True)
        for app, desktop in installer.APPS.items():
            binary = getattr(args, app.replace("-", "_")).resolve()
            if not binary.is_file() or binary.read_bytes()[:4] != b"\x7fELF":
                parser.error(f"Expected a built ELF native application: {binary}")
            (root / "bin" / app).write_bytes(binary.read_bytes())
            project = "jwm_apps" if app in ("jwm-notes", "jwm-image-viewer") else app.replace("-", "_")
            (root / "share/applications" / desktop).write_bytes((ROOT / "crates" / project / "dist" / desktop).read_bytes())
        (root / "share/licenses/gst-plugin-gtk4").mkdir(parents=True)
        (root / "share/doc/jwm-content").mkdir(parents=True)
        (root / "share/source").mkdir(parents=True)
        vendor = ROOT / "crates/jwm_video/vendor/gst-plugin-gtk4"
        (root / "share/licenses/gst-plugin-gtk4/LICENSE-MPL-2.0").write_bytes((vendor / "LICENSE-MPL-2.0").read_bytes())
        for notice in ("image-MIT.txt", "kamadak-exif-BSD-2-Clause.txt",
                       "mutate_once-BSD-2-Clause.txt", "notes-mermaid-LICENSES.txt"):
            (root / "share/licenses" / notice).write_bytes((ROOT / "licenses" / notice).read_bytes())
        (root / "share/doc/jwm-content/THIRD_PARTY.md").write_text(
            "# Included source notices\n\n"
            "JWM Video statically includes the vendored gst-plugin-gtk4 component,\n"
            "licensed under Mozilla Public License 2.0. Its license is preserved in\n"
            "share/licenses/gst-plugin-gtk4/LICENSE-MPL-2.0. Complete vendored source,\n"
            "including local changes and PATCHES.md, is provided in\n"
            "share/source/gst-plugin-gtk4.tar.gz. Upstream source is available at\n"
            "https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs.\n\n"
            "The image crate MIT notice is preserved in share/licenses/image-MIT.txt.\n"
            "The kamadak-exif and mutate_once BSD-2-Clause notices are in share/licenses.\n"
            "Notes Mermaid renderer dependency notices are in share/licenses/notes-mermaid-LICENSES.txt.\n"
            "Installed GTK, GStreamer and other system libraries retain their own licenses.\n")
        with (root / "share/source/gst-plugin-gtk4.tar.gz").open("wb") as raw_source:
            with gzip.GzipFile(filename="", fileobj=raw_source, mode="wb", mtime=0) as compressed_source:
                with tarfile.open(fileobj=compressed_source, mode="w") as source_bundle:
                    for path in sorted(vendor.rglob("*")):
                        if path.is_symlink():
                            raise ValueError(f"Vendored source symlink is unsupported: {path}")
                        if not path.is_file():
                            continue
                        info = tarfile.TarInfo("gst-plugin-gtk4/" + str(path.relative_to(vendor)))
                        info.size = path.stat().st_size
                        info.mtime = args.source_date_epoch
                        info.mode = 0o644
                        with path.open("rb") as stream:
                            source_bundle.addfile(info, stream)
        (root / "LICENSE").write_bytes((ROOT / "LICENSE").read_bytes())
        (root / "install.py").write_bytes((ROOT / "scripts/install-content-suite.py").read_bytes())
        (root / "RUNTIME.md").write_text(
            "# JWM content suite runtime\n\n"
            "This archive contains dynamically linked Linux application executables.\n"
            "Install Python 3, Cairo, Pango, GLib/GIO, GTK4 >= 4.6, GStreamer >= 1.20,\n"
            "appropriate GStreamer codec plugins, fonts, and X11 or Wayland runtime libraries.\n"
            "On Debian and Ubuntu, Video subtitle text rendering requires gstreamer1.0-x.\n"
            "Image Viewer builds with native JPEG support require the libjpeg runtime.\n"
            "Music library metadata extraction also uses ffprobe. Formats depend on system plugins.\n"
            "Managed installation requires Linux renameat2 exchange/no-replace support.\n"
            "MPL-2.0 gst-plugin-gtk4 source, local changes and license accompany this archive.\n\n"
            "Run `python3 install.py install`, `python3 install.py rollback`, or\n"
            "`python3 install.py uninstall` as the intended user. Installation preserves\n"
            "existing bin/desktop files and MIME defaults. The state is below\n"
            "`$XDG_DATA_HOME/jwm/content-suite`, with executables in `$HOME/.local/bin`.\n"
            "Keep this installer for recovery and uninstall. A failed prepared install can\n"
            "be retried using the same archive. Installation retains version payloads and\n"
            "switches one current symlink. Actual power-loss recovery is unverified.\n")
        source = args.source_commit or subprocess.check_output(["git", "-C", ROOT, "rev-parse", "HEAD"], text=True).strip()
        diff_hash = args.source_diff_sha256
        if diff_hash is None:
            diff = subprocess.check_output(["git", "-C", ROOT, "diff", "HEAD", "--binary"])
            diff_hash = hashlib.sha256(diff).hexdigest()
        manifest = {"format": 1, "version": args.version, "architecture": architecture, "packaging_host": platform.machine(),
                    "source_commit": source, "source_diff_sha256": diff_hash,
                    "build_profile": args.build_profile,
                    "binary_provenance": "Supplied binaries; source/build association requires matching build records",
                    "files": {relative: installer.digest(root / relative) for relative in sorted(installer.PAYLOAD | installer.OPTIONAL_NOTICES)}}
        (root / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
        temporary_archive = output / ("." + name + "-" + uuid.uuid4().hex + ".tmp")
        try:
            with temporary_archive.open("xb") as raw:
                with gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as compressed:
                    with tarfile.open(fileobj=compressed, mode="w") as bundle:
                        for path in sorted(root.rglob("*")):
                            relative = str(path.relative_to(root.parent))
                            info = tarfile.TarInfo(relative)
                            info.mtime = args.source_date_epoch
                            info.uid = info.gid = 0
                            info.uname = info.gname = ""
                            if path.is_dir():
                                info.type = tarfile.DIRTYPE
                                info.mode = 0o755
                                bundle.addfile(info)
                            else:
                                info.size = path.stat().st_size
                                info.mode = 0o755 if path.parent.name == "bin" or path.name == "install.py" else 0o644
                                with path.open("rb") as stream:
                                    bundle.addfile(info, stream)
            checksum = installer.digest(temporary_archive)
            try:
                os.link(temporary_archive, archive)
            except FileExistsError:
                if archive.is_symlink() or installer.digest(archive) != checksum:
                    raise ValueError(f"Existing archive preserved: {archive}")
            checksum_path = output / (archive.name + ".sha256")
            checksum_text = f"{checksum}  {archive.name}\n"
            try:
                with checksum_path.open("x") as stream:
                    stream.write(checksum_text)
            except FileExistsError:
                if checksum_path.is_symlink() or checksum_path.read_text() != checksum_text:
                    raise ValueError(f"Existing checksum file preserved: {checksum_path}")
        finally:
            temporary_archive.unlink(missing_ok=True)
    print(json.dumps({"archive": str(archive), "sha256": checksum}))


if __name__ == "__main__":
    main()
