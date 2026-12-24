# JWM Shell Hub and control center

`Alt+F10` (`control_center`) opens JWM's native Shell Hub. Its interaction
follows the single-surface model popularised by modern Quickshell desktops,
but the implementation stays inside JWM's Rust state machine and works on the
same X11 and Wayland backends as every other system UI panel.

The Hub and its child panels open on the selected monitor (including monitors
with negative or non-zero desktop coordinates), dock to that monitor's bar,
and dim that output rather than an unrelated one. The lock screen remains the
exception: it always covers the complete virtual desktop.

The Appearance choices **Control Center background · Solid** and **Theme
default** affect only the Shell Hub/Control Center surface. Solid mode keeps
the current palette, navigation, and controls but does not sample the desktop
for their background. It is off by default, independent of the global
surface opacity or reduced motion, and does not affect the status bar or
lock screen. Use the Appearance preview's save or cancel action as usual.
The persisted key is `appearance.control_center_solid`.

## Finding controls

Click the search field or press `Ctrl+F` or `/`. Try `bar` to see all three
status bar controls, `dnd` or `勿扰` for Do Not Disturb, or `音量` for volume.
Each word must match a name or keyword. Changing readings, track titles and
device names do not affect which controls match.

While searching, letters and spaces go into the field. Use `Tab` or
`Shift+Tab` to choose a match, then `Enter` to open or toggle it. Adjust
brightness and volume with `Left` and `Right`. Use `Ctrl+W` to delete a word
or `Ctrl+U` to clear the field. `Esc` leaves search and restores the control
you started from if it is still available. A second `Esc` closes the Hub.

When the active output has enough logical space, shortcuts and session
actions sit on the left. The right side groups quick settings, media,
sound and display controls, and system readings. Volume and brightness
span both columns. The Hub measures the available space again when a
device appears, the font changes, or you move to a different output.
When the complete grid would not fit, it uses the scrolling list.

The arrow keys move between tiles. Controls with an existing horizontal
action keep it. For example, on Volume the left and right arrows adjust
the level. In the grid, use `Ctrl+Left` or `Ctrl+Right` to move sideways
without changing the control. `Tab` and `Shift+Tab` step through the same
controls in both layouts. Headings and gaps are inert.

The shortcuts open these pages.

