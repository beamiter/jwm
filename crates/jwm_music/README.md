# JWM Music library

An opt-in local audio catalog with a persistent SQLite WAL database and FTS5 search. The reusable Rust `Library` API and `jwm-music-library` command share registration, indexing, querying and removal behavior.

Build and use the command from the repository root. Install `ffprobe` for metadata extraction.

```sh
cargo build --release --manifest-path crates/jwm_music/Cargo.toml
crates/jwm_music/target/release/jwm-music-library add-root "$HOME/Music"
crates/jwm_music/target/release/jwm-music-library scan "$HOME/Music"
crates/jwm_music/target/release/jwm-music-library search 'artist words'
crates/jwm_music/target/release/jwm-music-library roots
crates/jwm_music/target/release/jwm-music-library remove-root "$HOME/Music"
```

The default database resides in `$XDG_STATE_HOME/jwm/music/library.sqlite3`, falling back to `$HOME/.local/state/jwm/music/library.sqlite3`. Its directory must be private and owned by the current user. Use `--database PATH` before a command to select a separate database. Commands print JSON. Query text matches literal words across the observed title, artist, album and full path, with at most 50 CLI results.

Adding a root records explicit scan consent. Scanning runs on demand and compares device, inode, size, modification and change timestamps to reuse unchanged metadata. Completed scans replace changed metadata and remove absent tracks. Cancelling or failing a scan rolls its database changes back. Removing a root deletes the catalog entries and preserves the audio files, including when the root directory has already disappeared.

Directory traversal uses opened parent descriptors, refuses symlinks and skips other devices. Metadata extraction receives an opened regular file through standard input. `ffprobe` uses local file protocols, a three-second timeout, a 64 KiB output limit, 512 MiB address-space limit and two-second CPU limit. It extracts actual embedded title, artist, album and duration. Missing tags remain empty. Up to 32 extraction diagnostics accompany a scan result.

Each scan permits 100,000 visited entries and 64 directory levels. The library permits eight nonoverlapping roots. Queries accept at most 4096 bytes and return up to 200 records through the Rust API. Indexed files are observations whose paths can change after a scan. Playback and mutations must revalidate current paths. Live filesystem watching, artwork, named playlists and playback history remain future integrations.

Run the tests with FFmpeg installed. They exercise real audio metadata and separate command processes.

```sh
cargo test --manifest-path crates/jwm_music/Cargo.toml
cargo clippy --manifest-path crates/jwm_music/Cargo.toml --all-targets -- -D warnings
```

## Native application

Build the GTK4 application with GStreamer playback enabled.

```sh
cargo build --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
crates/jwm_music/target/debug/jwm-music
crates/jwm_music/target/debug/jwm-music /absolute/path/to/song.flac
```

Use Add folder, select a folder, and Scan folder to populate the persistent library. Search runs on a bounded background worker and discards older query results. Double-click a result or press Enter on its row to play it. Playback revalidates the indexed file version, then retains its opened descriptor through the GStreamer audio pipeline. Play/pause, stop, seek and volume controls use the actual engine. Cancel scan rolls back the current catalog update. Removing a folder preserves its audio files.

Press Ctrl+K to search available commands by title or keyword. Try
`加入队列`, `均衡器` or `扫描音乐文件夹`. Use `key:any` to list commands with
shortcuts or `快捷键：无 均衡器` to find equalizer actions without a shortcut.
Start with `key:Ctrl` to filter by modifier or type `快捷键：Ctrl+回车` to find
**Ctrl+Enter** when a track is selected.

Enter runs the selected playback, queue, library or audio-effects action
through the same guarded controls. Escape dismisses the palette without
running an action. Queue and folder commands follow the current selection
and available transport state.

Explicit local file opens through the CLI or GIO play independently of catalog registration. The desktop entry in `dist/org.jwm.Music.desktop` supports the normal local file activation route. Each explicit source must be a regular file and its final symlink is refused. URI activation reuses the existing native window.

GTK4 and GStreamer development libraries are required for the feature build, with runtime GStreamer audio decoders and an audio output service for audible playback. The engine regression uses a silent fakesink. Run the native catalog smoke test on a private display and bus with Python AT-SPI bindings installed.

