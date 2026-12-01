# JWM MPRIS adapter

A shared GLib/GIO adapter for native media applications. It exports `org.mpris.MediaPlayer2` and `org.mpris.MediaPlayer2.Player` at `/org/mpris/MediaPlayer2` on the session bus. GTK and decoder libraries remain application dependencies.

Implement `Controls` with an observed engine `Snapshot` and a command handler. Construct `Service::new(bus_name, identity, desktop_entry, controls)` on the application's GLib main context and retain the returned service. Call `publish()` after processing engine events. For a successful seek originating from local controls, call `expect_seek(target_us)` and continue publishing actual engine state.

The snapshot carries current status, unique object-path track ID, public source URI, title, artists, album, duration, position, volume, playback capability and seeking capability. Positions and durations use microseconds. Applications must issue a new track ID for each opened track and supply metadata from the current source. Command handling stays on the application's main context.

The adapter supports Play, Pause, PlayPause, Stop, relative Seek, identity-bound SetPosition, Volume, Raise and Quit. Fixed-rate playback reports Rate, MinimumRate and MaximumRate as one. Setting Rate to zero pauses. Unsupported rate changes are rejected. Controls::can_go_next and Controls::next provide optional Next support, with false and no-op defaults for applications that omit queue navigation. Controls::can_go_previous and Controls::previous provide the corresponding optional reverse navigation, also defaulting to false and no-op. URI schemes and MIME types are empty because OpenUri is unavailable through this interface. Native GIO file activation can be implemented separately by the application.

PropertiesChanged contains changed engine properties and excludes Position. Seeked reports the observed position when a requested seek reaches its expected vicinity, with a two-second deadline and 300 ms tolerance. Track changes discard an outstanding seek. Dropping the service unregisters its objects and releases its name. Each service pair occupies the standard object path on its connection, intended for one native player per application process.

The Music GTK smoke test exercises a real GStreamer source through an isolated session bus, including actual metadata, playback states, seek readback/signals, stale-track rejection, volume, stop/restart, Raise and Quit. Shared unit tests verify metadata D-Bus types and dispatch guards.

```sh
cargo test --manifest-path crates/jwm_mpris/Cargo.toml
cargo clippy --manifest-path crates/jwm_mpris/Cargo.toml --all-targets -- -D warnings
```

The protocol contract follows the [MPRIS Player interface](https://specifications.freedesktop.org/mpris/latest/Player_Interface.html).