| Key | Page | Live status |
| --- | --- | --- |
| `A` | Applications and open-window search | launcher history and command mode |
| `N` | Notifications | number retained in history |
| `C` | Clipboard | number of memory-only entries; hidden when history is disabled |
| `D` | Calendar | current month |
| `W` | Wallpaper | current image name |
| `T` | Theme | current `appearance.ui_theme` |
| `R` | [Remote Control](remote-control.md#remote-control-hub) | saved and recently seen computers |
| `U` | Music | browse and play music |
| `V` | Video | browse and play videos |

Theme opens the searchable
[Appearance settings](ui-theme.md#appearance-settings). Try `motion`,
`font 18` or `密度`. Press `Space` to preview a choice, or `Shift+Space`
when filtering. `Enter` on a named theme saves it immediately. Other presets
can be previewed together, then saved with **Save all**, kept for the session
or reverted with `Esc`. The other Shell rows open with `Enter`, left-click
or middle-click.

Remote Control opens its own JWM panel on the active X11 monitor. It is also
available from launcher settings search (`settings: remote` or `settings: 远控`).
`Esc` closes the Remote Control panel. Choose
[**Share with phone…**](remote-control.md#phone-browser) for a trusted
Wi-Fi network or a self-hosted relay. Each session defaults to viewing only.

`Up`/`Down` and `Tab`/`Shift+Tab` move between selectable rows,
`Page Up`/`Page Down` move through a long page, `Home`/`End` jump to its edges,
`Left`/`Right` adjust a setting, and `Enter` opens or toggles it. A page opened from the Hub keeps the modal
grabs; `Esc` returns to the Hub, and a second `Esc` closes it. Directly opened
pages still close with one `Esc`.

The same surface is pointer-operable: hover shows a quiet cue without moving
keyboard focus or making the list jump, a left click performs the row's `Enter` action, and the
vertical or horizontal wheel browses the current list — except over a Volume or Brightness slider row,
where it adjusts that value by 5% per click, and over Power Profile, where it
cycles one notch per click (both the pointer counterpart of `Left`/`Right`, and
the selection pill follows so a later keypress stays on the
row you scrolled). Pressing the slider track sets the value at the pointer and follows
the drag until release. Clicking beside the track keeps the row's `Enter`
action — so a click beside the bar still toggles mute on Volume, and setting a
level on a muted sink unmutes it. Middle click on the Volume row selects that
row and mutes through the same path as `m` / `Enter`, even when the press
lands on the bar (it never seeks); middle click on the Input row selects
that row and mutes the microphone through the same path as `m`. Middle
click on the Network or Bluetooth row selects that row and toggles the
radio through the same path as `Left`/`Right` (Bluetooth power-off still
arms on the first press). Middle click on Do Not Disturb, Caffeine, Night
Light, or Power Profile selects that row and toggles / advances through
the same Enter / OSD path as a left-click. Middle click on the Media row
selects that row and pins the next player through the same path as `p`.
Middle click on a Shell route, Output, Session…, Lock Screen, Lock This
Monitor, or Unlock Monitor row selects that row and activates through the
same Enter path as a left-click. Brightness and read-only rows stay inert
under middle click.
On the Input row, a click on the
microphone glyph toggles mic mute (the pointer twin of `m`); a click on
the label or device name still opens the input picker. On the Media row,
with several players, click **P** to cycle or **O** to open the Players
picker. Click the title to play or pause. For a seekable track, clicking
the elapsed time or the progress line seeks to that fraction of the track. However a change is made, the row and the
OSD redraw instantly from an optimistic estimate while the real adjustment
runs on a background controls worker that coalesces to the newest level — a
full drag sweep costs a couple of tool invocations, not two per percent —
and the worker's read-back quietly corrects the shown value only if it
drifted. Clicking the dimmed area outside the card acts
like `Esc` (cancel a passphrase first, return to the Hub from a child page, then
close). Section headings, status/empty rows and
secret prompts deliberately do not become accidental click targets. The lock
screen ignores outside clicks.

Every panel key is a toggle: pressing the binding that opened a panel takes it
back down, so `Alt+F10` both opens and dismisses the Hub — from any of its
pages — and the same holds for `Alt+F11`, `Alt+F12`, `Alt+F9` and the rest.

The panels are also mutually exclusive. Pressing a *different* panel's key
hands the screen over: `Alt+F10` on top of `Alt+F9`'s calendar closes the
calendar and opens the Hub in its place, in one motion. The grabs and, on a
session running without compositing, the leased compositor carry straight
across, so the swap costs a frame rather than a full close and reopen — and a
panel that cannot open (no `nmcli` for the Wi-Fi picker, clipboard history
switched off) leaves the panel you had on screen instead of a blank one.

The lock screen is the one exception at both ends: nothing replaces it, from
the keyboard or over IPC, and it comes off with the password rather than with
its own key.

The remaining rows are grouped into **Now Playing**, **Quick Settings**,
**Sound & Display**, **System**, and **Session** sections. The viewport follows
the selected row, so machines exposing every optional control do not grow a
panel taller than the monitor.

Rows appear only when the machine can back them, so a desktop with no
battery, no backlight, and no player shows a short panel rather than dead
controls.

Opening the Hub never waits for `wpctl`, `pactl`, `brightnessctl` or
`powerprofilesctl`. It paints immediately from the last immutable control
snapshot, starts at most one background refresh when that snapshot is older
than two seconds, and inserts/removes hardware rows when the result arrives.
The highlighted action is restored by identity rather than row number, so an
audio or brightness row appearing above it cannot change what `Enter` will do.
PipeWire output and input defaults come from one shared `wpctl status` read.

| Row | Appears when | Keys |
| --- | --- | --- |
| Media | An MPRIS player is running | `Left`/`Right` skip, `Enter` play/pause, `p`/middle click pins the next player, `o` opens the Players picker (pointer: `· p` / `· o`) |
| Network | A wireless radio exists (`nmcli` or `rfkill`) | `Enter` opens the picker, `Left`/`Right`/middle click toggles the radio |
| Bluetooth | A controller exists (`bluetoothctl` or `rfkill`) | `Enter` opens the picker, `Left`/`Right`/middle click toggles power |
| Volume | `wpctl`, `pactl`, or `amixer` works | `Left`/`Right` adjust, `Enter`/`m`/middle click mute |
| Output | The sound server can switch devices (`wpctl` or `pactl`) | `Enter` / middle click opens the [device picker](#audio-device-pickers) |
| Input | Same | `Enter` opens the input picker, `m`/middle click toggles the microphone |
| Brightness | `brightnessctl` or `/sys/class/backlight` | `Left`/`Right` adjust |
| Battery | A `power_supply` device of type `Battery` exists | read-only |
| CPU | `/proc/stat` is readable | read-only ([resource rows](resources.md)) |
| Memory | `/proc/meminfo` is readable | read-only |
| Network I/O | an interface worth counting exists in `/proc/net/dev` | read-only |
| Power Profile | `powerprofilesctl` or ACPI `platform_profile` | `Left`/`Right` / `Enter` / middle click / wheel cycle |
| Night Light | always | `Enter` / middle click toggles |
| Do Not Disturb | always | `Enter` / middle click toggles |
| Caffeine | always | `Enter` / middle click holds the session awake ([idle policy](idle.md)) |
| Lock Screen | always | `Enter` / middle click locks |
| Lock This Monitor | two outputs or more, one of them staying unlocked | `Enter` / middle click shades the monitor in use ([monitor lock](monitor-lock.md)) |
| Unlock Monitor N… | a monitor is behind a lock shade | `Enter` / middle click asks for the password that lifts it |
| Session… | always | `Enter` / middle click opens the [session menu](session-menu.md) |

The Do Not Disturb, Caffeine, and Night Light rows flip through the same
toggles their key bindings use, so `Enter` / left-click / middle click
there raises the labeled OSD card too — DND's confirmation is an OSD
rather than a toast precisely because toasts are DND-gated. The Network
and Bluetooth rows' `Left`/`Right` radio flips (and a confirmed Bluetooth
power-off) raise the same Wi-Fi / Bluetooth OSD the key bindings use; the
first press that only arms Bluetooth power-off stays quiet. The Power
Profile row's `Left`/`Right` cycle, `Enter` / left-click / middle click
(one notch forward), and wheel over the row raise a labeled Power Profile
OSD with the active name (and the same icon the row already uses) after a
successful switch. Middle click on the Media row pins the next player the
same way `p` does. Middle click on a Shell route, Output, Session…, or
Lock* row activates through the same Enter path as left-click; Brightness
and the read-only System rows stay inert.

The panel rebuilds itself when the state behind a row changes — a track
change, a battery poll — so an open card never shows a stale value, and the
selection stays put (falling back to the nearest row only if the selected
control itself disappeared). Slow external controls refresh in the background;
media, notification and clipboard updates rebuild from memory only.

The Input row doubles as the microphone's mute indicator: it wears the
slashed microphone icon while the default source is muted, and renders
exactly as it always has when the flag is unmuted or was never read. A mic
read-back that corrects or reverts the shown flag repaints an open panel
through the same rebuild. A click on the microphone glyph — or `m` while
the row is selected — toggles mute through the same path as
`XF86AudioMicMute` (optimistic OSD, worker read-back); a click anywhere
else on the row still opens the input device picker. See
[media controls](media-controls.md#microphone-mute).

## Opening the shell from a status bar

The Hub is not only reachable from the keyboard. Every bar in `bars/`
carries an entry that asks JWM to open it, so a pointer-driven session gets
the same surface as `Alt+F10`.

The bar sends one `CommandType::ShellHub` command over the existing shared
ring buffer, with the page in `parameter`:

| `parameter` | Page opened |
| --- | --- |
| `0` | Hub home |
| `1` | Applications |
| `2` | Notifications |
| `3` | Clipboard |
| `4` | Calendar |
| `5` | Wallpaper |
| `6` | Theme |

Status-bar requests follow the panel keybindings' toggle and hand-over rules.

- A request that names a page opens it directly. `Esc` or a click on the
  dimmed area closes the page.
- A request for the page already on screen — or for Hub home while any shell
  page reached from the Hub is up — **dismisses** it, mirroring `Alt+F10` and
  the other panel keys.
- A request for a *different* page hands the screen over and opens that route,
  keeping the grabs the same way a panel key replaces another panel.
- The lock screen still refuses every request; nothing from the bar replaces it.
- A page the configuration disables — clipboard history switched off, say —
  fails without leaving the keyboard grabbed and nothing on screen.
- An unknown page number from a bar newer than JWM opens the Hub instead of
  being dropped.

The bars gray their entry out while the transport is closed, so the button
looks unavailable rather than swallowing clicks when JWM is not running.

Status pills on `tao_glow_bar` also open these pages: left-click the clock
for Calendar, the battery / network / CPU / memory pills for Hub home, and
right-click the theme pill for the Theme page (left-click still toggles only
the bar's own dark/light palette). Right-click the clock still toggles
seconds. The media pill play/pauses; right-click opens the Hub. The
monitor index and window title stay display-only. `~/.config/xbar/config.toml`
can hide pills (`[presentation.visibility]`) and add extra shell entries
(`presentation.shell_routes = ["hub", "notifications"]`). The monitor pill
is off by default. Managed bars default to 42 physical pixels of thickness,
controlled by `appearance.status_bar_height`. Top and bottom bars use that
as height; left and right bars use it as width. Each frontend converts the
physical thickness to its output's logical coordinates, so output scaling does
not reserve a different strip from the one the bar paints.

### Bar placement and size

The Hub's **Sound & Display** section has three saved controls:

- **Bar edge · screen N** cycles that monitor through top, right, bottom and
  left. Use Left/Right, the mouse wheel, or Enter/click to advance. Other
  monitors retain their placements.
- **Bar size · all screens** adjusts physical thickness in 2 px steps,
  between 32 and 128 px in the UI.
- **Bar margin · all screens** adjusts the outside/inside spacing in 2 px
  steps, from 0 to 32 px. A zero margin puts targets against the screen edge.

Edits are saved to the active JWM configuration while preserving unrelated
comments and settings. An orientation or thickness change briefly restarts the
affected bar processes; the Hub, workspaces, fullscreen state and per-tag bar
visibility stay in place. Changing only margins repositions the existing bars.
A failed save shows a notification and keeps the previous setting.

The global default and monitor overrides can also be configured directly:

```toml
[appearance]
status_bar_height = 48 # Physical cross-axis thickness
status_bar_padding = 4

[status_bar]
name = "tao_glow_bar"
show_bar = true
position = "top" # top, bottom, left, right

[[status_bar.monitors]]
monitor = 0
position = "left"

[[status_bar.monitors]]
monitor = 1
position = "bottom"
```

Monitor numbers are the IDs returned by `jwm-tool msg get_monitors`; an
unplug/replug may reuse an available ID. A monitor without an override uses
`status_bar.position`. Existing configurations with no position stay at the top.
Global `position` changes leave explicit per-monitor overrides intact; setting
`status_bar.monitors` to an empty array returns every monitor to the default.

For a temporary script-driven change:

```sh
jwm-tool msg set_config --args '{"key":"status_bar.position","value":"bottom"}'
jwm-tool msg set_config --args '{"key":"status_bar.monitors","value":[]}'
```

`set_config` changes live state until the next file reload; the Hub controls save
their changes. `get_config` reports `status_bar_position` and
`status_bar_monitors`; `get_show_bar` also reports the focused output's effective
`bar_position`, `bar_thickness` and `bar_padding`.

JWM passes each managed process its effective `JWM_BAR_POSITION` and
`JWM_BAR_THICKNESS` (physical pixels). These values take precedence over the
bar's standalone `[presentation] position` and logical thickness settings in
`~/.config/xbar/config.toml`. The shared monitor snapshot carries the actual
padded bar origin, including bottom/right placement; frontends consume that
origin directly. Width is the actual bar width, and vertical bars receive their
full available length as height. JWM owns both the native window rectangle and
the per-output workspace reservation, including the padding on both sides of
the strip. Managed frontends must not replace that reservation with a global
desktop strut. Bars on an interior monitor edge reserve only that monitor's
workspace, leaving adjacent outputs usable.
On very small outputs, thickness and padding are clamped to the space available;
the spawned process receives the effective thickness so it paints the same
rectangle the window manager reserves.

## Network and Bluetooth

`nmcli` is preferred and falls back to `rfkill`; whichever answers first is
cached for the session. With NetworkManager the row names the active
connection and its signal strength; with only `rfkill` it can honestly report
just the radio switch, so it says on/off without claiming to know the network.
Detection does not depend on the session's language: the radio is queried
with `nmcli -t radio wifi`, whose terse output keeps the untranslated
`enabled`/`disabled` keywords, and `rfkill` runs under `LC_ALL=C`, because
util-linux translates the very lines JWM reads. A localized session therefore
keeps nmcli support instead of reading every radio as absent.

A wired link is reported when there is no wireless one, and keeps its own icon
even while the Wi-Fi radio is off — an Ethernet cable is still the connection.
Bridges, tunnels, and loopback are never treated as "connected".

Bluetooth uses `bluetoothctl show`, falling back to `rfkill`. Without a
controller the row is hidden rather than shown dead.

Both connectivity rows behave the same way: `Enter` opens the corresponding
picker (or switches the radio on when it is off), and `Left`/`Right` toggles
the radio itself.

Switching Bluetooth **off** then needs a second press to confirm; the row says
so while armed, and moving the selection cancels it. The test is not whether
an action is destructive but whether the user can undo it with the input they
have left: on a machine driven by a Bluetooth keyboard, switching the
controller off removes the very keys needed to switch it back on. Switching it
on fires immediately.

`Enter` on the Network row opens the [Wi-Fi picker](#wi-fi-picker); it never
switches a working radio *off*. Dropping the network — and anything running
over it — is too high a price for a stray keypress, so turning the radio off
is always explicit: `Left`/`Right` on the row, or the `toggle_wifi` action.
When the radio is already off, `Enter` switches it on, since there is nothing
to pick until it is.

A radio flip never runs its `nmcli`/`bluetoothctl` write on the WM thread —
a wedged bus can hold one of those for seconds. The set rides a background
worker; the row and the `network/status` broadcast show the requested state
at once, and the worker's post-set re-read confirms it or takes it back: a
hard-blocked radio (a physical switch) refuses to come back on, and the row
must show that. A press while a flip is still being applied is a no-op —
the requested state is already what the row shows.

`toggle_wifi` and `toggle_bluetooth` are also bindable and dispatchable over
IPC; they report which tools were missing rather than failing silently.
Bound to a key — and from the Hub Network / Bluetooth rows' `Left`/`Right`
(or a confirmed Bluetooth power-off) — the press is acknowledged on the OSD
at once with the requested target — `Wi-Fi On` / `Wi-Fi Off`, likewise
Bluetooth — while the worker applies it. One known shape on a machine with
neither tool: the *first* press still shows the optimistic card once,
because tool detection has not concluded yet; the worker's re-read then
takes the state back, and later presses keep the old error path.

## Wi-Fi picker

`Alt+F12` (`wifi_picker`), or `Enter` on the Network row, lists the networks
in range: signal glyph, SSID, a lock for secured networks, a check mark on the
one in use, and the strength as a percentage. When the configured font lacks
the icons, rows show `Secured`, `Open` and `Connected` as text. Each SSID
appears once, with its strongest signal reading. Hidden networks are omitted.

| Key | Action |
| --- | --- |
| `Up` / `Down` | move the selection |
| Click a network or press `Enter` | join, prompting for a password when needed |
| `r` | rescan |
| `d` / middle click | forget the highlighted network's saved profile — arms on the first press, deletes on the second |
| `Esc` or `Alt+F12` | close — or, while prompting, `Esc` cancels the prompt and keeps the list |

The forget is the two-press confirm the shell uses for destructive rows:
the first `d` or middle click arms the highlighted (or pointed) row (the
row names its confirm keys and the hint swaps to them), moving the
selection disarms, and the second `d` or middle click on the same row
deletes. A middle click on blank space is inert, and while a passphrase
prompt is up middle click stays inert too. The delete runs on a worker
like every other nmcli call, and it goes by UUID — `nmcli connection
delete uuid …` — never by name, so two profiles sharing a name cannot
remove the wrong one. Whether a profile backs the highlighted row at all
is knowable only by asking NetworkManager, so the worker checks and
answers honestly: `no saved profile for <ssid>` on the status line rather
than a key that silently did nothing. Deleting the profile the link is
running on is allowed — the link drops with it, and the re-read the
completion kicks off lands that truth on the control-center row. A press
while a delete — or a join — is still being applied coalesces to a no-op,
the way leaning on `r` does, and the gate runs both directions: `Enter`
while a forget is still deleting its profile is a no-op too, rather than
racing the delete and the re-read its completion kicks off.

### Scanning does not block the compositor

nmcli's first `dev wifi list` after boot triggers a real scan and can take
several seconds; joining a network takes seconds more. Both run on worker
threads, and the frame tick adopts the result when it lands, so the panel
shows `Scanning…` and stays responsive rather than freezing the session.

Whether a network already has a saved profile — the choice between joining
directly and prompting for a passphrase — is read by the scan worker together
with the list, and refreshed after every join and every forget. `Enter`
decides from that inventory, so it never waits on NetworkManager either.

### Passphrases

Open networks and saved profiles connect directly. Selecting a new secured
network opens a focused password field with the network name above it.
Type the password, then click **Connect** or press `Enter` (including keypad
Enter). Use `Backspace` to correct a character or `Ctrl+U` or the clear
button to start over. **Cancel**, `Esc` and clicking outside the card return
to the same network in the list.

The field shows one dot per character. JWM never writes the password to
disk. Cancelling or closing the picker wipes the password. Submitting it
moves the password to the connection worker, which wipes it after use.

The passphrase reaches nmcli on its standard input
(`nmcli --ask device wifi connect <ssid>`), never on its command line, where
`ps` and `/proc/<pid>/cmdline` would show it to every local user. nmcli reads
that answer through readline, which treats control characters as editing
keys, so a passphrase containing one (or an empty or oversized one) is
refused with a message below the field.

If a secured connection fails while the same network is still selected,
the empty password field reopens with the error. You can retry without
rescanning, even if NetworkManager created a profile during the failed
attempt. A failure never opens a password prompt for a different network.

## Bluetooth picker

`Alt+Shift+F10` (`bluetooth_picker`), or `Enter` on the Bluetooth row, lists
the devices the controller knows: connected first, then paired, then — among
devices in the same state — strongest signal first, then by name. `Enter`
connects the selected device, or disconnects it if it is already connected;
on a device that was never bonded, `Enter` starts pairing (below). `s` runs a
bounded discovery scan and merges what it hears into the list; `r` re-reads
the list; `d` or a middle click removes a bonded device (below); `Esc` — or
`Alt+Shift+F10` again — closes. Leaning on `s` does not
stack scans: while one is running the key just says `Scanning…` again.

### Where the list comes from

`jwm-bridge discover [seconds]` drives `Adapter1.StartDiscovery` on the system
bus and reads the whole BlueZ object tree back in one round trip, so a single
child process answers names, bond state, connection state and signal strength
together. `discover 0` lists what BlueZ already remembers without powering up
a scan, which is what `r` and the panel's first paint use.

Without the helper installed the picker falls back to what it always did:
`bluetoothctl devices` for the list, `bluetoothctl --timeout 15 scan on` for
discovery, and one `bluetoothctl info` child per device to learn whether each
is paired or connected. That fan-out is why the read has always run on a
worker thread and the panel shows `Reading devices…` until it lands — a room
with sixty devices in it is exactly when the list is longest.

Signal strength is shown only where a bond state would otherwise be, so it
appears on the unpaired devices a scan turns up and nowhere else. It is
printed as raw dBm (closer to zero is nearer) because one advertisement's
RSSI does not honestly convert to a percentage — but it is enough to sort by,
which matters when a scan returns thirty devices whose "name" is their own MAC
address. The `bluetoothctl` fallback reports no RSSI at all; those rows sort
after the ones that were heard and keep the old alphabetical order.

A connected row's trailing column carries the device's charge when BlueZ
publishes one — `connected · 85%` — read from the `org.bluez.Battery1`
interface in the same `GetManagedObjects` reply, so it costs no extra round
trip. The payload field is append-only: an old jwm ignores it, an old bridge
simply lacks it, and an out-of-range reading is dropped rather than shown.
Only connected rows carry it — a percentage read while the device was last
connected is stale noise on a row that says nothing else about now — and the
`bluetoothctl` fallback never had it.

After a connect or disconnect the list is re-read, so the row shows what
actually took rather than what was asked — `bluetoothctl` exits 0 even when
the attempt failed, so the outcome is read out of what it printed.

`d` or a middle click forgets the highlighted (or pointed) device: the
same two-press armed confirm as switching the controller off — the first
press arms the row (the row and the hint say so), moving the selection
disarms, and the second removes the bond through an async `bluetoothctl
remove` worker. A middle click on blank space is inert, and while a
pairing prompt (PIN / confirm / display / authorize) is up middle click
stays inert too. The removal rides the same worker slot connect and
disconnect use, so a press while one of them is still being applied is a
no-op, and the list re-read its completion kicks off is what makes the
row disappear. Only a bonded device arms: on a device the controller
never bonded the key refuses on the status line — removing it would only
make its beacon reappear on the next scan. Forgetting the connected
device is allowed and drops the connection with the bond; the re-read
shows both gone.

### Pairing

Pairing is driven by a one-shot helper: `jwm-bridge pair <address>` registers
an `org.bluez.Agent1` with capability `KeyboardDisplay` on the system bus,
calls `Device1.Pair`, and relays BlueZ's callbacks to the picker. JWM keeps
the session state and draws the prompts; the helper never outlives the session
and exits as soon as pairing completes, fails, or is cancelled.

Three prompt shapes exist, all naming the device:

- **PIN entry** — the device shows a code, you type it. Masked like the Wi-Fi
  passphrase, 1-16 characters, `Enter` submits.
- **Numeric comparison** — `Confirm passkey 123456 on '<name>'?`. `y` or
  `Enter` confirms, `n` rejects the passkey, and `Esc` cancels the pairing.
- **Display** — `Enter 1234 on '<name>'`: type the code on the device itself;
  the panel takes no input.

`Esc` (or closing/replacing the panel in any way) cancels the pairing: JWM
broadcasts the cancel, the helper fails its outstanding BlueZ request or calls
`CancelPairing`, and the picker stays open with a one-line status. A prompt
BlueZ withdraws before an answer — the device gave up, or its request was
superseded — comes down as soon as the helper reports the cancellation
(`bluetooth_pairing_withdraw`); the session itself lives on, and the
25-second prompt timeout is only the backstop for a helper that never
reports. A helper that never reports back
is given up on after 95 seconds. A successful pairing re-reads the device
list; a failure leaves the reason on the status line and can be retried.

### After the bond

Pairing establishes a bond; it does not put the headset in your ears. Once
`Device1.Pair` returns, the helper sets `Trusted` on the device and calls
`Device1.Connect` before it exits, so the picker reports `Connected <name>`
rather than leaving a device that needs a second `Enter`.

`Trusted` is what lets BlueZ accept the device's *own* later reconnections
without an agent to authorize them — without it a keyboard pairs cleanly and
then never types again after a reboot. It is set because the user chose this
device explicitly; the bond is the authorization.

Neither step can fail the pairing. The connect borrows whatever is left of the
session's 90-second wall clock (at most 15 seconds, and never the few seconds
reserved for reporting the outcome), so a device that wandered out of range
between bonding and connecting is reported as `Paired <name> — not connected`
and the bond, which is already on disk, stands.

The helper answers only callbacks naming the device it was started for and
refuses inbound `RequestAuthorization`/`AuthorizeService` outright — it holds
the default agent registration for its whole session precisely so nothing else
answers its callbacks, and letting it also bless whatever rings during that
window would turn one chosen device into an open door. Accepting an incoming
request is a separate, explicitly armed thing (below). Prompts, withdrawals
and outcomes travel over four IPC commands (`bluetooth_pairing_prompt`,
`bluetooth_pairing_withdraw`, `bluetooth_pairing_done`,
`bluetooth_pairing_failed`) matched to the session
by a cookie JWM mints and passes through the helper's environment; answers go
back as `bluetooth/pairing_response` events on the `bluetooth` topic, which JWM
broadcasts only while a session is active. PINs and passkeys are never logged
by either side, and JWM wipes the typed buffer once the answer is sent.

### Accepting an incoming request

Pairing above is JWM asking a device. The other direction — a device asking
this machine — is off by default and has no persistent form: with no agent of
ours registered BlueZ refuses such requests, and on a default session the
controller is neither pairable nor discoverable, so nothing can ask in the
first place.

`a` in the Bluetooth picker arms a sixty-second window. JWM spawns
`jwm-bridge accept`, which registers an `org.bluez.Agent1` at
`/org/jwm/inbound_agent`, becomes the default agent (inbound requests go to
the default agent, so without this the window would be registered and never
called), and turns on `Adapter1.Pairable` and `Discoverable`, which it clears
again at teardown (see below). Two questions can arrive:

- **Bond request** (`RequestAuthorization`) — `Allow '<name>' to pair?`
- **Service request** (`AuthorizeService`) — `Allow '<name>' to use <profile>?`,
  for a device that is already bonded. Well-known profile UUIDs are shown by
  name (`Audio sink`, `Input device`, …); anything else is shown verbatim,
  because an unrecognized UUID is a worse answer than a name and an invented
  name is worse than both.

`y` or `Enter` allows a request and `n` refuses it — refusing fails the
request on the BlueZ side rather than letting it quietly succeed — and either
way the window stays armed, bound to that same device, until you close it.
`Esc` (or closing/replacing the panel) closes the window: the controller stops
being pairable and discoverable at that moment, not sixty seconds later. An
incoming pairing can also raise the ordinary PIN and passkey prompts, which
behave exactly as they do outbound.

Every answer names the request it answers, not just the session, so an answer
whose question BlueZ already withdrew resolves nothing rather than landing on
whatever replaced it. Closing the window and withdrawing one unanswered prompt
are different answers on the wire, not the same one told apart by timing:
answering leaves the window armed for the device it bound to, while `Esc`
closes it. A request BlueZ cancels before you answer is withdrawn from the
panel the moment the helper reports it — the window stays armed for its
sixty seconds, only the question comes down; the prompt timeout is the
backstop for a helper that never reports, not the normal path. A helper that
dies before its window ever armed — no system bus, no adapter, BlueZ refusing
the agent — reports `bluetooth_pairing_failed`, and JWM closes the armed
window at once with the reason on the status line (`Cannot accept incoming
requests — <reason>`) instead of letting the sixty seconds run down to the
generic "Not accepting incoming requests". The report is scoped by the
session cookie alone, and only an inbound window nothing has bound to yet can
be ended this way. Teardown turns `Pairable` and `Discoverable` off rather than
restoring what it found — off is the only safe direction to be wrong in, and
JWM turns them on by no other route. It also lowers BlueZ's own
`PairableTimeout`/`DiscoverableTimeout` to the window length while the window
is open — but these are adapter-wide, persisted settings, not per-client
state, so a normal teardown restores whatever it found (only ever shortening a
value that was longer, or the "forever" `0`, never re-imposing one a previous
run already shortened). A helper killed outright never runs that teardown, so
BlueZ's own countdown is the belt that still clears the flags at the window.

The window binds to the first device that rings it and refuses every other
one from then on, so the late-bound target is as narrow as an outbound
session's — it just cannot be known before the fact. Only one Bluetooth
session exists at a time in either direction: a window cannot be armed while a
pairing is running, and vice versa. Closing the panel, handing it over, `Esc`,
or the window simply expiring all cancel it through the same path, so an armed
window never outlives the panel that armed it and never leaves the controller
discoverable behind you.

## Audio device pickers

`audio_output_picker` and `audio_input_picker`, or `Enter` on the Output/Input
row, list what this machine can play to and record from — speakers, HDMI
outputs, headsets, microphones — with a filled marker on the device in use.
`Up`/`Down` move, `Enter` / left-click / middle click switches, `Esc` closes.
Neither has a default binding; bind them like any other action if you want
them without opening the control center first.

The list comes from `wpctl status` (PipeWire) or `pactl list` (PulseAudio),
whichever the volume control already settled on. A monitor source — a sink's
own output, offered by PulseAudio as if it were a microphone — is dropped:
picking one would hand you back what you are playing. `amixer`-only sessions
get no rows at all, because ALSA has no notion of a default device to switch.

Switching moves the streams that are already playing to the new device.
Plugging in headphones and having the music stay in the speakers is the
failure this avoids; WirePlumber does it on its own, PulseAudio has to be told
one stream at a time.

`Enter` queues the switch onto the same controls worker the sliders use —
the set and the verifying re-read are two bounded-but-blocking tool runs,
so they no longer stall the panel — and the status line reads `Switching…`
until the re-read lands. A switch that actually took then raises a labeled
audio-device OSD with the device description (speaker glyph for outputs,
microphone glyph for inputs) — the same card `set_audio_device` shows.
Queueing and a failed re-read stay quiet: the OSD is confirmation, not an
optimistic estimate. The named device card and a concurrent volume/mic
correction use separate pending slots; when both are ready at flush the
device card wins (the next volume key re-raises the level card).

### The exit code is not the answer

A sound server will accept a switch to a device that is not really there — an
HDMI output with no monitor, a headset microphone with no headset — and then
quietly put the default back. `pactl` exits 0 either way. So the worker
re-reads the device list after the set and the panel reports what it finds:
the marker moves only if the switch actually took, and the panel says
`Unavailable — still using …` when it did not. `set_audio_device` over IPC
queues the switch on the controls worker (same path as the picker): the ack
is immediate, and the panel / `audio/devices` bus update / named OSD follow
the worker's verifying re-read — failing quietly when the sound server did
not keep the device.

## Battery

The battery is read from `/sys/class/power_supply`, polled every 30 seconds on
the compositor's frame tick. Both flavors of reporting are handled:
`energy_now`/`power_now` (µWh/µW) and `charge_now`/`current_now` (µAh/µA).
A battery that mixes them — an energy level with only a current, or a charge
level with only a power — is converted through `voltage_now`; without a
voltage the estimate is left out rather than shown off by the battery's
voltage. The
row shows the level, a level-matched icon (a bolt while charging), and the
estimated time to empty or full — omitted when the hardware reports no usable
rate, and dropped rather than shown when the arithmetic produces something
absurd (more than 48 hours).

`Not charging` — plugged in and holding at a charge limit — counts as full,
not as draining.

### Low-battery warnings

Crossing 20%, 10%, or 5% while discharging posts one notification through the
same path as any other ([notifications](notifications.md)); 5% is critical
urgency. Each threshold warns once: hovering at 19% does not repeat, and the
battery must climb 5 points back above a threshold before it can warn again.
Charging clears the memory, so unplugging later warns afresh.

## Power profiles

`powerprofilesctl` is preferred, falling back to
`/sys/firmware/acpi/platform_profile`; whichever answers first is cached for
the session. `Left`/`Right` cycle through the driver's own profile list and
wrap; `Enter` / left-click advances one notch (same as `Right`); the wheel
over the row uses the same signed step as Volume/Brightness and follows
selection like those sliders. The switch never runs `powerprofilesctl` on
the compositor thread — the Python client can take a noticeable moment — so
it is queued on the controls worker like the volume keys: the row and the
labeled Power Profile OSD (same card `set_power_profile` shows) draw the
requested profile at once, and the worker's re-read afterwards confirms it,
corrects the card in place when a different profile took effect, or takes
the row back when the tool refused.

## IPC

```sh
jwm-tool msg get_power_status
jwm-tool msg set_power_profile --args '{"profile": "power-saver"}'
jwm-tool msg get_connectivity
jwm-tool msg toggle_wifi
jwm-tool msg get_audio_devices
jwm-tool msg set_audio_device --args '{"direction": "output", "id": "49"}'
jwm-tool msg set_mic_mute --args '{"muted": true}'
```

`get_power_status` reports the battery and the available/active profiles.
`set_power_profile` checks the name against that same cached profile list
and rejects one the driver does not offer, listing what it does; before the
list has been read at all it answers with an honest "not read yet" error and
starts the read, so a retry a moment later succeeds. An accepted switch is
queued like `set_mic_mute` and `set_audio_device`: the ack means the switch
was submitted, not that it took. The same labeled Power Profile OSD the Hub
`Left`/`Right` cycle raises draws the requested profile at once, and the
controls worker's read-back confirms or corrects it; `power/profile` then
carries the profile that is actually active. The `power` subscription topic
carries `power/battery` (only when the reading actually changed) and
`power/profile`; the `network` topic carries `network/status`, likewise only
on a real change.

`get_audio_devices` lists both ends with the device in use marked; the `id` it
reports is what `set_audio_device` takes — a wpctl node id or a PulseAudio
node name, depending on which tool the session uses. `set_audio_device`
refuses an id only when a device list read in the last two seconds lacks
it; an older or unread list cannot vouch against a device plugged in since,
so the switch is queued and the worker's re-read decides, and the sound
server is never read on the compositor thread. A successful
`set_audio_device` raises the same labeled audio-device OSD the picker shows
after a confirmed adopt — queued like `set_mic_mute`, not confirmed on the
IPC reply. The `audio` subscription topic carries `audio/devices` after a
switch resolves.

`set_mic_mute` sets the default microphone's mute flag with the same queued
semantics as the volume keys and `set_audio_device`: the ack is immediate,
the mic OSD draws the optimistic estimate, and the controls worker's
read-back confirms or corrects it. See
[media controls](media-controls.md#microphone-mute).

### Reading them is free, and says when it has nothing yet

Both `get_power_status` and `get_audio_devices` answer out of the same cached
snapshot the control center itself draws from, rather than forking
`powerprofilesctl` or `wpctl` under the frame that is being composited — so a
bar may poll them as often as it likes. Each read also warms that snapshot —
on a worker thread, and at most one read every two seconds however fast the
polling is — so this poll is what makes the *next* one current.

The price of answering from memory is that an empty answer is ambiguous, so
each payload carries a marker that resolves it:

- `get_power_status` adds `profile_pending`. `profile: null` with
  `"profile_pending": true` means no read has landed yet; with
  `"profile_pending": false` it means this machine offers no profile control
  at all.
- `get_audio_devices` adds `pending`. Two empty lists with `"pending": true`
  mean the same "not read yet"; with `"pending": false` they mean this session
  has nothing to switch (an `amixer`-only box, or no sound server). A list
  with devices in it is an answer either way, so `pending` is then `false`.

A consumer that reads an empty answer as "absent" will be wrong on a cold
start; one poll later it is right.

`jwm-tool health` prints compact `system_ui` for control center operators.
