# JWM Desktop Clock

An optional native GTK4/Cairo desktop application. It uses the JWM Shell's dark
palette and circular controls, with an iPhone-inspired, three-tier clock face.
It is not the lock screen, does not reserve an edge panel, and does not change
compositor settings. No network or location service. JWM starts the installed
widget by default in supported sessions unless it is disabled.

## Build and run

With a C17 compiler, make, pkg-config, GTK4 and ICU development headers
(on Debian: `build-essential pkg-config libgtk-4-dev libicu-dev`):

```sh
make -C crates/jwm_desktop_clock check
crates/jwm_desktop_clock/jwm-desktop-clock
```

Options: `--fullscreen` for a standby-style view; `--lunar` to display the
experimental ICU lunar date in the standalone window; `--latitude N --longitude E`
for approximate local sunset (match the system time zone to the location);
`--alarm HH:MM` to arm a one-shot local alarm. Open the app without coordinates
and the sunset card shows that location is unset. Polar dates without sunset
show “无日落”.

Click the middle card or press **T** to start/cancel 25 minutes. Click the right
card or press **A** to toggle the configured alarm. **Esc** exits. Alarms and
timers belong to the running window; they are not persistent or system wake-up
alarms. In-window completion text is independent of optional desktop
notification and bell delivery. Closing the window stops both. This window uses
whichever GTK display backend JWM's session provides.

`make install PREFIX=... DESTDIR=...` installs the optional desktop entry and
binary. To check the face without a display server, run `--preview clock.png`;
this is a reproducible sample, not a live window screenshot.

## Resident desktop widget

Install the clock where JWM can find it on PATH. After installation, JWM starts
the clock helper by default on login. If it is not installed, JWM skips it.
To try the companion in an already running session, in that graphical session:

```sh
jwm-desktop-clock --desktop-enable
jwm-desktop-clock --desktop
```

Run `jwm-desktop-clock --desktop-disable` to remove the widget (and cancel its
live timers/alarms) without restarting JWM. Use `--desktop-enable` again to
restore it. The config lives at `$XDG_CONFIG_HOME/jwm/desktop-clock/clock.ini`
(default `~/.config/jwm/desktop-clock/clock.ini`). With no setting it is on;
an explicit `Enabled=false` is preserved. Use `--desktop-status` to read that
preference without a display, or set `JWM_DESKTOP_CLOCK=0` in the session launch
environment to skip the helper entirely on the next login. A usable
standalone clock remains available without desktop integration.

```ini
[Desktop]
Enabled=true
Width=460
Top=76
Right=88
ShowLunar=false
# Optional: Latitude and Longitude in decimal degrees for sunset.
```

The widget stays in the upper-right desktop layer, not above application
windows, so apps (particularly fullscreen apps) can cover it. It requests
neither keyboard focus nor a workspace reservation. On X11 it uses the primary
monitor when known; on Wayland it selects the first enumerated output. To
apply a changed size or offset, disable and re-enable it. Both modes hide ICU lunar dates by default: known calendar boundary discrepancies
must be resolved before this option is suitable as a civil calendar.

An X11 development build also needs `libx11-dev`. Native Wayland support is
compiled only when `pkg-config --exists gtk4-layer-shell-0` succeeds, and still
requires a compositor with wlr-layer-shell support. Run
`jwm-desktop-clock --desktop-capabilities` to check which backends the binary
was built for. That is not a visibility check; `--desktop-status` also reports
only the configured preference. If the desktop role is not
available it does not fall back to a normal focusable window.