```sh
cargo test --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
xvfb-run -a dbus-run-session -- /usr/bin/python3 crates/jwm_music/tests/gtk-smoke.py
xvfb-run -a dbus-run-session -- /usr/bin/python3 crates/jwm_music/tests/commands-smoke.py
```

### Large unchanged scans with queue pressure

The following acceptance fixtures seed 10,000 and 100,000 real temporary WAV
files with exact filesystem identities and known catalog metadata. They test an
unchanged rescan, not first-time metadata extraction. The CLI fixture holds an
independent WAL writer open across the full scan, then checks catalog digest,
search results and queue identity. The GTK fixture sends a real X11 shortcut
while the scan worker is held at ffprobe preflight, checks the visible queue
row and the actual paused playback checkpoint, then holds an independent WAL
writer during the full scan and checks the original queue/checkpoint again.
The preflight input phase is not the database-validation phase; the two
receipts are deliberately reported separately.

```sh
cargo build --locked --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
python3 crates/jwm_music/tests/unchanged_scan_pressure.py --binary crates/jwm_music/target/debug/jwm-music-library
dbus-run-session -- xvfb-run -a /usr/bin/python3 crates/jwm_music/tests/gtk-unchanged-scan.py --bin-dir crates/jwm_music/target/debug
```

## System media controls

The GTK application exports `org.mpris.MediaPlayer2.jwm_music`. Desktop media controllers can read actual playback status, position, volume and current GStreamer metadata. Play, pause, toggle, stop/restart, seek, identity-bound SetPosition, Raise and Quit control the native engine. Standard PropertiesChanged and observed Seeked signals accompany changes. Every loaded source receives a new object-path track ID, so a delayed SetPosition for the previous source has no effect.

The shared `jwm_mpris` crate uses the application's GLib main context. It is included by `gtk-app`, preserving the independent catalog and `audio` feature builds. The private-display GTK smoke also verifies MPRIS metadata, properties, controls, signals, stale track IDs and clean Quit through an owned session bus. Physical media keys, desktop-shell presentation and audio hardware remain desktop acceptance items.

## Durable queue

Select a library row and use Add selected to queue or Ctrl+Enter. Queued items are shown below the playback controls. Play queue starts the selected queued row, or the retained cursor when no row has been selected. Next queued advances, while Remove queued and Clear queue edit the stored order. Compatible prepared sources hand over through the native engine without a normal teardown. Other sources advance at end-of-stream through the same version checks.

The SQLite version-two migration adds an ordered queue and selected cursor while preserving existing version-one catalogs. At most 512 items are retained, with duplicate tracks allowed. Queue rows reference indexed tracks and capture their file version at enqueue time. A changed file is refused even after the catalog has been rescanned, until it is removed and added again. Deleted tracks and removed roots cascade out of the queue. Removing a queued item preserves its audio file.

Restart restores the queued order and cursor with a retained checkpoint when available. Selecting Play queue opens the selected cursor from the beginning, while Play resumes the restored source. Explicitly opened local files and ordinary single-track library activation use transient playback and suspend automatic queue advancement while preserving the stored queue. The GUI queue controls and end-of-stream path implement queue navigation. MPRIS Next uses the same guarded queue path as Next queued. Previous uses the same guarded queue path in reverse.

The native smoke test covers Ctrl+Enter enqueue, actual first-track EOS and second-track playback, unique MPRIS track IDs, clean app restart, restored queue/cursor and paused playback position. Catalog tests cover version-one migration, duplicate order, the 512-item limit, reopen, stale file versions and root-removal cascades.

MPRIS CanGoNext uses a background preflight of the immediately following queued source, including catalog scope and saved/current file identities. It refreshes every 500 ms and expires after 1.5 seconds. Next performs the source check again before opening it. An unavailable or changed following source disables the capability, with playback left on the current track. Next preserves paused and stopped transport states. Ctrl+P plays the selected library result when no source is open, and otherwise toggles the current source. Ctrl+Enter adds the selected result to the queue.

## Playback restart recovery

