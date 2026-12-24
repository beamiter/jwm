# JWM Desktop Clock

JWM starts this GTK4/Cairo widget on every active monitor by default. Its background
is transparent. The date, time and controls sit directly over the wallpaper.
The widget reads the Shell Hub palette, label font and panel radius from
JWM's local `get_ui_theme` query. Without JWM it uses the light Glass palette.
It needs no network or location service.

## Multiple monitors

One helper draws a clock at the upper right of each output. The displays
share one location, background, countdown and alarm. Start a timer on one
screen and pause it on another. There is only one notification and chime
per reminder. Hover is local to each view. On X11 the shared settings panel
opens next to the clock you clicked.

Connecting, moving or resizing a display updates the affected views.
Disconnecting a screen leaves the others running. X11 follows JWM's active
RandR monitors, including logical splits, with one clock for a mirrored
rectangle. The helper also checks for silent layout changes every 15 seconds.
Wayland binds a bottom layer surface to each GTK monitor.
The standalone app still opens a single window.

## Set a location, timer or alarm

Click any of the three controls to open a floating settings panel. Only
this panel takes keyboard focus. Switch tabs without closing the panel or
press **Esc** to discard unfinished edits.

- **Location** shows local sunset on the face. Choose one of 56 offline
  cities by Chinese name or Latin spelling, or enter signed decimal latitude
  and longitude. South and west are negative. The panel previews both sunrise
  and sunset for the chosen city’s date and time zone. Custom coordinates
  use the system zone. Clear the location to remove the coordinates.
- **Countdown** opens on the time digits. Choose a preset or enter hours,
  minutes and seconds, from 1 second to 23:59:59. The play/pause icon is a
  shortcut to start, pause or resume. Open the running timer to reset it.
  After it finishes, dismiss the alert or run the same duration again.
- **Alarm** supports one alarm in local 24-hour time. Set the time and
  select once, daily, Monday to Friday or weekends. Check the next occurrence
  before saving. You can turn the alarm off, dismiss a reminder or snooze
  for five minutes. Snoozing preserves the recurring time.

The desktop widget saves preferences and deadlines in `clock.ini` on changes.
Running timers use a monotonic clock. After a restart the widget reconstructs
the remaining time from a saved wall-clock deadline. Paused timers stay
paused. Reminders missed by up to five minutes are delivered on startup.
Older reminders expire and recurring alarms advance to the next occurrence.
Disabling the widget cancels active reminders but keeps your preferences.
The standalone app keeps its own in-memory settings for the current window.

Notifications and sound depend on the session. The clock uses the sound
theme's `alarm-clock-elapsed` via `canberra-gtk-play` when available, with
a GTK bell fallback and an on-clock notice. These reminders cannot wake
a sleeping computer or ring while the clock is closed.

## Background

Right-click the clock to switch between transparent and Liquid Glass.
The desktop widget saves the choice and keeps any countdown or alarm running.
In the standalone window the change lasts until you close it. **G** also
switches backgrounds in that window.

To change the resident widget from a terminal, choose one of these commands.

```sh
jwm-desktop-clock --desktop-background liquid-glass
jwm-desktop-clock --desktop-background transparent
```

For a one-time choice, pass `--background liquid-glass` or
`--background transparent` to a new clock process or to `--preview`.
Preview images use the built-in palette and retain their alpha channel.

Transparency requires a compositing display server and an alpha channel.
JWM's DRM/KMS and X11 compositors leave the wallpaper sharp in transparent
mode. With backdrop blur enabled, Liquid Glass also uses Shell Hub's
refracting glass shader. Other compositors get the translucent tint,
highlight and rim drawn by the clock.

The resident widget reports its background as `jwm-desktop-clock-transparent`
or `jwm-desktop-clock-glass`. X11 updates the class in place and keeps the
instance `jwm-desktop-clock`. Native Wayland uses the layer-shell namespace.
The toolkit can remap the layer surface when this changes. The helper
retains the view and any active timers.

## Build and run

The full `scripts/install-jwm.sh` installer builds the clock and installs it
in `/usr/local/bin` when its dependencies are present. A Cargo build by itself
does not build this C helper. To build just the clock, install
`build-essential pkg-config libgtk-4-dev libx11-dev libxrandr-dev libicu-dev libjson-glib-dev` on Debian or
Ubuntu and run the following commands from the repository root.

```sh
make -C crates/jwm_desktop_clock check
crates/jwm_desktop_clock/jwm-desktop-clock
```

