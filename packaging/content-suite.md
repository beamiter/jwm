# Optional native content suite

The optional archive packages Image Viewer, Notes, Music and Video independently
of the full JWM desktop/session bundle. It uses the current native binaries and
system runtime libraries. Music and Video require GTK4 and GStreamer. Codec
plugins, fonts and ffprobe remain system dependencies. On Debian and Ubuntu,
install `gstreamer1.0-x` for Video subtitle text rendering. Image Viewer builds
with native JPEG support also require the libjpeg runtime. The archive contains its
runtime requirements, desktop entries, license and a user installer. It preserves
the MPL-2.0 license for the statically included gst-plugin-gtk4 component and
bundles its complete vendored source, including local patches, in a reproducible
source tar. It also includes the image MIT notice and the BSD-2-Clause notices
for the EXIF reader and its support crate.

Build each application with its own locked manifest. Supply its actual binary
path to the packager. Archive creation records binary hashes, the source revision
and diff hash, build profile and ELF architecture. Source-to-binary association
requires the matching build records. Archive reproducibility applies to identical
supplied files and metadata under the same packaging toolchain.

```sh
cargo build --locked --release --manifest-path crates/jwm_apps/Cargo.toml --bins
cargo build --locked --release --manifest-path crates/jwm_music/Cargo.toml --features gtk-app --bin jwm-music
cargo build --locked --release --manifest-path crates/jwm_video/Cargo.toml --bin jwm-video
python3 scripts/package-content-suite.py --version candidate-1 --output-dir dist/content \
  --source-date-epoch 1700000000 --build-profile release \
  --jwm-notes crates/jwm_apps/target/release/jwm-notes \
  --jwm-image-viewer crates/jwm_apps/target/release/jwm-image-viewer \
  --jwm-music crates/jwm_music/target/release/jwm-music \
  --jwm-video crates/jwm_video/target/release/jwm-video
```

Set `CARGO_TARGET_DIR` consistently and adjust those paths if using a shared build
directory. `SOURCE_DATE_EPOCH` also sets the archive timestamp. The packager defaults
to zero when that variable and the explicit flag are absent. Frozen build records
can provide `--source-commit` and `--source-diff-sha256` to reproduce the metadata.
An existing archive or checksum with conflicting bytes is preserved.

After verifying the archive's published checksum, extract it and run its installer
as the intended desktop user.

```sh
python3 install.py install
python3 install.py status
python3 install.py rollback
python3 install.py uninstall
```

Executables appear in `$HOME/.local/bin`. Desktop entries appear in
`$XDG_DATA_HOME/applications`. Payload versions reside below
`$XDG_DATA_HOME/jwm/content-suite/versions`, with the default data root at
`$HOME/.local/share`. One `current` symlink selects all four applications and
desktop entries. The previous version is retained for rollback. Desktop executable
paths point through that selection, including when the home directory contains
spaces. The installer checks payload hashes before activation and uses a lock
for concurrent installer calls. Pointer replacement uses Linux `renameat2`
exchange support. Replaced objects are captured and verified before removal;
concurrent foreign objects are restored or retained with their recovery path.

Existing executable or desktop paths cause an explicit conflict. A changed
managed link or version payload also causes an error and is preserved. User notes,
music library state and MIME defaults retain their own locations. Uninstall
removes registered suite versions and exact managed links. It leaves the empty
suite directory and lock file so concurrent callers retain one lock identity.
Keep the installer available for rollback, retry and removal. An interrupted
prepared install can be retried with the same archive. Removal can be retried if
some version directories have already been removed. Orphaned staging directories
from a killed copy are preserved for inspection. Physical power-loss recovery and
upgrade compatibility across different application schema versions require
additional environment-specific evidence.

The lifecycle probe owns a temporary HOME, XDG roots, D-Bus session and Xvfb server.
It packages two candidate versions from supplied real binaries, checks repeated
archive bytes, rejects file collisions and corrupt payloads, executes each binary's
help command, and opens all four native windows after install, upgrade and rollback.
Viewer and Notes additionally require fixture content pixels. GIO launches installed
desktop entries under a home directory containing spaces, and the probe verifies
each running `/proc/PID/exe` against the selected input hash. The probe verifies note
bytes, a SQLite library user-data row and MIME preferences after uninstall. Its two
candidate versions intentionally use the same supplied binaries, so this proves
the package lifecycle with real applications and records that scope in JSON.
For a true changed-binary upgrade, add `--upgrade-binary-dir /path/to/upgrade`.
Any application filenames present there override the corresponding upgrade inputs;
others retain their baseline binaries. At least one binary must differ. The probe
asserts independent baseline and upgrade hashes for the installed links and running
processes, including the reverted baseline after rollback. Add
`--legacy-music-library /path/to/previous/jwm-music-library` to seed a real owned
WAV through the previous CLI's `add-root` and `scan` commands. Its baseline search
must contain that track, and its search after rollback must return identical
catalog rows from the same runtime XDG database. The report records the helper
hash, catalog rows and each stage's SQLite user version. For upgrades providing
the playback extension, `--require-music-playback-table` also requires the B
Music application to create `queue_playback` in that database. Optional probes
that were omitted remain explicitly marked as unrequested in JSON.
The probe also exercises two
concurrent installer processes, detects competing external file replacement at
rename boundaries, and retries removal after completed partial substeps.

```sh
python3 scripts/test-content-suite-release.py --output-dir artifacts/content-suite-release \
  --jwm-notes /absolute/path/jwm-notes \
  --jwm-image-viewer /absolute/path/jwm-image-viewer \
  --jwm-music /absolute/path/jwm-music \
  --jwm-video /absolute/path/jwm-video
```

The dedicated `content-suite-release.yml` workflow builds four release binaries,
runs this private lifecycle and retains candidate archives, raw command logs,
checksums, JSON and native screenshots as CI artifacts. Publishing a release uses
the normal repository release process after reviewing the candidate evidence.