The base catalog remains at schema version two for package rollback compatibility. Additive playback tables use independent extension bookkeeping and bind each queued-source checkpoint to a monotonic session epoch. Development version-three and version-four catalogs migrate back to base version two while retaining valid playback data. Cursor mutations by the older application also advance the epoch and invalidate extended playback, including replay of the same row. Reopening the same queued row starts a new epoch and rejects checkpoints still in flight from its previous playback session. The native application checkpoints observed position and transport state on the background worker once a second and waits for a final save acknowledgment during normal close. Updates are accepted only for the current cursor, active session epoch and same scoped file version. Deleted queue entries or roots remove their playback record through foreign keys.

If you close Music as a gapless track starts, the player saves the new track’s position and transport state once that exact queue transition commits. A removed item or a superseded session cannot overwrite the current checkpoint.

A saved paused source reopens paused at its position. A source saved while playing reopens paused at its position, with Play continuing it after the seek completes. A stopped source retains its zero-position stopped state. Restore waits for actual seeking capability and validates its observed result. Sources replaced on disk are refused. Restore at an already completed track does not start another queued item. Explicit file activation and single-track library playback remain transient and preserve the prior indexed-queue checkpoint.

Previous queued and MPRIS Previous preserve the current playing, paused or stopped transport state and use the same catalog/file validation as Next. Navigation capabilities refresh from bounded background checks of both neighboring queue entries.

The private GTK/bus acceptance includes native Previous, MPRIS Previous/Next, actual paused-time restore, playing-state checkpoint recovery without autoplay, explicit-file privacy, source replacement rejection and process-name release. Compatible indexed PCM WAV sources support the gapless handover described below. Other queue advancement reopens its guarded source after EOS.

## Verified native gapless path

The compatible path uses plain little-endian PCM16 RIFF/WAVE, one or two channels, matching sample rates from 8 kHz through 192 kHz, and sources at least 500 ms long. Header inspection uses bounded descriptor reads. The playback worker pre-opens the next indexed source and checks both queued file versions and the current cursor/session epoch. Its descriptor stays alive through `about-to-finish` URI selection and the new sink StreamStart group. The current pipeline stays running across that boundary.

Before selecting the next URI, a nonwaiting SQLite transaction revalidates cursor, epoch, adjacency and file identity. The new cursor/epoch is committed after the new StreamStart is observed. Stop, explicit source selection, seeks and queue edits revoke speculative handover as appropriate. A seek that cancels an already accepted URI reloads the current source. Once the pipeline has finished preparing the paused source, Music applies the latest requested position and keeps your play or pause choice. Explicitly opened files never arm queue handover. Stale epochs also reject ordinary automatic EOS fallback, and checkpoints continue to use the committed session epoch.

Decoder priming can precede the app's StreamStart processing. A condition wait allows the bounded cursor commit/prefetch dispatch while decoded audio remains buffered, with a five-second ceiling and cancellation wakeups. Unsupported formats, incompatible caps, short sources, busy validation or missed preparation fall back to ordinary EOS navigation. Compressed formats and physical audio devices require separate gapless verification.

The real appsink witness compares every decoded sample against deterministic nonrepeating source PCM, validates exact frame counts, checks sample-segment running-time continuity and measures actual buffer-delivery lateness. Current tests cover mono at 8/44.1/48/96/192 kHz, stereo at 44.1 kHz, and three compatible tracks with a simulated 50 ms app-dispatch delay. Their measured boundaries have zero running-time discontinuity, with no inserted or dropped frames. `GAPLESS_WITNESS` JSON lines record each case. Guard regressions cover source replacement, epoch revocation, writer contention, Stop, seek cancellation, late commit binding and incompatible-cap fallback.

```sh
cargo test --manifest-path crates/jwm_music/Cargo.toml --features audio gapless -- --nocapture
```

## Local timed and plain lyrics

The native window loads exact adjacent sidecar names for its newly active media source, checking `.lrc`, `.LRC`, then plain `.txt`. The lyrics worker anchors an opened parent directory and verifies the selected media entry against the actual pinned playback descriptor. Reads refuse symlinks and nonregular files, check file versions before and after parsing, and revalidate the source/sidecar once a second. Atomic sidecar edits reload within that interval. Replacing the media object or its parent invalidates the document. A newly created timed sidecar supersedes an existing plain document.