To test autostart and live settings in a private session, first build JWM
with `cargo build --locked --bin jwm --bin jwm-tool`. Run
`make -C crates/jwm_desktop_clock check-x11` with Xvfb, xauth, xwininfo,
xprop, xdotool and dbus-run-session installed. Set `X11_BACKEND=x11rb` to test the
other X11 backend or `JWM_BIN=/path/to/jwm` to use a different build with
`jwm-tool` in the same directory. The test also checks in-place JWM restart.
The private-display `test-x11-widget.py` regression also checks face dragging,
right-button cancellation, timer controls, offsets beyond 256 pixels and
position persistence across off/on and helper restart. The desktop-clock
X11 CI workflow runs it on its disposable display.

Run `make -C crates/jwm_desktop_clock check-multi` with xrandr to exercise
two offset outputs, synchronized controls, workspace changes and hotplug.

Options: `--fullscreen` for a standby-style view; `--lunar` to display the
experimental ICU lunar date in the standalone window; `--latitude N --longitude E`
for approximate local sunset (match the system time zone to the location);
`--alarm HH:MM` to arm a one-shot local alarm. Open the app without coordinates
and the sunset card shows that location is unset. Polar dates without sunset
show “无日落”.

In the standalone window **T** starts, pauses or resumes the countdown,
**A** opens the alarm editor, and **Esc** exits.

`make install PREFIX=... DESTDIR=...` installs the optional desktop entry and
binary. To check the face without a display server, run `--preview clock.png`;
this is a reproducible sample, not a live window screenshot.

## Resident desktop widget

JWM looks up the helper on PATH at login and logs a skipped launch if it is
missing. To start it after installing into an existing graphical session,
run these commands in that session.

```sh
jwm-desktop-clock --desktop-enable
jwm-desktop-clock --desktop
```

Run `jwm-desktop-clock --desktop-disable` to remove the widget (and cancel its
live timers/alarms) without restarting JWM. Use `--desktop-enable` again to
restore it. When inotify is unavailable, GIO polls the file and changes
can take a few seconds to appear. The config lives at
`$XDG_CONFIG_HOME/jwm/desktop-clock/clock.ini`
(default `~/.config/jwm/desktop-clock/clock.ini`). With no setting it is on;
an explicit `Enabled=false` is preserved. Use `--desktop-status` to read that
preference without a display, or set `JWM_DESKTOP_CLOCK=0` in the session launch
environment to skip the helper entirely on the next login. A usable
standalone clock remains available without desktop integration.

```ini
[Desktop]
Enabled=true
Background=transparent
Width=460
Top=76
Right=88
ShowLunar=false
TimerSeconds=1500
# Optional: Latitude and Longitude in decimal degrees for sunset.
```

The widget appears at the upper right of the desktop, behind application
windows. Use Show Desktop to see it when the workspace is full. It requests
neither keyboard focus nor a workspace reservation. Drag the clock face with
the left mouse button to reposition that monitor's widget. The timer, alarm
and location controls keep their usual click actions. A short click does not
save a position. While holding a drag, press the right mouse button to cancel
and restore the starting position. Losing the pointer gesture also cancels.
The standalone application keeps its existing behavior.

The position stays within its output and is saved after release. Each output
has a separate `[Position:...]` group in `clock.ini`, keyed by its connector
or RandR monitor name. Virtual outputs without a name use their geometry.
Moving one clock leaves the clocks on other outputs in place. The global
`Top` and `Right` values remain defaults for outputs without a saved position,
and accept offsets larger than 256 logical pixels. Width and offsets update
when the configuration is reloaded. After an output shrinks, its clock is
kept within the available area.

The resident widget defaults to the Cairo renderer to reduce memory use.
An explicit `GSK_RENDERER` takes precedence. Both modes hide ICU lunar dates
by default because of known calendar boundary discrepancies.

For native Wayland, install the GTK4 layer-shell development package before
building. Check it with `pkg-config --exists gtk4-layer-shell-0`. The
compositor must also support wlr-layer-shell. Run
`jwm-desktop-clock --desktop-capabilities` to check which backends the binary
was built for. This command reports build support and `--desktop-status`
reports the configured preference. Neither checks visibility.

At login JWM prefers a native bottom-layer surface on Wayland. If the
helper reports X11 desktop support only, JWM waits for its own XWayland
display before starting it. Setting `GDK_BACKEND=wayland` prevents that
fallback. For a manual start of an X11-only build from a Wayland terminal,
use `GDK_BACKEND=x11 jwm-desktop-clock --desktop` with the session's
`DISPLAY`. Without a desktop role the helper never creates a normal,
focusable application window.