LRC supports minute/second and hour/minute/second timestamps, one to three fractional digits, repeated timestamps, simultaneous translations, blank timed lines and global millisecond offsets. Positive offsets advance the text and negative offsets delay it. UTF-8, UTF-8 BOM and BOM-tagged UTF-16 are supported. Plain text preserves its paragraphs and literal timestamp-looking text. Display is read-only and follows the actual engine position across play, pause, forward/backward seeking, source replacement and automatic queue handover. Active-source IDs reject late results from another song.

Lyrics remain ephemeral process memory and local GTK text. The renderer uses literal text, and the worker performs exact-name lookups without directory enumeration. Limits are 256 KiB input, 4096 lines, 8192 bytes per line, 64 tags per line, 8192 cues, 1 MiB expanded timed text and 64 KiB plain text. Simultaneous display groups permit 16 lines and 8192 bytes. Request/reply queues each hold two messages, and a single worker performs the file work independently of GTK and GStreamer streaming threads. Legacy encodings without a supported BOM and enhanced word-level karaoke remain format extensions.

The owned GTK test verifies real playback clock synchronization, paused seeks through the media duration, sidecar editing, symlink refusal, source replacement, plain lyrics, rapid source changes, queue handover and explicit-file/catalog privacy.

```sh
cargo +1.92.0 test --locked --manifest-path crates/jwm_music/Cargo.toml lyrics
cargo +1.92.0 build --locked --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
G_DEBUG=fatal-criticals xvfb-run -a dbus-run-session -- /usr/bin/python3 crates/jwm_music/tests/lyrics-smoke.py
```

Offset behavior follows the positive-advance convention used by [lrc-file-parser](https://github.com/lyswhut/lrc-file-parser/blob/master/src/index.ts).

## ReplayGain and equalizer

Audio effects starts neutral for each application session. Off, Track and Album modes select ReplayGain behavior. Album mode prefers actual album gain/peak tags and falls back to actual track metadata. Streams without a supported gain tag keep zero gain. The native panel reports the received and applied gain, with unavailable metadata shown explicitly. Stream-start events reset the previous file's tags, including during queue handover.

The three-band equalizer exposes 100 Hz bass, 1.1 kHz mid and 11 kHz treble gains from −24 to +12 dB. Reset audio effects returns all bands and ReplayGain to neutral. Settings reject nonfinite or out-of-range band values. ReplayGain accepts finite standard GStreamer track/album gain tags from −60 to +60 dB and valid positive normalized peak tags. Effective amplification is capped at +20 dB and reduced further for the advertised peak. The final floating-point limiter protects enabled processing, including EQ boosts. Master playbin volume and MPRIS Volume remain independent.

The optional filter uses GStreamer audioconvert, equalizer-3bands, volume and rglimiter. When its plugins are absent, playback retains its original neutral pipeline and the effects control is disabled with a reason. Effects operate in floating-point audio and keep a constant filter route during configuration changes. Controls are applied within the current pipeline, preserving supported indexed gapless handover. The new effects remain session settings and leave media files and catalog metadata unchanged.

The rendered witness decodes real FLAC ReplayGain tags into an appsink, measures Track gain at 0.5× RMS, Album at 0.25×, and verifies independent master volume and missing-tag reset on a reused engine. Frequency fixtures measure a +12 dB bass control at approximately 3.44× RMS at 50 Hz versus 1.0002× at 5 kHz. A boosted fixture remains finite with peak below full scale. Neutral gapless sample comparisons remain active, and an effects-enabled three-track case verifies exact frame count and continuous running-time. The owned GTK test operates the real effects controls and checks source changes and MPRIS Volume.

```sh
G_DEBUG=fatal-criticals cargo +1.92.0 test --locked --manifest-path crates/jwm_music/Cargo.toml --features gtk-app -- --nocapture --test-threads=1
G_DEBUG=fatal-criticals xvfb-run -a dbus-run-session -- /usr/bin/python3 crates/jwm_music/tests/effects-smoke.py
```
