# JWM-to-JWM remote control

Use [SSH](#quickest-over-ssh) when you can log in to the desktop, a
[private Internet relay](#internet-relay) when both desktops can only
connect outbound, or a [direct LAN connection](#first-lan-connection)
when the viewer can reach the host. For a phone, choose a
[trusted LAN](#phone-browser) or a [phone relay](#phone-relay) ·
[手机遥控指南](remote-phone.zh-CN.md). To [add a desktop](#add-a-computer)
to an existing relay, open Remote Control and press **Ctrl+J** ·
[新电脑加入指南](remote-onboarding.zh-CN.md).

On JWM `wayland-udev`, use [native desktop sharing](#wayland-desktop-sharing)
or read the [Wayland 远控指南](remote-wayland-desktop.zh-CN.md).

## Third-party remote desktop shortcuts

When Sunlogin / 向日葵, RustDesk, a VM viewer, or another remote client does
not grab the keyboard itself, local JWM bindings win before the client sees
them. On the **local** machine, focus the remote session window and press
**Ctrl+Super+F12** (Super is the Win key) to enable keyboard shortcut passthrough. JWM releases its
keyboard shortcut grabs except for the toggle, letting the client receive
combinations such as Alt+J, Alt+1, Alt+Shift+Return and chord leaders.

Press the same key again to restore local shortcuts. Focusing another window
or the desktop, closing the owner window, or restarting JWM also ends the
mode. Returning to the remote window does not re-enable it automatically.
Window withdrawal or destruction restores local shortcuts before teardown
and refocusing, including a client crash or `kill -9`, even if refocusing fails.
The toggle is reserved locally during passthrough. Built-in lock and modal
shell surfaces retain their input ownership. Mouse shortcuts are unchanged.

This works through the shared policy for X11rb, XCB and the Wayland backends.
The remote application still needs to forward the keys it receives; this
mode cannot enable an application's own disabled keyboard-forwarding option.

Older configs get Ctrl+Super+F12 in memory if that key and chord leader are free
and no valid direct toggle is configured. To choose another key:

```toml
[[keybindings.keys]]
modifier = ["Mod4", "Shift"]
key = "F12"
function = "toggle_shortcut_passthrough"
```

A directly reachable toggle binding is required to enter passthrough, even
when invoking `jwm-tool msg toggle_shortcut_passthrough`. A chord-only toggle
cannot release the mode because its leader is forwarded. A config reload
keeps passthrough with the updated exit key, or restores local shortcuts if
no exit remains.

## Built-in JWM remote control

The desktop protocol works across JWM `x11rb`, `xcb` and `wayland-udev`.
Both X11 backends use the same X Composite path. Native Wayland shares
selected outputs using JWM's compositor and uses a separate local grant
for input. A [single-window grant](remote-wayland-source.md) retains its own
scope and never authorizes desktop control.

### Wayland desktop sharing

Run an up-to-date JWM compositor and a helper built with `remote-wayland`
(included by default). On the host, choose **Share one session** in Remote
Control, or start the host from the unlocked graphical session. The following
example assumes the same private desktop key has been installed on both sides
and uses the default loopback listener.

```sh
jwm-remote host --wayland-desktop --once --allow-input --allow-clipboard
jwm-remote connect 127.0.0.1 --viewer-backend wayland-desktop --grab-input --seamless-input=click --clipboard
```

For a trusted LAN, specify the host's local address with `--listen` and
`--allow-lan`, and connect to that address. For an existing
[relay](#internet-relay), keep `host --wayland-desktop --once` and use
`--relay ID@HOST --relay-key-file PATH` on both sides. Omit the host's
`--listen` and `--allow-lan` and the viewer's positional address.

The X11 viewer can use this host, and
the native viewer can connect to either X11 backend. On a compatible JWM
Wayland desktop, `connect`, `session`, `ssh`, `profile run`, the picker and local
`doctor` select the native desktop viewer. Elsewhere the default is X11.
On JWM Wayland udev, you can turn off local image-copy capture and still
use the native viewer. With local capture off, the viewer uses JWM's window
handoff support to identify the desktop. Viewing a remote desktop does
not enable sharing your own screen.
An explicit backend takes precedence. X11 display and position overrides
keep the X11 path. For a specific Wayland socket use both
`--viewer-backend wayland-desktop` and `--viewer-wayland-display SOCKET`.
Saving a profile does not probe the display or store Wayland permissions.

For desktop viewing, `--scaling auto` and `--scaling gpu` let a Wayland
compositor with `wp_viewporter` enlarge smaller shared-memory images.
This also works with JPEG. An exact 2× enlargement uploads one quarter
as many pixels. Letterboxes remain outside the input area. The viewer keeps
the full buffer for downscaling, high-DPI detail that would be lost in
logical pixels, and compositors without this protocol. `--scaling cpu`
disables compositor upscaling. These choices apply to the selected desktop
viewer and do not require X11. The scoped single-window viewer retains
its own buffer and input mapping.
With `--stats-json`, a presented upscaled SHM frame reports
`last_presentation_path` as `wayland-shm-viewport`. If a compositor repeatedly
discards that path, the viewer repaints at full size and waits for new
presentation feedback before acknowledging the frame.

With automatic quality and no explicit `--window-size`, the native desktop
viewer requests the first frame at the size already configured by the
compositor. If the compositor leaves the initial size to the application,
the viewer starts at 800×600. The host still fits the source aspect ratio
within the requested box and respects its encoding limits.

For read-only text or code, combine `host --wayland-desktop --once
--allow-static-lossless` with `connect HOST --view-only --static-lossless`.
Stable tiles receive bounded PNG repairs at the encoded resolution. This
desktop option excludes input, clipboard sharing and remote resizing.

Press **Super+R** or run `jwm-remote pick` to search devices, join a
desktop or start a phone share. The hub and setup dialogs use JWM's Wayland
layer shell without `DISPLAY`. The phone invitation (`phone --gui`) is
removed before streaming. Its replacement Stop button leaves keyboard
focus with the application. Paste a one-time invitation with **Ctrl+V**
in the hub using the local clipboard.

When a direct or relay connection takes a moment, the picker shows **Connecting**
with the current stage. Press **Esc** or click **Cancel** to stop while
waiting for the first frame. Fast connections open the viewer directly.

On a scaled output the hub, sharing dialogs and Stop button use the
surface's preferred scale for text and icons. Controls and pointer events
stay in logical coordinates. This works at fractional scales with
`wp_fractional_scale_v1` and `wp_viewporter`. When either is unavailable,
the same controls use a 1× buffer.

- The host defaults to viewing only. Input, clipboard or sound prompts the
  local user to press **Ctrl+Shift+F12** on the physical keyboard within
  30 seconds. **Esc** declines. Press **Ctrl+Shift+F12** again to stop.
  The prompt stays on the monitor where the local pointer was when the
  request arrived. Its placement does not select which monitor is shared.
  Lock, VT switch and changes to an approved output end the grant.
- Use `--monitor NAME` or `--region=WIDTHxHEIGHT+X+Y` for a single view.
  With `--share-all-monitors`, press **Ctrl+Super+Shift+F12** to cycle the
  authorized outputs and the combined desktop. To pick a specific display,
  move to the viewer's top center and click **Displays**. The native desktop
  viewer shows **Switching to** and the target name in its title until the
  new picture is on screen. Keyboard input follows the focused application.
  Cropping the image does not isolate keys or clipboard.
- Desktop protocol v8 keeps adjacent monitors together at different scales.
  Update both the compositor and helper on the host. A combined desktop
  uses the pixel extents after rotation for the picture, cursor, input and
  file drops. This also applies when cycling with `--share-all-monitors`.
  With v9, a single screen and individually selected monitors also use
  their native pixel dimensions. For example, a 1024×768 monitor at 200%
  provides a 1024×768 source. Viewer and encoder limits may still reduce
  the transmitted frame. Only selected monitors enter the grant.
  A selection containing a region always uses logical coordinates for
  every source so a crop cannot change scope. Older versions and pixel
  layouts outside the supported frame bounds keep the corresponding
  logical dimensions.
- In a combined view the Wayland host can reuse unchanged outputs. A
  window crossing a seam updates both screens. Source changes, resizing
  and the periodic two-second refresh still read the whole selection.
  When downscaling disjoint outputs the helper also reuses the unchanged
  RGB pixels. In `--stats-json`, `wayland_capture.readback_bytes` measures
  shared-memory reads. Use `bytes` for transmitted data.
- Follow the window title to take control. **Ctrl+Super+F12** releases an
  input grab. In **Input while focused** mode, focus a local application
  to stop forwarding keys. In the native Wayland desktop viewer, moving
  the pointer out of the window while typing keeps held keys down as long
  as keyboard focus stays there. For instance, you can hold Ctrl, move the
  pointer outside, then press C. After a focus change, release any held
  modifiers and press the shortcut again.
  **Ctrl+Super+Alt+F12** successively disables
  files, images and text. The viewer's `--escape-key` changes F12 for
  these local shortcuts.
  In `--toggle` mode **Super+R** closes and **Super+Shift+R** switches source.
  Holding AltGr suppresses both R shortcuts in the native desktop viewer.
  The **Ctrl+Super** release and permission shortcuts remain available.
- The native viewer checks presentation feedback and its local keymap.
  Grab mode requires shortcut inhibition, plus pointer constraints for
  exclusive grabs. Clipboard sharing uses `ext-data-control-v1` and the
  same content, direction, staging and file limits as X11.
- You can leave an established native desktop viewer on another workspace
  or behind a local fullscreen application. Losing focus releases its grab.
  When the compositor withholds presentation feedback, an inactive viewer
  can ask the host to wait on a specific outstanding frame. The reply keeps
  the connection alive without acknowledging pixels, granting input or
  freeing a video slot. Both peers need this support for long waits.
  Initial presentation, source changes, window resizing on the host and
  scoped Wayland window sessions keep their usual deadlines.
- Native desktop sharing runs for one foreground session. Login services,
  remote lock-screen access and XEmbed still require their X11 paths.
  Use `--wayland-select` for an individual window.
- Use `jwm-remote ssh user@desktop --wayland-desktop` to request an
  [approved Wayland share over SSH](#quickest-over-ssh). This also requires
  approval for viewing only. A repeat launch with the same desktop,
  monitor and settings asks the compositor for attention. The compositor
  decides whether to focus the window.

### X11 desktop sharing

The helper is a separate process: X11 readback, JPEG encoding, a slow peer,
and a broken network stay outside JWM's compositor event loop. With
XRender 0.10+ and the Composite overlay, the host downsizes the final desktop
in the X server and reads back only the encoded dimensions. This keeps large
roots from dominating the capture path. The host includes JWM effects and
system UI, while an independent XTEST connection injects authenticated input.

Managed release bundles keep the helper in their versioned `current` tree.
Add that directory before using the commands below (source installs already
place the helper in `/usr/local/bin`):

```bash
export PATH="/usr/local/lib/jwm/current/bin:$PATH"
```

## Phone browser

Start a foreground share on JWM X11 or [enable automatic access](#automatic-phone-access)
for an already paired browser. Both X11RB and XCB
use the same capture and XTEST paths. The browser page is embedded in
`jwm-remote` with the `remote-x11` feature and needs no external assets.

### Share from the desktop

1. Open [Remote Control](#remote-control-hub) and press **Ctrl+P** for
   **Share with phone…**. To reuse a saved display, select **Reopen**
   and confirm permissions. A view-only pairing stays view-only.
2. Choose **Trusted Wi-Fi** if both devices are on the same private network.
   If **Computer address** appears, select the IPv4 address reachable from
   the phone. For mobile data, choose **Internet relay** after
   [setting up the server](#phone-relay) to remember a browser. Choose
   **One-time relay** for PIN-only access. Enter the phone ID and server
   (for example, `home@relay.example.org:48221`), the absolute path to the
   local relay key, and the DNS name or IPv4 address the phone will use.
   A bare ID uses the default relay in `relay.toml`. Check that the ID
   matches a server route. **Ctrl+U** clears a prefilled field.
3. With multiple monitors, select one screen in **Phone display** or choose
   **Whole desktop** to include them all. The Hub selects a lone monitor
   automatically. The selection limits the picture and pointer. Keyboard
   input still reaches the focused window, even on a different screen.
4. Choose **View only** (default) or **Allow control** for this session.
   **Esc** cancels setup.
5. [Pair the phone](#pair-the-phone). After pairing, a status strip replaces
   the QR code and PIN. Click **Stop sharing** at any time.

For a trusted certificate or a custom address, use the commands below and add
`--gui` to show the pairing details in the window only. The flag leaves
the network and permissions unchanged. By itself, `jwm-remote phone --gui`
is loopback-only.

### Automatic phone access

After pairing via **Internet relay** with the default relay key and generated
TLS identity, stop the foreground share. Open **Remote Control → Ctrl+P**,
choose **Always allow** beside the saved ID, choose permissions and confirm
**Enable**. The browser keeps using its existing HTTPS bookmark. Each user
can enable one saved route. All paired browsers on that route, including
later additions, may reconnect. The shared display stays fixed. Each browser
keeps its own permission ceiling, further limited by the current share.

The equivalent commands use your saved ID. Omit `--allow-input` for view only.

```bash
jwm-remote phone-access enable home --allow-input
jwm-remote phone-access status
jwm-remote phone-access disable
```

By default the systemd user unit `jwm-remote-phone.service` waits for one unlocked
JWM X11 desktop with a live lock monitor before registering the relay.
It retries after relay loss and returns to standby after unlock or login.
There is no enrollment PIN or window while idle. The desktop shows a stop
strip during access. Disconnecting from the phone keeps automatic access on.
Idle automatic access releases the X11 capture slot for native desktop
viewers. End the native session before connecting a phone. A busy screen
keeps the browser paired. Disconnect all browsers and close invitations to
let another desktop viewer take over.
Click **Turn off** in the strip or **Ctrl+P → Turn off phone access…** in
the Hub to disable automatic access and retain the pairing. Forgetting the
phone also revokes automatic access. Disable it before using an external
screen locker that JWM cannot monitor.

#### Optional lock keyboard

To authorize one existing control browser, run `jwm-remote phone-access browsers home`
on the unlocked computer. Disable any existing automatic grant, then run
`jwm-remote phone-access enable home --allow-input --lock-keyboard BROWSER`
with the ID from the list. This permission follows the selected public key only.
To remove it, disable automatic access and enable again without the flag.

After a full JWM X11 session lock, wait a few seconds and reopen the same
bookmark. Verify the HTTPS address and certificate before entering the computer
password. The locked worker accepts a single keyboard submission after a fresh
browser proof. It cannot open desktop services or enroll browsers. The keyboard
supports 1–128 printable ASCII characters available on the desktop layout.
JWM handles verification through its existing PAM prompt. Success also unlocks
the physical desktop. The browser proves its identity again before receiving
desktop access. Monitor unlock prompts, external lockers, logout and suspend
are outside this feature.

Run `python3 -B scripts/test-remote-phone-lock.py target/release/jwm-remote --jwm target/release/jwm`
on an isolated host. This uses a private Xvfb, Chromium, the pairing test
dependencies and python-xlib. A test window manager verifies key delivery and
state transitions. The optional XCB check opens JWM’s real lock without
submitting any credentials.

### Phone on a trusted LAN

```bash
jwm-remote phone --allow-lan                       # view only
jwm-remote phone --allow-lan --allow-input         # touch and keyboard
# Choose one local address and one active RandR monitor explicitly
jwm-remote phone --allow-lan --allow-input --listen 192.168.1.50:48222 --monitor DP-0
```

The direct listener defaults to loopback. With `--allow-lan` it selects a
single private IPv4 address or lists the choices when several are available.
Wildcard and public binds are rejected. Keep this port off the public
Internet. Continue with [pairing](#pair-the-phone).

### Phone relay

Use this mode for mobile data or a different Wi-Fi network. Both ends
need phone relay support. Existing phone ports can carry the upgraded
browser assets and streams without a relay upgrade. The desktop connects
outbound by default. Local video acceleration requires an explicit grant.

1. Generate `relay.key` once with `jwm-remote keygen --output relay.key`, or
   reuse your existing relay key. Transfer it securely between the desktop
   and server, mode `0600`, owned by each account running the helper.
   Anyone with this key can claim an idle phone ID. Share it only with
   trusted operators. The phone needs neither this file nor `desktop.key`.
2. On the server, allow inbound TCP 48221 from the desktop and TCP 8443
   from the phone in both the cloud firewall and the host firewall. Run
   one relay process as an unprivileged user. For an existing systemd
   service, [configure its phone ports](remote-relay-server.zh-CN.md#手机公网中继).

   ```bash
   jwm-remote relay --listen 0.0.0.0:48221 --relay-key-file relay.key \
     --phone-listen 0.0.0.0:8443 --phone-id home
   ```

3. On the X11 desktop, [use the Hub](#share-from-the-desktop) or run the
   following with the matching case-sensitive ID and the relay's registration
   address. Omit `--allow-input` for view-only access.

   ```bash
   jwm-remote phone --relay home@relay.example.org:48221 \
     --relay-key-file relay.key --remember --allow-input
   ```

The desktop learns the browser port during authenticated registration.
The bookmark is `https://relay.example.org:8443/connect`. If the phone needs
a different DNS name or IPv4 address for that relay, add
`--public-host phone.example.org` to the **desktop** command. Supply just
the hostname or address, without a scheme, port or path.

To share several computers at once, repeat both flags in matching order.
For example, append `--phone-id office --phone-listen 0.0.0.0:8444` to the
relay command and allow TCP 8444 from the phone. Start the second host with
`--relay office@relay.example.org:48221`. Each ID needs a dedicated, stable
browser port. Phone IDs are independent of desktop viewer IDs. Each port
opens when its desktop registers and closes when that desktop stops sharing. The relay
passes TLS traffic through to the desktop. Keep the certificate and private key on
the desktop and use a direct TCP port without HTTP proxying or TLS
termination. A relay can observe connection metadata and interrupt traffic.

If registration fails, check the relay version, ID, key and registration
port. If the phone cannot open the URL, check the public DNS record and
the browser port while sharing is active. Leave the desktop router closed
to incoming connections.

#### Test a phone port

Before sharing, choose **Ctrl+P → Test phone relay…** or run the following
on the desktop. Use the same ID, key and optional `--public-host` as for
sharing. Stop any existing share on that ID before testing.

```bash
jwm-remote doctor --phone --relay home@relay.example.org:48221 --relay-key-file relay.key
```

The test authenticates with the relay, reserves one temporary browser slot,
then connects from this computer to the public port and makes a TLS 1.3
request with a temporary certificate. It never captures the screen or saves
a pairing. Allow the desktop's source address for this test. The phone's
own network and certificate trust still need checking on the phone.

#### Add phone ports without stopping desktop sessions

For a service started with `--phone-routes-file /etc/jwm-relay/phones.toml`,
make changes in that file. Keep existing mappings stable for bookmarks.

```toml
[phones]
"home" = "0.0.0.0:8443"
"office.pc" = "0.0.0.0:8444"
```

Run the same relay command with `--check-config` as the service user to
validate the key and route definitions without opening any ports. Reload
the packaged service with `sudo systemctl reload jwm-remote-relay` or send
SIGHUP to a relay started with the file option. Check its journal for the
result. The relay retains CLI routes, rejects conflicting IDs or addresses,
and keeps its previous mappings on error. Stop a phone share before
removing or changing its route. Other shares can stay connected. Keep
`[phones]` even when empty. Use fixed, nonzero ports and quote dotted IDs.

### Pair the phone

[Desktop pairing window](images/remote-phone-hub.png) (expired test session)

1. For **Internet relay** or `phone --relay ... --remember`, scan the QR
   with your phone camera and open it in your regular browser. Keep the
   QR private. Its single-use invitation expires in two minutes. For
   **Trusted Wi-Fi**, **One-time relay** or the CLI without `--remember`,
   the QR contains only the address.
2. Before accepting a self-signed certificate, compare the full SHA-256
   fingerprint in the browser with the one on the desktop. Stop if the
   browser cannot show it or the values differ. Alternatively use
   `--cert chain.pem --tls-key key.pem` on the desktop with a trusted
   certificate for the browser hostname and an owner-only key.
3. The remembered QR connects automatically. Bookmark the resulting
   `/connect` page after the browser removes the invitation fragment.
   Opening the bookmark in the same browser reconnects to that machine.
   For a one-time session, open the displayed address manually and enter
   the eight-digit PIN within two minutes. Five incorrect PINs end the
   invitation. A PIN never adds a remembered phone.
4. Tap to click, hold to right-click, and swipe with one or two fingers
   to scroll. Tap **拖动** before dragging a selection or window. Pinch
   to zoom from 1× to 5× around the midpoint of your fingers, or tap the
   magnifier for 2.5×. Tap **平移** to pan and **平移中** to exit pan mode.
   In view-only mode, slide one finger to pan directly.
   Tap the percentage to restore the original view. The keyboard
   supports native phone Chinese input, printable ASCII available in the
   host's first keyboard group and navigation keys. Keyboard events reach the focused X11 window even
   on another monitor. The monitor bounds apply to the image and pointer.
5. Tap the power icon at the upper left to disconnect. When the last remembered browser
   disconnects, the desktop returns to standby. Click **Stop sharing**
   or press **Ctrl+C** on the desktop to stop accepting connections.
   Restart sharing with the same settings to use the bookmark again.

The browser stores a non-exportable signing key in IndexedDB. The desktop
stores its TLS identity and authorized browser public keys under
`$XDG_CONFIG_HOME/jwm/remote/phones/`. Each new connection signs a fresh
challenge and receives a memory-only token. Reloading replaces only that browser’s
previous session and releases its held input. The default certificate lasts one year
in remembered mode. Changing the certificate, route, public origin or
monitor, or upgrading a view-only phone to control, requires a new scan.

### Add or remove a browser

A saved route supports up to 12 paired browsers using the same `/connect`
bookmark. In the phone's session details, **复制远控链接** copies only that
address. Open it in the target browser. A paired browser reconnects directly.

For a new browser, open **Remote Control** on the desktop, press **Ctrl+P**,
choose **Add browser** for that ID and confirm **Show code**. Verify the
certificate and enter the eight-digit **Browser code** on the page, or scan
the QR in that browser. Both expire in two minutes. Using either option
revokes the other. Five wrong guesses disable the code while the QR stays
valid. The regular one-session PIN still grants temporary access only.

The desktop pauses remote frames and input until the QR closes. Press
**Esc** to cancel. Browsers can then connect concurrently, with independent
display selections, expiry and disconnect. They share the desktop pointer
and keyboard focus. During a drag, only its owner can send input.
A browser added while viewing only cannot gain control on a later share.

Match the browser ID under **设备** in the phone's tools with **Ctrl+P →
Manage browsers** to revoke one browser. The terminal equivalents for a
saved route are below. The first command requires an active share and
displays both codes on the desktop. Replace the example ID with the one listed.

```bash
jwm-remote phone-access add-browser home
jwm-remote phone-access browsers home
jwm-remote phone-access revoke-browser home 123456789a
```

To remove the last browser or revoke the whole route, use **Forget all
browsers** or run `jwm-remote phone --relay home@relay.example.org --forget`.
This stops the share and revokes automatic access for this route.

### Phone controls

With control enabled, tap the desktop directly. The bottom row opens
the phone keyboard, line editor, trackpad, reading mode, shortcut keys
and, on supported desktops, JWM actions. In portrait, zoom and drag move
to the header when a shortcut panel opens. The bottom row stays in place.
When there is enough room in landscape, the controls move to the sides.
Tap the device name or the info icon for session details and gesture help.
The session, transfer and device tabs and **完成** stay at the bottom of
the panel as you scroll.

Tap **阅读** for fullscreen reading. The tools disappear when you swipe
or leave them idle for about three seconds. Tap anywhere to show or hide
them. In this mode taps, long presses and workspace swipes stay on the
phone. With control enabled, one or two fingers scroll the computer.
You can even swipe in the empty band below a wide desktop to scroll the
same column at mid-height. Tap **退出** or press Escape to return to
the previous control mode. In view-only sessions, look for **阅读** or
the four-corners icon beside the zoom controls. Zoom and pan remain local.

For one-handed zoom, slide from the percentage or magnifying glass onto
the desktop map. The outline shows what will fit, and the main picture
previews the result. Lift inside the map to zoom from 100% to 250% or
move at the current zoom. Slide back onto the button to cancel. This
works in reading and view-only modes too. In trackpad mode it also places
the crosshair. Neither previewing nor choosing a location sends mouse
input. With a physical keyboard, focus the zoom button and press an arrow
key to move the view.

Use **−** and **+** for smaller zoom changes. At 100%, **铺满** fits
the screen up to 5× and keeps the aspect ratio. This can crop the sides
or top and bottom. Rotate back to the original orientation to return to
the area you chose. Tap the percentage to see the entire desktop again.
On X11 the host omits the mouse pointer from the capture while every
connected phone is reading. This leaves the computer's own pointer visible.

In direct touch mode, swipe down with one finger on the text in Frost
to read older output. Swipe up to return to newer lines or read further
down a web page. You can also slide two fingers together. Swipe sideways
to scroll a wide table on supported hosts. The initial movement picks the
scroll axis. Wheel events stay at the original touch point or two-finger
midpoint even if you slide out of the panel. The remote application
controls how far each wheel step scrolls.

In portrait, a scroll area appears when there is space below the picture.
Start a swipe there to scroll the same column at mid-height without
covering the desktop. A tap or hold in this area sends no mouse click.
You can keep scrolling even if you slide onto the picture.

After pinching, lift your fingers and start a fresh swipe to scroll at
the new zoom level. To move the magnified view, tap **平移** and slide
one or two fingers. This stays on across strokes and keeps taps local.
Tap **平移中** to resume direct touch, or tap the percentage to reset
the view. To select text or drag a window, tap **拖动** and drag from
the desired starting point. Lifting your finger restores scrolling.

With control enabled on JWM, swipe three fingers left or right to switch
workspaces by default. Lift when the action appears, or slide back to
cancel. The phone reads the host's three- to five-finger bindings and
threshold on connection. Only actions available through the JWM shortcut
panel are offered. The default four-finger horizontal swipe switches one
window per gesture. Reconnect after changing the bindings. If the phone
reserves a gesture for the system, use the JWM panel instead.

For fullscreen control with clicks, tap the four-corners icon. Tap the floating button
in the upper right or press Escape on a physical keyboard to restore the toolbars.
In normal pan mode, drag the highlighted rectangle on the small desktop
map to reposition the view. A one-shot touch drag shows a magnifier
near the fingertip. Both previews stay out of reading mode.

For small targets, tap **触控板** or turn on
**精细触控板** in session details. Move near the target with a long stroke,
lift your finger and use a short stroke for fine adjustments. Below 250%,
a magnifier shows the pixels under the moving crosshair using the frame
already on the phone. Lifting after a move leaves the crosshair in place.
In portrait, a dotted pad appears when there is room below the desktop.
Slide on the pad to keep your finger clear of the picture. Pinch there
to zoom around the crosshair, or pinch the picture to zoom around the
midpoint of your fingers. Tap or hold to left- or right-click at the
crosshair. Use **双击** to send both
clicks in one request. Two-finger swipes and the wheel buttons scroll at
the crosshair at any zoom level. In landscape, tap **快捷键** to show these buttons.
Tap the zoom button at 100% to zoom to 250% around the crosshair or
a direct tap within the last eight seconds.
To drag, place the crosshair, tap **拖动**, then slide one finger.
When zoomed in, continue sliding near the edge to pan the view with
the crosshair. The view stops as soon as your finger stops moving.
Lifting the finger releases the button. If an unsent move immediately
precedes a click or drag release at the same point, the browser sends
the final position with that action in one request. Other inputs keep
their order. When the host has shared the whole desktop, choose a monitor
to focus its part of the image. A single monitor grant keeps the other
displays private.

Focus a desktop text field, open the phone keyboard and use the phone's
Chinese input method. Pick a candidate on the phone. Only the confirmed
text is sent. The desktop needs no Chinese input method. Leave the desktop
in English mode for mixed input. **整行** also supports Chinese.

If opening the keyboard would shrink the text, the phone can temporarily
zoom up to 5× around the crosshair, a visible tap from the last eight
seconds or the center of an already magnified view. With no target, the
overview stays in fit mode. Closing the keyboard restores the previous
view unless you deliberately zoomed or panned while typing.

The browser sends up to 128 Unicode code points per request in input order.
The host checks the whole run before injecting the first key. ASCII uses
the current keyboard layout. For Chinese and other non-ASCII text, the
host temporarily assigns Unicode keysyms to unused X11 keycodes and
restores them after delivery. This does not use either clipboard. If focus
changes during a long run, input stops. Check the target before retrying.
Some applications ignore Unicode keysyms. For those applications,
**电脑中/英** sends Ctrl+Space to switch desktop input methods. With
desktop Pinyin enabled, type the spelling on the phone's English keyboard
and choose a desktop candidate with a number or Space.

Hold an arrow key, Backspace or Delete to repeat while the host responds.
Use **快捷键 → 基础 → Shift** for a single press, or tap **Shift** above
the phone keyboard when it is open. The editing, navigation, Shift and
terminal panels also work with the keyboard closed.
**快捷键 → Shift** (**更多 → Shift** while typing) sends complete combinations for arrows,
Home, End, Tab, Enter and Space. Hold an arrow to extend a selection.
Under **快捷键 → 终端**, copy and paste send Ctrl+Shift+C and Ctrl+Shift+V.
The separate interrupt key sends Ctrl+C. **整行** lets you review
or paste one line on the phone. On larger screens, **整行** also appears
above the keyboard. Long lines wrap for review. The field displays plain
text, so avoid secrets. **发送** sends the text without pressing Enter.
Acknowledgment clears the matching draft. A rejected line stays editable.

After dismissing the keyboard or a brief interruption, tap **草稿** in
place of **整行** to resume editing. The keyboard button still opens live
input without changing your draft. The page keeps the last
confirmed text within the length limit and its selection in memory only.
The power button asks for confirmation if you have an unsent line.
Canceling, refreshing the page or ending the session discards the draft.
On slow connections, **输入发送中** shows how many actions are queued.
Check unconfirmed input on the desktop before sending again. Reconnecting
never resends a line.

On a verified JWM X11 desktop with control enabled, tap **JWM** for
50 native actions grouped by common tasks, windows, workspaces, layouts
and monitors. **常用 → 启动器** opens the launcher and brings back the
keyboard, arrow keys, Enter and Esc. **工作区** lets you jump between
workspaces 1–9. **分屏** can change focus or move a window to another
monitor. Use **切屏** to change only the phone's view.
The host maps each action ID to a fixed JWM command and arguments.
Custom desktop key bindings do not affect these buttons.

Tap **快捷键 → 常用** to reach Home, End, Page Up, Page Down, Delete and five
shortcuts on the desktop. **收起** closes the panel. The focused
application interprets Ctrl+A, Ctrl+C, Ctrl+V, Ctrl+Z and Ctrl+F. In a
terminal Ctrl+C can interrupt a command. Copy and paste use the desktop
clipboard only.

Session details show the route, permissions, resolution and time left.
Expand **连接详情** to see a recent request round trip, total JPEG and
H.264 bytes, decoded frames per second and recent video bitrate. These
counters exclude audio, file transfers and protocol overhead. The request
time includes processing and transport but does not measure input to display.

The first frame is always a JPEG. At the original zoom level, compatible
browsers then use WebCodecs and an H.264 stream over the same TLS route.
The host limits unacknowledged pictures by frame count and byte budget.
Decode feedback selects 12, 24, 30 or 60 fps targets at 480, 1400, 3800 or
6000 kbps. When a picture arrives in multiple reads, the browser can
estimate delivery capacity from real video bytes. A low rate holds back
upgrades even when the current stream is smooth. A still desktop sends
heartbeats. Each receipt covers only pictures already drawn. A heartbeat
can advance a receipt while the decoder has no outstanding pictures.
The browser batches receipts for 85 ms from the first new draw, even
when the previous reply is still pending. Only one request can be in
flight. A stream that polls just before the shared 15 ms capture interval
expires can use a newer cached image immediately or retry once at the
deadline. The retry checks frame and byte limits again.

After the first video draw, a picture still waiting for output 1.7 seconds
after submission triggers recovery even if heartbeats continue. The browser
pauses input until a fresh image arrives. Two simultaneous streams are
allowed. A busy worker, unsupported decoder or failed stream leaves JPEG
polling available.
**流畅视频** switches streaming on or off for this session.

Active JPEG polling targets a 110 ms period including transfer and decoding,
with at least 20 ms between a completed frame and the next request.
After ten unchanged confirmations the browser waits 350 ms between requests.
A new image or acknowledged input restores active polling.
**省流量模式** keeps this browser on the overview and waits 500 ms between
requests even during input. When all overview viewers use this setting,
the host also increases JPEG compression.

The page hides the frame and pauses input when the browser goes into the
background. During a brief interruption the page retries automatically.
Tap **立即重试** to retry sooner. Input stays paused until a fresh image
arrives. Unconfirmed input is discarded. If the first QR pairing was
interrupted, stay on the page and tap **重试配对** before the invitation
expires. Sessions
end after 90 seconds without authenticated requests or 30 minutes after
connection. Remembered shares return to standby. A four-second input timeout releases a held drag even while frames
are still being requested.

The browser requests JPEG snapshots up to 1280 × 960 for the overview.
Zooming in or selecting a monitor automatically requests a sharper JPEG
up to 2560 × 1920. Both limits apply to the entire authorized capture,
preserve its aspect ratio and never enlarge the original. Session details
show **高清** once the sharper image arrives. If a detail request fails,
the browser recovers with an overview and retries detail after 30 seconds.
Other browsers can continue using their own zoom level and resolution.

Use the four-corner button for fullscreen. If the browser declines, only
the toolbar is hidden. In a remembered session open **设备** to save links
to other desktops or see home screen installation instructions. Only a
clean HTTPS bookmark ending in `/connect` is accepted. A shortcut launches
the current bookmark. A standalone web app with separate storage will
need **Add browser** once. Installation and the offline retry page depend
on browser support and certificate trust. No desktop data is cached.

### Optional browser permissions

The desktop owner selects a paired browser under **Ctrl+D → Permissions…**.
Match the ID shown under **设备**. All extras default off and require
control. Saving changes disconnects that browser's active control session.
The CLI replaces the entire set in one command. For example, run
`jwm-remote phone-access set-permissions home BROWSER --allow-files --allow-clipboard`
or omit the flags to remove all extras. A temporary share accepts the same
flags with `phone --allow-input`.

- **传输** sends text explicitly in either direction (32 KiB). Tap
  **从电脑复制到手机** to copy desktop text to the phone or **仅预览**
  to preview it without overwriting the phone clipboard. If the browser
  blocks writing, retry with **复制到手机** or copy the selected preview
  manually. Your unsent draft stays separate. Nothing auto-pastes.
  File uploads go into `JWM Remote/Inbox` under the desktop's
  Downloads directory. Downloads come only from `JWM Remote/Outbox`.
  The limit is 64 MiB per file. Each session can publish up to 64 files
  and upload up to 256 MiB, including data sent before cancellation.
  Keep the transfer tab open. A name collision cannot overwrite a file.
- **会话 → 电脑声音** requires `--allow-audio`, `pactl`, `parec` and a
  PulseAudio-compatible output monitor. System output includes other apps and calls.
  One listener at a time. Playback stops when the page is hidden.
- **设备** can wake a registered computer on this desktop's LAN with
  `--allow-wake`. Use **Ctrl+D → Add a wake target…** or
  `jwm-remote wake add office --mac 02:00:00:00:00:01 --source 192.168.1.50`.
  Substitute the actual target MAC and the sender's private interface.
  The sender must stay awake. A successful send does not prove a boot.
- `--direct-ip 192.168.1.50` allows an optional WebRTC data channel on
  that LAN. The phone upgrades video, feedback and input only while
  streaming, after joining over HTTPS. Losing the path returns to the
  original route with a fresh frame, without replaying input. Authentication,
  clipboard, files, wake and sound stay on HTTPS. No public UDP mapping,
  external STUN service or TURN server is needed.

On JWM Wayland, start a [foreground phone share](#wayland-desktop-sharing).
The host asks for local confirmation before granting input, clipboard or
sound. Locking, switching virtual terminals or changing an approved output
ends the share. Automatic phone access requires a logged-in X11 session.

On X11, detection of the built-in JWM lock screen or monitor unlock
prompt stops the session.
Losing a previously observed JWM IPC connection also ends sharing. Stop
manually before using a third-party X11 locker, which may be invisible to
JWM. Only manual shares can run without JWM IPC on a standalone X server.

To check pairing, permissions, changed frames and XTEST events on isolated
Xvfb displays, run `python3 -B scripts/test-remote-phone.py target/debug/jwm-remote`
with Xvfb, x11-utils, xmessage and xdotool available. Run
`python3 -B scripts/test-remote-phone-pairing.py target/debug/jwm-remote`
with ImageMagick, xclip, OpenSSL, Python Playwright, Chromium, Pillow and zxing-cpp to scan
two actual desktop QR codes and check browser restart and revocation.
To also exercise automatic access and native shortcuts, run the test under
a private PID namespace so the helper discovers only the test WM. The
test substitutes a local systemctl fixture and starts the actual worker
on Xvfb. The launcher test uses software GLX.

```bash
unshare --user --map-current-user --pid --fork --mount-proc \
  python3 -B scripts/test-remote-phone-pairing.py target/debug/jwm-remote --jwm target/debug/jwm
```

Run `python3 -B scripts/test-remote-phone-hub.py target/debug/jwm-remote`
to exercise the graphical setup and shutdown on a private X11 display.

Run `python3 -B scripts/test-remote-phone-relay.py target/debug/jwm-remote`
to check the relay locally. Add `--netns` to place the desktop and phone on
disjoint networks with only the relay connected to both. This option
requires Python 3.12+, Linux user and network namespaces, iproute2 and
util-linux. These tests use local servers only.

With Playwright and Chromium installed, run
`node scripts/test-remote-phone-browser.cjs` to check touch layouts,
one-handed zoom, precise trackpad motion, one- and two-finger scrolling,
pan mode, dragging, configured JWM swipes, data saving and recovery against
a simulated desktop. With Playwright WebKit installed, run
`node scripts/test-remote-phone-browser.cjs --webkit` to check touch
activation, keyboard focus and resizing, view-only zoom previews and
the layout around display cutouts.

On Linux with Python 3.12+, python-xlib, Playwright Chromium, iproute2,
nftables and unprivileged user namespaces, run the following against a
release build. The network tests use private namespaces. The sound test
also needs PipeWire, WirePlumber, Pulse utilities, D-Bus and FFmpeg.

```bash
bin=target/release/jwm-remote
unshare --user --map-root-user --pid --fork --mount-proc \
  python3 -B scripts/test-remote-phone-stream.py "$bin" --netns --direct --slow-start
unshare --user --map-root-user --pid --fork --mount-proc \
  python3 -B scripts/test-remote-phone-stream.py "$bin" --netns --bandwidth --latency-samples 10
unshare --user --map-root-user --pid --fork --mount-proc \
  python3 -B scripts/test-remote-phone-extras.py "$bin" --test-wake
python3 -B scripts/test-remote-audio.py "$bin" --phone
```

The stream test counts decoded frames and browser animation intervals with
a new picture separately. With `--latency-samples`, each tap moves the actual
X11 pointer across the desktop. The test measures from browser pointer-down
to the first animation callback showing the changed X11 marker in the video
canvas. This includes input, capture, encoding, transport and decoding.
The marker is isolated from the animation. Each sample requires a fresh
draw and a successful input reply, which can arrive in either order.
The `jwm_phone_tap` JSON lines report release, send, reply and visibility
offsets in milliseconds on the same browser clock. Physical touchscreen
and display scanout delays are outside the measurement.

Use `--feedback-delay-ms 150` to hold each video receipt for 150 ms during
the relay frame rate and tap measurements. Input and video delivery proceed
normally. This isolates the effect of delayed acknowledgements on the
stream's budget. The bandwidth test uses synthetic traffic shaping on a
private link. See `docs/benchmarks/remote-interaction/` in the source tree
for paired examples.

## Internet relay

For browser access, use the [phone relay](#phone-relay) setup above.
The steps below connect two JWM desktops.

When the computers are on different networks, both can make outbound TCP
connections to a server you operate. This works even if neither desktop
has a public IP address. Only the server needs a reachable port. The host
opens no listening socket by default and neither desktop needs port forwarding.
All session traffic travels through the relay, so choose a server with
enough bandwidth and low latency to both endpoints.

For Ubuntu 24.04, see the [step-by-step server setup (中文)](remote-relay-server.zh-CN.md)
with the [systemd unit](../packaging/jwm-remote-relay.service) and a dedicated
unprivileged service account.

To share a tested Linux binary with a new X11 computer, run
`python3 scripts/package-remote.py target/release/jwm-remote`. The two
[standalone packages](remote-packages.zh-CN.md) contain no keys or invitations.
Use `--server-binary FILE` for a separate, smaller server build.

Use a build with the `relay` command on all three machines. The server runs
without a graphical session. The helper still needs its shared libraries,
including `libxkbcommon`. A minimal helper build is
`cargo build --locked --release --no-default-features --features remote-x11 --bin jwm-remote`.

### Add a computer

With an existing relay, use a unique ID for each new desktop. You can
keep the server running and the desktop key stays on the two computers.

If the controller has idle automatic phone access, choose **Ctrl+J →
Quick invite…**. Keep the dialog open and send the code privately.
On the new computer copy the full code, open Remote Control, press
**Ctrl+V**, verify the ID and controller, then choose **Join**. The
shortcut also works in **Devices** and **Set up a computer**. Canceling
before confirmation leaves the code available until expiry. The code
contains a one-use credential and a public certificate. Anyone holding
the unclaimed code can receive the keys for up to two minutes. Esc
cancels a pending code. No new sharing starts without a separate choice.
The CLI equivalents are `invite ID --quick` and `enroll` (paste at the
prompt). Disconnect active phone sessions first or use an encrypted file.

For an encrypted file, follow these steps.

1. On the trusted controller, open Remote Control and press **Ctrl+J**.
   Choose **Invite a new desktop…**, supply the relay address and private
   relay access key if prompted, then choose a device ID and local name.
2. Transfer the encrypted `.jwminvite` privately. Send its passphrase
   separately. The file contains the relay access key and that one desktop's
   key. It is reusable and has no expiry. Reissuing an ID reuses its key.
3. On the new desktop, choose **Ctrl+J → Join as a desktop…** and check
   the relay and ID. Importing the invitation leaves sharing off. Choose
   a temporary view-only share first or separately allow input. Enable
   background sharing only if the computer should accept future sessions.
4. On the controller press **F5**, select the saved desktop and connect.
   **Ctrl+Enter** limits this session to viewing without clipboard access.

For a one-session share the desktop strip reports registration, reconnects,
and desktop authentication. **Viewer connected** shows the actual negotiated
input and clipboard permissions. **No input · Send copies** means
the viewer can receive new copies from this desktop without controlling
it. The clipboard label disappears after sharing is switched off and
the restriction is confirmed.
**Stop sharing** ends this host, as does a JWM lock or the viewer disconnecting.

The GUI's opt-in login service uses `--display auto-single`. It only shares
when the user has one identifiable JWM X11 desktop. The existing `--display
auto` behavior for manual connections is unchanged. With several active
logins, use a one-session share on the intended desktop.

The CLI can also create a file and install it. Enter passwords when prompted.

```bash
# On the controller with relay.key in the default configuration directory
jwm-remote invite office-pc --relay relay.example.org --output office.jwminvite --view-only
# On the new desktop
jwm-remote enroll --file office.jwminvite
jwm-remote host --relay office-pc --once
```

`--view-only` on an invitation sets the controller's local preference.
The host controls the actual grant. To use the older secret line format,
omit `--output` and pass the result privately to `jwm-remote enroll`.
To move access to a different **controller**, use **Back up one connection…**
under **Ctrl+J** or [back up all saved connections](#move-to-another-controller).

### Desktop devices and connection options

**Ctrl+D** opens **Devices** with all computers, paired browsers, wake
targets and tools. Select a category or use **Tab** and **Shift+Tab** to
switch categories. Search words can appear in any order. Switching
categories keeps your search. Click **×** or press **Esc** to clear it,
then press **Esc** to return to the hub. **Ctrl+N**, **Ctrl+P** and
**Ctrl+V** stay available even when no rows match.

Choose a computer in **Devices** or press **F2** on its row in the hub.
On the desktop being shared, select **Desktop access → Customize…**
to grant clipboard content and direction, sound or a private LAN listener.
For control with one-way text and images, choose **Control + send copies**
on the desktop. On the viewer, select the saved connection, press **F3**
(**Receive copies**), review the scope and choose **Connect once**.
For two-way text and images, choose **Control + copies both ways** on
the desktop and press **F4** (**Copy both ways**) on the viewer. The viewer
may send your current clipboard immediately when you connect.
Both shortcuts keep the saved keyboard and mouse setting and leave the
profile unchanged. For repeated use, save **F2 → Clipboard… → Text and
images → Receive only** or **Both ways**. Both peers must opt into
[clipboard sharing](#clipboard-sharing).
File copies require the files mode and a permitted direction on both ends.

To try LAN first, enable **LAN + relay** on the host. Save its private
IPv4 address under **F2 → Network route → Prefer LAN…** on the viewer.
An unreachable LAN falls back to the relay. The same desktop key is
required on both paths. A failed authentication is terminal. A connected
session stays on its current route. **Connect with options…** can request
sound or up to two reconnect attempts for that session. An eligible retry
after cleanup checks the routes again. A one-session host stops on disconnect.

```bash
# On the desktop
jwm-remote host --relay office --lan-listen 192.168.1.50 --allow-audio
# On the viewer
jwm-remote connect --relay office --prefer-lan 192.168.1.50 --audio --reconnect-attempts 2
```

Sound requires `pactl` and `parec` on the host and `paplay` on a desktop
viewer. Before listening, select the desired default output on the host.
It includes sounds from other applications and calls. Both desktop and
phone sessions use `pactl get-default-sink` and `pactl --format=json list sinks`
to identify that output's monitor when audio starts. If the lookup fails
or the monitor is ambiguous, audio stays off. The desktop remains usable.
Start a new sound session after changing outputs.
The optional Hello flag 0x10 negotiates 20 ms blocks of 24 kHz mono
signed 16-bit little-endian PCM (record kind 55) after first frame
confirmation. With sound off the legacy Hello is unchanged. Older hosts
can reject an explicit sound request. Viewer audio and reconnect consent
are never saved in a profile. Private LAN preferences stay local on restore.

While the viewer is stalled, the host skips whole sound blocks if another
record owns the writer or the socket has no space. This can cause a short
gap in playback. It keeps optional sound from holding up a display switch
or the next picture. Once a sound record starts, its 600 ms write deadline
still applies. A failed or partial write ends the session.

### Set up two independent keys

Run these commands **once on one desktop**. Use an authenticated channel to
transfer the files. Create the private directory on the other machines as
well, keep the files owned by the account running the helper and use mode
`0600` for each copy.

```sh
install -d -m 700 "$HOME/.config/jwm/remote"
jwm-remote keygen --output "$HOME/.config/jwm/remote/relay.key"
jwm-remote keygen --output "$HOME/.config/jwm/remote/desktop.key"
```

| File | Relay server | Host desktop | Viewer desktop |
| --- | --- | --- | --- |
| `relay.key` grants access to the private relay | Yes | Yes | Yes |
| `desktop.key` authenticates the desktop session | **Never** | Yes | Yes |

Use a fresh desktop key for each host. Both endpoints check that their
relay and desktop keys differ, including when the same key was copied
under two names. Anyone with the relay key can claim a free ID or interrupt
pairing. Share it only with trusted users and rotate it if compromised.

### Start the three processes

1. On the server, run as an unprivileged user. Allow inbound TCP on the
   selected relay port in the server firewall and cloud network policy.
   The example listens on all IPv4 interfaces. The default listener is
   loopback only. You can bind a specific server address instead.

   ```sh
   jwm-remote relay --listen 0.0.0.0:48221 \
     --relay-key-file "$HOME/.config/jwm/remote/relay.key"
   ```

2. On the desktop being shared, replace `relay.example.org` with the server's
   DNS name or IP. Wait for `registered at relay`.

   ```sh
   jwm-remote host --relay home@relay.example.org \
     --relay-key-file "$HOME/.config/jwm/remote/relay.key" \
     --key-file "$HOME/.config/jwm/remote/desktop.key" --once
   ```

3. On the viewer, use the same routing ID, server and keys.

   ```sh
   jwm-remote connect --relay home@relay.example.org \
     --relay-key-file "$HOME/.config/jwm/remote/relay.key" \
     --key-file "$HOME/.config/jwm/remote/desktop.key" --view-only
   ```

After confirming the desktop, restart the host with `--allow-input` and
replace `--view-only` on the viewer with `--grab-input` for X11 control.
Press **Ctrl+Super+F12** to release the grab. Clipboard access still requires
`--allow-clipboard` on the host and `--receive-clipboard` or `--clipboard`
on the viewer. For a slow link, try `--quality economy` on the viewer or lower the host's `--fps`.

The route is `ID@HOST[:PORT]` with default TCP port `48221`. For example,
`home@[2001:db8::10]:48222` selects a different port on IPv6. IDs are
case-sensitive, 1–48 ASCII letters, digits, dots, underscores or hyphens,
starting with a letter or digit. The ID is a routing label visible to the
relay. Keep secrets out of it. To share in both directions, give each
computer its own host ID and desktop key.

`host --relay` excludes `--listen`, `--allow-lan` and SSH's `--key-stdin`.
On `connect` and [managed sessions](../adapters/remote-session/README.md)
(`jwm-remote session`), use the two relay flags in place of the positional
host address. Existing backend, source selection, input and reconnect
restrictions apply. The helpers never fall back to a direct connection.

### Move to another controller

Use **Remote Control** (`jwm-remote pick`) on two machines with the backup
feature. The relay and the computers being controlled can keep running their
existing versions. You can reuse the same file for subsequent moves until a
key, address or saved connection changes.

1. On the controller with the saved connections, choose **Back up** (Ctrl+B).
   If there are multiple relays, choose one. Review the desktops and enter a
   unique passphrase of at least 12 characters twice. Save the passphrase
   separately. There is no password reset for this file.
2. Copy the resulting `JWM-Remote-*.jwmremote` file from Downloads to the new
   controller's Downloads folder. Keep the file private. Anyone with the file
   and passphrase can use its keys, even when a profile defaults to view-only.
3. On the new machine, choose **Restore** (Ctrl+R), select the file and enter
   the passphrase. The hub also looks in the desktop and home directories.
   Review the relay, names, IDs and input preferences. Select **Restore** with
   the mouse or Tab then Enter. Cancel is selected initially.
4. The summary checks relay authentication and registration without taking a
   desktop session. If the relay is unreachable, the local settings remain
   installed. Open a saved connection to verify its desktop key.

The same workflow is available in a terminal, including on a headless machine.
Only restore files from a trusted controller. The commands read a hidden
passphrase from the terminal or one line on stdin when piped. The passphrase
is never a command-line option.

```bash
# Old controller. Omit the path to use a timestamped file in Downloads.
jwm-remote backup desktops.jwmremote
# New controller. Add --offline to skip contacting the relay.
jwm-remote restore desktops.jwmremote
jwm-remote pick
```

With multiple relays use `backup --relay HOST[:PORT] FILE`. Each file contains
one relay's address, access key, saved relay profiles and their desktop keys.
The file uses a random salt, Argon2id (64 MiB, three passes, four lanes,
[RFC 9106 section 7.4](https://www.rfc-editor.org/rfc/rfc9106.html#section-7.4))
and authenticated XChaCha20-Poly1305 encryption. Export refuses to overwrite a file.

Restore rebuilds local paths under `$XDG_CONFIG_HOME/jwm/remote` and creates
private profiles. A fresh controller can now use `jwm-remote connect --relay ID
--grab-input`. Display selection resets to automatic. Clipboard sharing is off
for new connections. Existing preferences for matching profiles are preserved.
A conflicting default relay, different key or profile name pointing elsewhere
blocks the import. SSH, LAN, recent-only targets, host identity and autostart
are excluded. Restoring never starts a host. To share a new desktop, use
`invite` and `enroll` separately.

### Relay behavior and troubleshooting

- Both sides authenticate to the relay with a separate Noise handshake
  context before registering or requesting an ID. The relay pairs one
  waiting host with one viewer. The desktops then perform the usual
  [transport v3 handshake](#transport-encryption) end to end using their
  private desktop key. The server sees addresses, IDs, traffic sizes and
  timing. It can drop or misroute traffic, but the relay key alone cannot
  authenticate a desktop session or decrypt its contents.
- After pairing, each desktop has one absolute eight-second deadline for
  desktop authentication and capability negotiation. These exchanges span
  both network legs several times. A direct viewer also gets eight seconds
  through the final acknowledgement. A direct host still requires authentication
  and the initial client request within five seconds. These deadlines never
  restart on individual reads or writes.
- A missing host fails immediately. Check the ID and host registration.
  A duplicate host cannot take over an ID. A second viewer is refused
  while the host is busy. Registration failures point to the relay address
  or access key. Desktop authentication failures after pairing require
  checking the desktop key on the two endpoints.
- A waiting host exchanges heartbeats every 10 seconds. It retries transient
  transport loss with backoff from 1 to 30 seconds. On a network change,
  a previously registered host allows up to a minute for a stale registration
  to expire. A new host cannot replace it. A failed desktop
  handshake leaves `--once` available. A persistent host registers again
  after a completed session. Stop the host with Ctrl+C to stop sharing.
- Each relay supports up to 32 simultaneous desktop IDs. Phone sharing has
  a separate budget of 64 sockets. A phone host normally holds four slots.
  Leave headroom for replacement sockets while responses finish. The phone
  route file may contain up to 256 entries and 64 KiB. At most 16 pending
  handshakes are admitted, with up to 4 per source IP and an 8-second
  registration deadline. A paired connection idle for 60 seconds is closed.
  The relay makes no outbound connections and provides no account directory,
  NAT hole punching or hosted public service.

### Test an existing Internet relay

On Linux, install Xvfb, xdotool, python3-xlib and python3-psutil. Replace the
example endpoint with your relay. The test generates its own routing ID and
desktop key and leaves the running server and its key unchanged.

```sh
python3 -B scripts/test-remote-relay.py target/release/jwm-remote \
  --external-relay relay.example.org:48221 \
  --relay-key-file "$HOME/.config/jwm/remote/relay.key" --require-public
```

Two private Xvfb displays on this computer use the same relay. The test reads
actual viewer pixels, checks that view-only input stays local, verifies pointer,
key and button state in control mode, and waits for host re-registration after
each disconnect. `--require-public` checks both established TCP connections
for the same public IP and port. Omit it to test a private address. Testing
from one network covers only that network's path to the relay.

### Test without a public server

The test starts two private Xvfb displays and generates temporary keys.
It checks both authentication layers, frame presentation, pointer input,
relay restart, host re-registration and viewer shutdown. The default run
uses loopback and needs Xvfb and xdotool.

```sh
python3 -B scripts/test-remote-relay.py target/release/jwm-remote
python3 -B scripts/test-remote-relay.py target/release/jwm-remote --nat
```

To exercise the graphical hub, install `python3-xlib` and `xrandr` as well.
The following test uses disposable profiles, a loopback relay and two private
X servers. It checks shortcut handoff, connection management, recovery from
an offline host, view-only permissions and normal control after the preview.

```sh
python3 -B scripts/test-remote-hub.py target/release/jwm-remote --jwm target/release/jwm
python3 -B scripts/test-remote-onboarding.py target/release/jwm-remote --jwm target/release/jwm
python3 -B scripts/test-remote-backup.py target/release/jwm-remote
```

`python3 -B scripts/test-remote-packages.py target/release/jwm-remote`
checks both manifests and an installation in a disposable home. With
Bubblewrap, systemd-analyze and Linux user namespaces available,
`scripts/test-remote-relay-install.sh target/release/jwm-remote` tests
upgrade and rollback in an isolated filesystem with simulated systemd.

The optional `--nat` run of `test-remote-relay.py` puts each desktop at `10.22.0.2` behind a separate
router in temporary Linux network namespaces. Both routers allow outbound
TCP only to the test relay. The test starts with an 80 ms simulated
round-trip delay, then pairs a new viewer at 1,800 ms RTT to exercise slow
desktop negotiation. It stops the relay while a modifier and a mouse
button are held and checks their release on the host. This requires Python
3.12+, `python3-xlib`, unprivileged user namespaces,
`unshare`, `nsenter`, `ip`, `tc` with netem, `nft` and `sysctl`.

## Quickest: over SSH

SSH diagnostic relay output is best-effort: it uses a supervised local `/bin/cat`
(from coreutils) to keep a slow or undrained stderr sink from blocking host
readiness. This helper is required for `jwm-remote ssh`; a missing helper reports
a startup error before SSH is launched. A private Unix packet socket carries
records of up to 16 KiB plus the newline. Long text records are visibly
truncated. Telemetry JSON is forwarded whole within that limit. When the relay
fills up, it drops records to keep control responsive and reports the drop
count when space returns. Shutdown gives the helper 200 ms to drain, then kills
and reaps it.
No diagnostic output thread is detached, and the original stderr flags, shared
file offset, and append mode are preserved. Concurrent SSH sessions share one
helper; the last session releases it. While SSH is active, remote-module diagnostics
(including the client and viewer) use this sink. Other CLI parsing/final error output and interactive source-selection
prompts are not redirected. Lock contention may also drop messages; ordering is
best-effort across threads. Forced helper termination may lose accepted records
that have not reached stderr, so the reported drop count is not a delivery guarantee. Linux uninterruptible
filesystem writes can still delay process reaping; this is not a hard kernel-I/O
shutdown guarantee.


Log in over SSH as the user of the running desktop and install compatible
`jwm-remote` builds on both ends. The remote desktop defaults to X11.
To request a JWM Wayland desktop, choose **SSH · Wayland** in the connection
picker or use `--wayland-desktop`. The local viewer follows your current
desktop independently. Use `--viewer-backend x11` or
`--viewer-backend wayland-desktop` to pin the local window.

Both helpers must also use the same application protocol. Builds can both print
`jwm-remote 0.2.0` while speaking different protocols; compare the `Local protocol`
line from `jwm-remote doctor` on each machine. An older host may report
`client hello has an invalid length` for a newer viewer with a full keymap.
Update both helpers together in that case.

```bash
jwm-remote ssh user@desktop --wayland-desktop --grab-input
jwm-remote ssh user@desktop --wayland-desktop --view-only
jwm-remote ssh user@desktop --wayland-desktop --share-all-monitors
jwm-remote ssh user@desktop --grab-input
jwm-remote ssh user@desktop --grab-input --monitor DP-0   # one monitor
jwm-remote ssh user@desktop --receive-clipboard           # copy there, paste here
jwm-remote ssh user@desktop --grab-input --clipboard      # copy and paste both ways
```

**Remote Wayland approval** is required for each SSH launch, including
view-only. On the host keyboard press **Ctrl+Shift+F12** within 30 seconds
to accept, **Esc** to decline, or **Ctrl+Shift+F12** again to revoke.
A pending request is withdrawn if SSH closes. For viewing without
other permissions, the helper requires desktop protocol version 5 and
fails if the compositor cannot obtain approval.

The SSH helper takes the following steps.

1. Generates a fresh 256-bit key for this one session and hands it to the
   other machine on the SSH channel's standard input (`host --key-stdin`).
   No key file is written, copied or kept.
2. Starts `jwm-remote host` there on a random loopback port, for one session
   (`--once`), with input unless `--view-only`. The
   [clipboard](#clipboard-sharing) stays off unless you pass
   `--receive-clipboard` or `--clipboard`. Nothing listens on the LAN.
3. For X11, `--display auto` finds the display from your running JWM session.
   For Wayland the helper uses the remote `WAYLAND_DISPLAY` or `wayland-0` in
   the remote `XDG_RUNTIME_DIR`. Use `--wayland-display wayland-1` or an
   absolute remote socket path to select a different socket. It waits for
   approval before listening. It never falls back to X11. Use `--monitor`
   for one output or `--share-all-monitors` for the display switcher.
4. Forwards a local loopback port to that host with `ssh -L` and opens the
   viewer on it. The window title names the machine:
   `user@desktop (DP-0) - JWM Remote - keyboard + pointer; ...`.

Closing the viewer, Ctrl+C or killing it closes the SSH channel, and a host
started with `--key-stdin` stops when its standard input closes. On a dropped
network the remote sshd may hold the channel open for much longer, but the
session's own idle timeout ends it within seconds and the one-session host
exits with it. Either way nothing stays running on the other machine.

The session runs inside the SSH tunnel and also uses JWM's authenticated
transport. The SSH login does not replace approval of a Wayland share.

### Automatic hardware video

Build the helper on both machines with `remote-h264`. This feature uses the
system FFmpeg development libraries (`libavcodec`, `libavformat`, `libavutil`
and `libswscale`), `pkg-config`, and `libclang`. The built helper needs
compatible FFmpeg shared libraries and working video drivers at runtime.

```sh
cargo build --locked --release --bin jwm-remote --features remote-h264
jwm-remote ssh user@desktop --monitor DP-0 --grab-input
```

Ordinary SSH and direct desktop connections negotiate the codec from
hardware available on both peers. Eligible standalone X11 and JWM Wayland
desktop hosts offer hardware video automatically. A host configured with `--jpeg-quality`,
`--jpeg-quality-floor` or `--fixed-jpeg-quality` uses JPEG by default. An
explicit `--allow-h264` takes precedence and limits hardware video to H.264.
Add `--allow-hevc444` alongside it to allow HEVC as well. [First LAN connection](#first-lan-connection)

When available, HEVC 4:4:4 keeps full chroma resolution for colored text and
thin lines. Its NVENC target is 10 Mbit/s, with a larger rate-control buffer
to preserve more detail on static desktop keyframes. The viewer prefers
NVIDIA hardware decoding. H.264 4:2:0 uses a 6 Mbit/s target and tries VA-API
first. Negotiation falls back from HEVC to H.264 and then to JPEG as needed.
For a lower video rate, use `jwm-remote ssh user@desktop --low-bandwidth`.
This sets a 3.8 Mbit/s target for either negotiated hardware codec, retaining
the HEVC 4:4:4 preference. A peer without hardware video can still fall back
to JPEG. The option can be saved in an SSH profile for the Remote Control Hub.
Install updated, hardware-enabled helpers on both sides for the bitrate target.
For an individual Wayland window, scoped control and presentation-proof
modes use JPEG. A fixed window can opt into H.264 for view-only use when both endpoints
support it and the compositor allows compatible DMA-BUF capture. See the
[native Wayland capture contract](remote-wayland-source.md#narrow-capture-contract).
X11 individual-window capture and sessions requesting JPEG-specific extensions
use JPEG. Pass `--jpeg` to `ssh` or `connect` to
select JPEG for that session. An explicit SSH `--jpeg-quality` also selects
JPEG. Custom SSH helpers selected by `--remote-command` should support a
read-only `host --help`. A direct connection retries once with JPEG when a
compatible older host returns the authenticated unsupported-profile response
before accepting the session.

On large HEVC 4:4:4 frames, each peer can use up to four CPU workers for
color conversion. While a recent frame awaits a draw acknowledgement, the
host skips encoding an exact RGB duplicate so the next visual change can
use the available frame credit. These skips count toward `unchanged-suppressed`.
An acknowledgement allows identical frames to refine the picture again.

Both hardware modes retain the X11 capture, cursor, source selection and draw
acknowledgement paths. The viewer decodes frames in wire order and can skip
presentation of older decoded frames. A new source or geometry starts with a
fresh keyframe. An odd visible size uses even padding inside the codec and is
cropped back before display. The viewer area sets the requested resolution,
so enlarging the window can preserve more source detail.

### One key for a machine you use often

For a pair of LAN hosts, set up [Super+R for bidirectional LAN control](#superr-for-bidirectional-lan-control).

Bind the command in `config_x11.toml`, one key per monitor if you like:

```toml
[[keybindings.keys]]
modifier = ["Mod4"]
key = "r"
function = "spawn"
argument = ["jwm-remote", "ssh", "user@desktop", "--grab-input", "--monitor", "DP-0", "--notify"]

[[keybindings.keys]]
modifier = ["Mod4", "Shift"]
key = "r"
function = "spawn"
argument = ["jwm-remote", "ssh", "user@desktop", "--grab-input", "--monitor", "DP-2", "--notify"]
```

A machine has one session at a time, because one host captures a screen at a
time; a lock in `$XDG_RUNTIME_DIR` records which monitor it shows. Pressing
the key of the monitor already shown brings its window to the front. Pressing
another monitor's key **switches**: the open viewer is closed the way its close
button does it, its host stops, and the new monitor opens — about 1.2 seconds
on a LAN. A press while a session is still connecting does nothing.

The session lock keeps its existing filename across upgrades. The runtime
directory must be an absolute, non-symlink path owned by the current user,
without group/other write access. If `XDG_RUNTIME_DIR` is unset, the same checks
apply to the per-user `jwm-remote-UID` directory under the system temporary
directory. New directories/files use private permissions; existing normal
0755 directories and 0644 regular lock files remain compatible. Unsafe or
inaccessible paths fail rather than silently selecting a different session
slot. This protects against other local users, not root or another process
running under the same UID.

Older versions could create a group-writable lock with `umask 0002`. If the
error reports mode 0664, verify that the reported path is a regular file owned
by you, then use `chmod 600` on that file. Changing its mode in place preserves
the lock inode used by an existing session.

While the viewer has the keyboard grabbed, every key goes to the remote
machine, these shortcuts included. Press Ctrl+Super+F12 to release it first, then
press the other monitor's key. `--notify` reports a failure
(`ssh could not connect or log in`, a busy desktop, ...) as a desktop
notification, since a shortcut has no terminal. A shortcut cannot answer a
password prompt, so use a key without a passphrase or one loaded in an agent
that JWM's environment can reach.

The helper is looked up in the remote `PATH`, then in the managed bundle at
`/usr/local/lib/jwm/current/bin`. Use `--remote-command PATH` for another
location (a leading `~/` is the remote home), and `--ssh-option OPTION` for
extra `ssh -o` options such as `Port=2222`; your SSH configuration and agent
apply as usual, and password or host-key prompts appear in the terminal.

Failures say where they happened: `ssh could not connect or log in`, `jwm-remote
is not installed on this machine`, or `did not accept the host options` when
the other machine's helper is older than this one. Run `jwm-remote doctor` over
SSH on the other machine to see which session display it would share:

```text
JWM session: DISPLAY ":1" (pid 3035859); `host --display auto` and `jwm-remote ssh` use it
```

## Quick start: two X11 JWM machines

Start on **both** machines with:

```bash
jwm-remote doctor
```

The default preflight prints local protocol versions, build features,
display configuration and key-file metadata. A missing display or unsafe key
metadata returns a nonzero exit. To check a native Wayland socket, use
`doctor --viewer-backend wayland-desktop` for a desktop viewer or
`doctor --viewer-backend wayland` for a scoped session. Both accept
`--viewer-wayland-display SOCKET` to override the local socket. To test the
local hardware video backends, add `--probe-video`. The probes encode and decode
synthetic frames and report their actual backends. Session negotiation reports
the peer's capabilities and the active capture, codec and input paths.

With a hardware build, `doctor --probe-gpu-import /dev/dri/renderD128` decodes an
H.264 fixture on the selected VA-API device and tries to import its NV12
DMA-BUF layers into EGL on that device. To test the active viewer path, use
`doctor --probe-gpu-present /dev/dri/renderD128`. As with `connect`, select
`--viewer-backend x11` for X11 DRI3 or `--viewer-backend wayland-desktop`
for a native desktop viewer. On Wayland this checks same-device feedback,
scales the synthetic picture, verifies four colors after the GPU fence and
requests a real DMA-BUF import. It creates no window and captures no desktop
pixels. Check `--stats-json` during a session to verify actual presentation.
[EGL DMA-BUF import specification](https://registry.khronos.org/EGL/extensions/EXT/EGL_EXT_image_dma_buf_import.txt)

On the Wayland host, use
`doctor --viewer-backend wayland-desktop --probe-gpu-capture /dev/dri/renderD128`
to test synthetic XRGB8888 DMA-BUF conversion and H.264 encoding. The test
also requires VA-API decoding to verify the colors. It checks Wayland socket
metadata without connecting. Live capture still requires matching device
and buffer support from the compositor.

### Capture and viewer capabilities

| Path | Build feature | Video | Input and session limits |
| --- | --- | --- | --- |
| X11 desktop capture and X11 viewer | `remote-x11` | JPEG tiles. With `remote-h264`, H.264 or HEVC 4:4:4 when both peers pass their hardware probes | Opt-in XTEST and clipboard. Direct and relayed viewers can cycle explicitly shared sources and retry eligible transport failures. |
| X11 single-window source | `remote-x11` | JPEG tiles | Explicit one-session grant and view-only, with a separate [native resize opt-in](remote-window-view.md#explicit-native-source-resize-experimental). |
| Native Wayland desktop host | `remote-wayland` | Output, combined desktop or region. JPEG or negotiated hardware video, separate or embedded cursor, optional DMA-BUF capture for a fixed output. | One session. Locally confirmed desktop input, clipboard, file drag and optional sound. Also available to the foreground phone host. |
| Native Wayland desktop viewer | `remote-wayland` | Native presentation feedback, independent cursor, continuous resize and authorized source switching | Desktop keyboard, pointer, scroll, grab, clipboard, file drag, shortcut toggle and eligible direct/relay reconnects. |
| Native Wayland single-surface capture | `remote-wayland` | JPEG tiles and negotiated lossless repair. With `remote-h264`, opt-in DMA-BUF to H.264 for a fixed view-only source. | View-only and managed one-shot control can switch among locally granted windows. Each scoped lease applies to one surface. |
| Scoped Wayland viewer (`--viewer-backend wayland`) | `remote-wayland` | XRGB SHM with presentation feedback. With `remote-h264`, view-only H.264 can use hardware decode and opt-in same-device DMA-BUF presentation. | View-only and managed one-shot control support continuous local resize and explicit selection from an authorized catalog. Managed control requires a fresh input request after switching. Automatic reconnect remains unavailable. |
| SSH convenience command | `remote-x11`, optionally `remote-wayland` | One-session host through a loopback SSH tunnel | Local and remote desktops selected independently. Wayland hosts require physical approval. |

For the individual Wayland modes see [native viewer](remote-wayland-viewer.md)
and [source permissions](remote-wayland-source.md). Legacy peers must match the
application and transport versions printed by `doctor`.

All commands now share a default key path: absolute
`$XDG_CONFIG_HOME/jwm/remote.key`, or `$HOME/.config/jwm/remote.key` when
`XDG_CONFIG_HOME` is unset/empty. Relative configuration/home paths and a missing
HOME are errors, never a fallback into the working directory. Environment values and key paths
are printed with visible escaping so they cannot forge diagnostic lines. Existing explicit
`--key-file PATH` (and keygen `--output PATH`) still take precedence.

For a first setup, create the private parent directory and generate a key
**once on one machine**, then copy that same key securely to the other machine
as described under [First LAN connection](#first-lan-connection). For the HOME
default (when `XDG_CONFIG_HOME` is not set):

```bash
mkdir -p -m 700 "$HOME/.config/jwm"
jwm-remote keygen
```

If `XDG_CONFIG_HOME` is set, create its `jwm` directory instead; it must be an
absolute path. `keygen` refuses to overwrite an existing key and reports a
missing parent. `keygen` and `doctor` do not create parent directories or repair
permissions.
Do not generate two different keys for the same connection. Run `doctor` again
after copying the key; its output never contains key bytes.
A key path replaced by a FIFO between the initial check and opening is rejected
without waiting for a FIFO writer. Ownership, private permissions and symlink
rejection are unchanged; this is not a timeout for slow filesystem/device I/O.

Start with viewing only:

```bash
# Replace the example address with the host machine's actual LAN IP.
# Host
jwm-remote host --listen 192.168.1.50 --allow-lan

# Viewer
jwm-remote connect 192.168.1.50 --view-only
```

The default port is 48221: `HOST`, `HOST:48221`, `[::1]`, and `[::1]:48221`
are accepted. `host --listen` now accepts the same omitted-port convenience:
`jwm-remote host --listen LOCAL_IP --allow-lan` uses port 48221. `LOCAL_IP` must
be an address belonging to the **machine running the host**, not the viewer's
address. A hostname is also accepted; the parser does not look it up, and the
existing system bind operation resolves it when the host actually starts.
A bare IPv6 address always uses the default port; bracket it to specify another
port. Existing explicit ports and IPv6 scope-zone spelling are passed through
to the system bind. Named zones are resolved on the **host** for `--listen`;
the link-local address must already be configured on that interface. A zone
does not bypass the `--allow-lan` requirement for non-loopback listeners. For example, `--listen '[::1]:48221'` is explicit IPv6.
The host also preserves explicit port `0`: the OS chooses an available port,
and the viewer must use the actual port printed by the host. `connect` still
rejects port 0.

For link-local IPv6, `connect` also accepts a viewer-local interface zone, for
example `jwm-remote connect '[fe80::1234%enp3s0]:48221' --view-only` or
`jwm-remote connect 'fe80::1234%enp3s0' --view-only` with the default port.
Use the interface name (or numeric scope ID) on the **viewer**, not the host;
interface names can differ between the machines. Quote the address in the shell.
Parsing preserves the zone and leaves its lookup and routing to the operating
system. It does not discover interfaces, change permissions or firewall rules,
or guarantee link-local reachability across different network links.

`host` still binds `127.0.0.1:48221` by default. A listener resolved to a
non-loopback address still needs `--allow-lan`; omitted ports never grant that
permission. None of these conveniences opens a firewall or enables LAN access.
Restrict the host firewall to the intended trusted subnet yourself.

To control the machine, stop/restart the host with `--allow-input`, then run:

```bash
jwm-remote connect HOST --grab-input
```

Click the viewer to take control. Press **Ctrl+Super+F12** to release input;
close the viewer to disconnect. Use `--escape-key Pause` for Ctrl+Super+Pause if
needed. Clipboard stays off unless the host has `--allow-clipboard` **and** the
viewer has `--receive-clipboard` or `--clipboard`.

### Know what is connected

The viewer terminal reports connecting, authentication/negotiation, waiting for
the first frame, and finally connected **after a frame is drawn and ACKed**. This is the existing viewer draw/ACK
contract, not a guarantee that a physical display has completed scanout.
The title shows the negotiated permissions, including view-only and
pointer-only when keyboard maps differ. On both desktop viewers it shows
the effective clipboard content and direction alongside any host restriction.
The native Wayland desktop viewer publishes clipboard notices and permission
changes even while the picture is still. If several changes arrive together,
the title shows the latest state.
For example, `Clipboard text, from host` on Wayland means only text can be
received. Look for transfer progress and `3 files ready to paste` after
local clipboard ownership is confirmed. With `--grab-input`, it also shows whether
input is released or grabbed and how to release it.
An authenticated connection waiting on capture is not reported as a connected
desktop. View-only and host input denial remain view-only; there is no fallback
that enables input automatically.

### Listener and connection errors

- For a native Wayland desktop, run `jwm-remote doctor --viewer-backend wayland-desktop`
  in the intended session. Check the compositor version and the selected
  Wayland socket. An explicit X11 display selects the X11 viewer.
- An X11 host opens its X display before it listens and prints what it shares,
  for example `sharing the whole 5120x1440 root`. A display it cannot open
  fails there, as `cannot open X11 display ":1": ...`, instead of after the
  first viewer has authenticated. When that still happens mid-run, the viewer
  is told `host cannot capture its display` rather than seeing a hang-up.
- A stale-socket cleanup can delete `/tmp/.X11-unix/X1` while the X server
  keeps running on its Linux abstract socket. libxcb tools such as `xdpyinfo`
  carry on, but x11rb does not try the abstract socket, so every helper
  connection was refused. `jwm-remote` now falls back to the abstract socket
  with the same authorization, as JWM's bars already did.
- An invalid `--listen` value fails during argument parsing, with an example
  of a local IP/name and optional port. Empty hosts, broken IPv6 brackets,
  invalid ports, whitespace and control characters are rejected before startup.
- `AddrNotAvailable` means the requested listener address cannot be assigned
  here. Check the host machine's actual interface address; using the viewer's
  address on the host is a common cause. No automatic interface probe is made.
- `AddrInUse` means another listener already uses that address/port. Stop only
  the intended existing host, or choose another port and use it in `connect`.
- `PermissionDenied` at bind means the OS denied the operation. Check port
  privileges or local security policy; `--allow-lan` does not grant OS rights.
  Do not run the desktop helper as root to bypass the denial.
- Other bind failures retain the original OS error and are not automatically
  called firewall failures. A successful SSH connection tests the SSH port,
  not the remote-desktop listener or its TCP port.

Listener errors, client TCP-connect errors, authentication/negotiation errors
and negotiated input restrictions remain separate. A non-loopback permission
refusal still requires an explicit `--allow-lan`; input still needs the host's
`--allow-input`, and a keymap mismatch still disables the keyboard. No error
silently opens LAN access, enables control or retries with weaker permissions.

### Recover deliberately

Errors identify the stage (local setup, TCP connect, relay pairing, negotiation, first-frame
receive/decode, local clipboard setup, local display/draw, first-frame ACK, or active session) and give the corresponding next check. A refused negotiation
may mean a busy host, wrong key or incompatible helper; it is not blindly
reported as a firewall problem. Read the specific cause printed with the hint.

A host that hangs up says nothing, so the viewer explains a hang-up by where it
happened, instead of quoting Rust's `failed to fill whole buffer`:

| Viewer says | Meaning |
|---|---|
| `the relay connection closed before pairing with the desktop` | Check the relay service, address and relay key. Desktop authentication has yet to start. |
| `host closed the connection during authentication; the two key files most likely differ` | The host never proved it holds the same key. Compare `sha256sum` of the key on both machines. |
| `host accepted the key but closed before acknowledging the session` | The key is right; an older host, or a host-side error in its terminal. |
| `host cannot capture its display: ...` | Authenticated, but the host could not open its X display; the reason follows. |
| `another viewer is already connected to this host` | Close the other viewer first. |
| `host closed the session: the host stopped sharing its desktop` | The host was stopped (Ctrl+C or SIGTERM) and said goodbye. |
| `the connection closed without a goodbye from the host` | The host process was killed or the network dropped. |

Network-loss reconnect is off by default. After a disconnect, inspect both
terminals, verify the intended host/key and the selected monitor or region,
then rerun the same `connect` command from shell history. A new connection
authenticates and negotiates permissions again. Do not put key contents into a
shell command or a reconnect script.

Direct and relayed viewers can opt into a small retry budget with
`--reconnect-attempts`. For a relayed X11 share, keep the same relay options
and run the host without `--once` so it can register again. A Wayland desktop
host serves one session. Start a new share on the host before reconnecting.

```sh
jwm-remote connect HOST --view-only --reconnect-attempts 3
```

`--reconnect-attempts` accepts 0–5 additional sessions (default 0). It retries
only an unexpected EOF/reset/abort observed by the authenticated session's
network reader, after the old receiver, sender and clipboard workers have
successfully stopped. Each retry repeats normal key loading, authentication
and permission negotiation. Direct connections usually open a new window.
For a view-only X11 or Wayland desktop viewer with clipboard off, set
`JWM_REMOTE_KEEP_WINDOW=1` to keep the window and last picture through backoff.
An interactive Wayland desktop connection always opens a fresh window
on retry. With `--grab-input --seamless-input=click` the new picture
requires another click to control. A scoped Wayland lease cannot be
retried. The host must be available again when the
viewer retries. A one-shot Wayland desktop share requires new local approval. The original command's
permission flags remain unchanged. Delays are 1, 2, 4, 8 and 8 seconds; the
budget never resets during the command. The new session starts at the host's
default source. Ctrl+C stops the command, including while waiting between
attempts.

This network-loss retry budget excludes startup/connect failures,
authentication/protocol/decode failures observed by the viewer, frame-idle and
socket timeouts, explicit host Close/SessionClose, local display or clipboard errors,
and any incomplete local cleanup. Sender-side failures also stop conservatively,
even when the underlying cause might be network loss. Closing the viewer never
retries. Using Ctrl+Super+F12 (or the configured escape shortcut) still only
releases the grab; it also disables reconnect for that session so a later drop
cannot unexpectedly reopen a grabbed viewer. Narrowing the clipboard
also disables retry for that session, even while confirmation is pending.
Wayland desktop cleanup also blocks retry for a pending grab or held
remote key or button. Both desktop viewers release local keyboard
and pointer grabs before waiting for network/clipboard workers, and the ending
viewer cannot acquire input again. If a grab was still active when cleanup
began, automatic retry is also disabled: subsequent Escape input goes back to
local applications and can no longer be reliably observed by the viewer. This
applies to both ordinary click-to-grab and seamless input. Sessions without an
active grab retain the existing retry checks; any local release failure still
prevents retry and does not skip other worker cleanup. Native Wayland seamless handoff is also terminated before these worker waits.
Its destroy request uses a bounded 50 ms flush; failure shuts down only this
viewer's private Wayland connection and is still reported as a cleanup error.
The compositor, not the client, restores prior focus and quarantines physically
held keys until their real release. Sending the request is not an acknowledgement
that the compositor has already restored focus.
Explicitly reported layout/selection
rejections and identity/authentication failures do not silently retry or
downgrade. Every replacement connection repeats normal permission negotiation.
A bare EOF/reset is ambiguous: it can also result from a host failure whose
best-effort terminal record could not be delivered. Client cleanup certification
does not prove the host stopped only because of network loss. A fresh connection
reapplies an explicit `--window-size`, if supplied, but does not restore
observed window geometry or clipboard transfer progress. The network-loss retry
budget applies to the current `connect` command.

Offline tests cover classification, budgets, cleanup and a loopback EOF path.
With `connect --toggle`, pressing the same shortcut during backoff cancels
the pending attempt. An isolated X11 test exercised a live viewer through
transport loss, automatic reconnect, and cancellation during backoff.

### Short real-machine acceptance checklist (not run by offline tests)

1. On both X11 JWM machines, run `doctor` and confirm protocol versions match
   and key metadata is private. A missing
   key or a relative XDG_CONFIG_HOME should fail without creating any file.
2. Start a view-only LAN host and connect with the short hostname/IP command.
   Confirm the first desktop appears before the connected line, and input and
   clipboard remain disabled.
3. Restart the host with `--allow-input`; connect with `--grab-input`. Confirm
   click-to-control, the grabbed/released title changes, and Ctrl+Super+F12 releases
   all remotely held input. With differing XKB maps, verify pointer-only status.
   In both modes, hold F12 past the keyboard repeat delay and double-tap it:
   control must stay grabbed. Ctrl+Super+F12 must release it in either mode,
   including with Caps Lock/Num Lock on or a mouse button held. Pointer-only
   keys stay local.
4. Close the viewer normally, then reconnect deliberately. Interrupt the host
   or network and confirm a clear session-stage reason; no reconnect by default.
   Separately test an explicit direct retry budget: close/escape must suppress
   retries, a clean transport loss may retry, and failed cleanup must stop.
5. Select a monitor/region, change its position/size, and verify fail-closed
   disconnect. Recheck the area before rerunning the connection command.
6. Verify a wrong key, older peer and occupied host fail safely. Enable clipboard
   on one end only, then both ends using harmless text, a screenshot and a
   copied folder in the file manager, each way; confirm its title and actual
   behavior agree. Restore clipboard-off for normal use if not needed.

## Security boundary

The [phone browser](#phone-browser) uses TLS 1.3 to the desktop with a
single-use PIN or [remembered relay pairing](#pair-the-phone).
The following desktop protocol applies to connections between JWM peers.

Desktop sharing requires an explicit `jwm-remote host`. The host listens
only on `127.0.0.1` by default. A non-loopback desktop listener requires the explicit
`--allow-lan` flag. [Relay mode](#internet-relay) opens an outbound connection
instead. X11 input requires the separate `--allow-input` flag in either mode.

Every desktop peer session uses a 256-bit pre-shared key, a fresh ephemeral
`Noise_NNpsk2_25519_ChaChaPoly_SHA256` handshake, independent traffic keys,
strictly increasing record sequence numbers, and ChaCha20-Poly1305 on every
frame/input message. Shared key possession authenticates a peer, not a distinct
person or device identity.
The key is never sent over the network. Key files must be owned by the current
user, must not be symlinks, and must have no group/other permission bits.
Both peers enforce a total negotiation deadline, so slowly dripping handshake
or capability bytes cannot hold a connection open indefinitely. The host also
gives each complete authenticated video record, including its final flush, one
10-second write budget. Reading a few bytes at a time cannot restart that
budget; a partial or timed-out record closes the whole session so its wire
sequence can never be retried out of sync.

This checkout uses transport version 3 and application version 35. Match
both versions on the two endpoints. Negotiation rejects an incompatible
peer before screen or input data is exchanged. The application v29 and v30
checks are recorded in the [historical validation summary](remote-pointer-lossless-preparation.md#unified-control-plus-png-v30-candidate).
Version 7 introduced initial viewport and explicit stream selectors. Version 8
adds an independently negotiated cursor plane and a video geometry epoch;
it does not silently reinterpret v7 video or cursor selector semantics.

Historically, the v19 hello prefix is the existing 8-byte magic, big-endian `u16` version,
and capability flags. Both hellos append three one-byte selectors in order:
codec `1` (JPEG tiles), cursor `1` (composited) or `2` (independent), input `1`
(X11 keycodes). An X11 viewer checks local XRender ARGB32 support. A native
Wayland desktop viewer checks for ARGB8888 shared memory and xdg-shell v3.
Both accept composited fallback. An X11 host with XFixes and exactly one X
screen/root can select independent when requested. A JWM desktop host
can do the same with local desktop protocol v6 or later and a compositor
route that keeps the cursor separate from the output texture. Cursor display is
independent of input permission, so
view-only viewers also see host-local cursor movement.
Version 9 appends a big-endian `u64` aggregate clipboard file-byte limit after
the selectors in both hellos. The viewer offers its limit; the host acknowledges
the smaller of its own and the viewer's limits. Zero disables files. The host
acknowledges zero if file sharing is not enabled. Requested clipboard startup
failure instead ends the session and disables replacement admission until host
restart, because its cleanup cannot be confirmed. The viewer rejects an enlarged limit, a nonzero limit with files disabled,
or a zero limit with files enabled before starting clipboard workers. Both peers
apply the selected limit to outgoing manifests and incoming transfers. Text and
images retain their existing fixed bounds.

Version 10 then appends decoded-canvas limits: big-endian `u16` maximum width,
`u16` maximum height and `u64` maximum pixel count. All are nonzero and cannot
exceed 16,384 per dimension or 67,108,864 pixels. The host acknowledges the
componentwise minimum of both peers; the viewer rejects any enlarged limit.
Capture applies the selected bounds before the first frame and on subsequent
resizes, preserving aspect ratio. Decoder validates each canvas before allocation.
These limits do not change the shared source region or input authorization.

Version 12 appends two one-byte clipboard selectors after the canvas limits:
content `0` (off), `1` (text), `3` (text and images), or `7` (text, images and
files), followed by direction `0` (off), `1` (viewer to host), `2` (host to
viewer), or `3` (both). The host selects the intersection of the viewer's
request and host policy. Empty intersection disables clipboard entirely.
Flags, selectors and file limit must agree; unknown selectors and enlarged
acknowledgments fail before viewer clipboard startup. Transport crypto is unchanged.

Input selector `4` offers file dragging only with pointer and clipboard
file consent. The host may select ordinary input `1` instead. Selector `4`
adds a standalone input batch tag `5` carrying a one-use nonzero viewer
token (u32) for an outside primary release. Transfer operation `8` follows
a matching file Begin before any Data. Its u32 transfer ID precedes either
`1` plus nonnegative i16 host x/y and u64 geometry epoch, or `2` plus
the u32 viewer token. Local destination coordinates never come from the host.
Delivery requires successful staging and local clipboard ownership. A native
Wayland desktop viewer can send a host destination and, with version 3 or
later of the local JWM desktop protocol, issue an outside-release token.
The compositor pins the target under the local physical release. A stale,
unmatched or reused token cannot select a target.

`host`, `connect` and `ssh` accept `--frame-max-width`, `--frame-max-height` and
`--frame-max-pixels`; defaults retain the existing hard ceilings. SSH applies them
to both ends. Saved profiles preserve explicit limits; old profiles lacking the
fields use the existing hard ceilings. For example:

```sh
jwm-remote connect HOST --view-only --frame-max-width 1920 --frame-max-height 1080 --frame-max-pixels 2073600
```

This is a decoded-canvas budget, not a total-memory or source-readback budget.
JPEG atlases still include bounded tile/last-row padding and decoder scratch.
Atlas extent is checked against the canvas-derived dirty tile count and tile edge
before JPEG pixel allocation; the existing independent hard bounds still apply.
The host encodes atlases as baseline JPEG with full-resolution chroma (4:4:4).
The optional `remote-fast-jpeg` feature enables the experimental AVX2 encoder
and its portable implementation for comparisons.
This software is based in part on the work of the Independent JPEG Group.
[jpeg-encoder licenses](third-party/jpeg-encoder/)

Version 15 appends one boolean byte for explicit native window resize after
clipboard selectors. The host enables it only with `--window`, `--once` and
`--allow-window-resize`; it remains independent of input and clipboard.
Kind 23 is a 28-byte request: request ID, source epoch and geometry epoch
(big-endian u64), then target width/height (big-endian u16). Kind 24 is a
37-byte result: those three IDs, observed geometry epoch (u64), actual
width/height (u16), and status byte Applied=1, Unchanged=2, Denied=3,
Stale=4, Busy=5, Failed=6. All IDs/epochs are nonzero and dimensions bounded.
See [window viewing](remote-window-view.md) for lease and confirmation semantics.

Version 16 adds the independent Wayland keyboard lease selector and records
25–28. Version 17 appends another boolean selector for the independent
Wayland pointer lease. It is not the legacy pointer permission: it admits only
single-surface, fresh-frame-gated absolute motion and atomic left clicks.
Pointer request/status/action/revoke records (kinds 29–32) are respectively
24/33/45/8 bytes. Keyboard and pointer lease modes are mutually exclusive.
See [Wayland source safety](remote-wayland-source.md) for explicit opt-in,
recipient restrictions, frame lifetime and unsupported mapping arrangements.

Version 18 appends the independent Wayland scroll boolean. Version 19 appends
one `scroll_copy` boolean for video-only copy deltas, independent of every input
permission. The bounded stream capability block is now 30 bytes; the host may
enable copy deltas only when the viewer advertises support and the operator
explicitly passes `--scroll-copy`.

The client then appends big-endian `u16` viewport width and height, followed
by the existing bounded keymap table. `(0, 0)` means no initial size; exactly
one zero dimension is invalid. The v19 server hello is exactly 41 bytes. Unknown
selectors, trailing bytes and incomplete keymaps are rejected. Input and
clipboard permission flags remain independent of the stream profile.

Compatibility: v19 viewer/v19 host works; v6/v7/v8/v9/v10/v11/v12/v13/v14/v15/v16/v17/v18 with v19 in either direction is
rejected during negotiation. There is no automatic legacy-version fallback.
Keep both binaries on the same release; this change does not alter transport
crypto. Within v19, unsupported independent-cursor capability falls back to
composited video explicitly in HelloAck.

Version 14 adds viewer-to-host `ClipboardRestrict` (kind 21) and host-to-viewer
`ClipboardRestricted` (kind 22). Each payload is exactly 10 bytes: record
version `1`, a big-endian `u64` revision, and one content-mask byte. Masks are
`7` (all), `3` (text and images), `1` (text), or `0` (off). Revisions start at
one and increase exactly once per strict subset request. Initial directions
never change. Invalid, expanding, overlapping, duplicate or out-of-order
records fail closed. Only one restriction may await confirmation.

The host ACK follows its transfer worker, actual native-backend fence and
ordered clipboard stream. The viewer also waits for its own worker/backend
fence and actual outgoing request write. A native fence has a five-second
worker wait; the viewer's overall confirmation timeout is ten seconds. Missing
confirmation ends the session without restoring sharing. After any runtime
restriction, automatic reconnect is disabled, even after an otherwise clean
transport loss: a fresh explicit connect must renegotiate permission.

Clipboard transfer opcode `7` is `Skip`: `id` (big-endian `u32`) followed by a
big-endian `u64` omitted-byte count from 1 through 128 KiB. Final outbound
dispatch substitutes it for already-counted, now-forbidden Data. It carries no
clipboard content, consumes the same bounded in-flight credit and cumulative
ACK accounting, and never feeds a sink or completes an offer. It abandons a
matching incomplete offer. This prevents cancelled data from leaking or
silently corrupting credit for subsequent permitted transfers. All previously
transmitted bytes, exposed files, history and completed pastes remain outside
the restriction's revocation guarantee.

Version 13 adds authenticated host-to-viewer `SessionClose` records (kind 20),
without changing the hello layout or transport version. Their payload is a
one-byte record version (`1`), one-byte code, big-endian `u16` reason length,
and exactly that many UTF-8 bytes, capped at 240 bytes. Codes are `1` busy,
`2` admission disabled, `3` capture unavailable, `4` clipboard unavailable,
and `5` host stopping. Unknown versions/codes, invalid UTF-8, oversized,
truncated or trailing data fail closed.

A host may send this record after validating the current ClientHello, including
before HelloAck. Invalid or older hellos still receive legacy text Close so
version mismatch remains readable. Viewers handle both records during
negotiation, initial-frame wait and an established session. Legacy text never
acquires a code by matching words. A host rejects SessionClose in the reverse
direction. Every peer termination remains terminal: no code authorizes retry
or proves local cleanup succeeded. Human reasons are sanitized for display;
command diagnostics include only the fixed code, never the reason text.

A version-5 or later host tells an older viewer which version it speaks instead
of hanging up on it, and a version-5 or later viewer reports an older host's
hang-up as "accepted the key but closed before acknowledging". Version 6 adds
chunked clipboard image and file transfers and a separately negotiated
file-sharing capability (see [Clipboard sharing](#clipboard-sharing)); a
version-5 peer would end the session on the first such record. Version 5
replaced the single whole-keymap digest in the viewer's hello with a
per-keycode table (see [Keyboard layouts](#keyboard-layouts)). Version 4 replaced whole-frame JPEG video with dirty-tile delta coding on the
same frame message; a version-3 peer would misread the first frame body, so the
handshake fails closed instead. Version 4
retains acknowledgements only for frames successfully drawn by the viewer,
which bounds host work and end-to-end video backlog. It carries input in
authenticated batches of 1–128 operations with a separate 641-byte payload
limit. The client coalesces only adjacent pointer positions (latest wins); a
key, button or release-all edge always ends that pointer run. Before causing
any input side effect, the host decodes and validates the complete batch,
preflights negotiated capabilities, the keyboard mapping and every XTEST
operation, then queues the batch in order and flushes XTEST once.
Authenticated record storage is reused only inside its owning network thread.
The receiver validates the declared length limit before growing that storage
and clears it on every truncated, malformed, or unauthenticated record; message
contents and kinds reach callers only after the tag verifies. The host declares
a 1 KiB inbound ceiling rather than the global 32 MiB frame limit, because it
only ever receives a hello, empty heartbeats, eight-byte acknowledgements and
input batches — an unauthenticated length field cannot make it reserve
megabytes.

### Transport encryption

Screen images and input are encrypted, not merely authenticated. This matters
most for input: a key press is a three-byte record, so a passive listener could
otherwise reconstruct a typed password, SSH passphrase or 2FA code byte for
byte with no image analysis at all.

Transport version **3** uses Snow's standard
`Noise_NNpsk2_25519_ChaChaPoly_SHA256` handshake. Both public magic/version/nonce
prefixes, in fixed server/client order, are bound into its prologue. Nonces are
public context, not ephemeral private-key seeds. The library generates fresh
ephemeral keys; handshake payloads are empty and there is no early application
data.

After Noise completes, its standard encrypted transport carries a fixed,
role-separated key envelope containing independently random C2S/S2C record
keys and the handshake hash. Encrypted client and server Finished messages
bind that exact envelope and handshake before either handshake function
succeeds. The existing application record layer then uses those independent
keys, never Noise's internal keys or nonce space. This is **Noise-protected
application key delivery**, not a claim that the subsequent record format is
standard Noise transport.

All handshake flights have fixed small bounds and share the existing absolute
negotiation deadline. Wrong keys, versions, malformed flights or missing
confirmation close the connection. There is no downgrade or v2 fallback.
Upgrade both endpoints together. This transport update originally accompanied
application v23. Transport, application and native Wayland extension
versions are separate version domains.

Each record is `kind || sequence || ciphertext_len || ciphertext || tag(16)`.
The plaintext is sealed with ChaCha20-Poly1305 under a nonce of four zero bytes
followed by the record's big-endian sequence, with the 13-byte header
authenticated as associated data. Sequence numbers start at zero, advance by
exactly one, and exhausting the range is a hard error on both the read and the
write path, so a key/nonce pair is never reused. The 16-byte tag is *smaller*
than the 32-byte HMAC it replaces, and the whole record is assembled in one
reusable buffer and written with a single `write_all` — both peers set
`TCP_NODELAY` and neither wraps a buffered writer, so this replaced three
unbuffered socket writes per record with one.

Small records are padded to 64, 256 or 704 bytes before sealing, because length
alone otherwise distinguishes a keystroke batch from a pointer run from a
release-all. Larger records are not padded: a screen frame's size is dominated
by its content and no bucket could hide that. **Inter-keystroke timing remains
a side channel** — padding does not hide when you type, only what you type.

Historical record-layer measurement, not a v3 handshake benchmark: on a
3440x1440 native-resolution session, the largest payloads this carries, the telemetry `write` stage stayed at 0.0-0.1 ms, unchanged from
the unencrypted transport. ChaCha20-Poly1305 is pure Rust here and adds no C
toolchain or system dependency to the helper.

After ephemeral secrets and session keys have been destroyed, later disclosure
of only the long-term PSK should not decrypt previously recorded v3 sessions.
This does not protect sessions whose live endpoints or random source are
compromised, prevent an attacker already holding the PSK from impersonating a
peer, or retroactively protect recorded v2 sessions. Explicit zeroization
reduces retained key material; Rust/runtime copies are not a guarantee of
complete process-memory erasure. In particular, the selected Snow version does
not explicitly zeroize every internal DH/PSK/cipher-state allocation; dropping
its state must not be advertised as protection against later process-memory
inspection. Rotate a compromised PSK and keep using SSH
when you want an independently authenticated channel:

```bash
# Host
jwm-remote host --key-file ~/.config/jwm/remote.key --allow-input

# Client (keep this running), then connect to 127.0.0.1 below
ssh -N -L 48221:127.0.0.1:48221 user@192.168.1.50

# Client (in a second shell)
jwm-remote connect 127.0.0.1:48221 \
  --key-file ~/.config/jwm/remote.key --grab-input
```

## Build

The default build includes `jwm-remote`:

```bash
cargo build --locked --release --bin jwm-remote
```

Both the source installer and managed release bundles expose
`/usr/local/bin/jwm-remote`. The managed path is a relative symlink to
`/usr/local/lib/jwm/current/bin/jwm-remote`; upgrades from older manifests can
add this stable path. An existing source-installed helper is replaced only
with explicit `--replace`, backed up, and restored by final uninstall.
Rolling back to a release without the helper leaves the managed symlink
inactive until a release containing it becomes current again.

The default build includes `remote-wayland`, `remote-x11` and
`remote-direct`, which enables the optional phone WebRTC path. Browser video uses bundled
OpenH264, independent of the desktop hardware video feature. Install
NASM before building on x86 for the optimized codec.

Slim X11 builds must keep the `remote-x11` feature. The helper still works
with either selected JWM backend because it opens its own X11 connection:

```bash
cargo build --locked --release --no-default-features \
  --features backend-x11rb,remote-x11 --bin jwm --bin jwm-remote

cargo build --locked --release --no-default-features \
  --features backend-xcb,remote-x11 --bin jwm --bin jwm-remote
```

An X11 host needs Composite and interactive control additionally needs
XTEST. To include native desktop sharing in a slim JWM Wayland build,
build the compositor and the helper together, then start a new JWM session.

```bash
cargo build --locked --release --no-default-features \
  --features backend-wayland-udev,remote-wayland --bin jwm --bin jwm-remote
```

The host and viewer can use different desktop backends. Use compatible
XKB layouts for physical key forwarding. A keyboard mismatch disables
keyboard control. Pointer control remains available with click-to-control.
Hover mode needs both permissions.

### Keyboard layouts

The viewer sends a 3-byte digest of every keycode's base symbols — the first
two levels of the first two groups — and the host compares it key by key with
its own map. A keycode bound on both machines must produce the same symbols.
The host records the keycodes bound on both machines when the session
starts. It accepts input only for those keys. At least 32 shared keys
must remain after excluding synthetic PC modifiers.

Physical modifier assignments must match exactly. Stock PC maps in
xkeyboard-config 2.35 and 2.41 differ at virtual keycodes 203 and 204.
Version 2.46 also separates the synthetic Hyper key at 207 from Mod4.
JWM checks the complete modifier map and the symbols in the virtual slots
before excluding these keys from forwarding. Different real key bindings,
including a change to a shifted Alt symbol, still disable the keyboard.

An older host checks the original modifier map byte for byte. If the first
connection is pointer-only, close the viewer and connect again. For a known
PC map from the original pair the viewer tries the other convention on
that next connection, with synthetic keys omitted. It remembers the choice per destination in
`$XDG_STATE_HOME/jwm/remote-peers/x11-pc-compat.json` and clears it if that
check also fails. The viewer updates this preference only after displaying
the first frame. An eligible transport retry keeps the original choice
and checks the current keymaps again. An upgraded host accepts a saved
alternate offer even if both machines now use the same stock PC map.
The desktop layout and saved profile stay unchanged.

Text entry tools can leave different characters on the same spare keycode
on both desktops. JWM treats a non-modifier row marked with a Unicode
keysym followed by `F35 UEEEE F35` as unbound. That slot is excluded from
negotiation and input forwarding. Ordinary Unicode bindings still have to
match. This works with older hosts because the viewer omits the temporary
bindings from its offer.

The core table can also widen after a spare key is bound. Columns past the
first four are skipped because their meaning depends on the table width.
A layout difference confined to AltGr (third-level) symbols can go undetected.

When keys do differ, the host terminal names them:

```text
jwm-remote: peer desktop keymap differs (2 keys differ (keycodes 29, 52)); keyboard disabled, pointer remains enabled
```

Binding a spare keycode during a session keeps the connection open. The
new binding cannot be used remotely until the next handshake. Removing or
remapping a shared key, or changing modifier assignments, ends the session.

## First LAN connection

Direct TCP needs the viewer to reach the host's private address. Sharing a
company network does not guarantee reachability between devices or VLANs.
If the desktops cannot connect directly, use the [Internet relay](#internet-relay)
or [SSH mode](#quickest-over-ssh) where authorized.

Start in view-only mode. Create the key once on either machine. The command
refuses to overwrite an existing path:

```bash
install -d -m 700 ~/.config/jwm
jwm-remote keygen --output ~/.config/jwm/remote.key
```

Copy that file to the other machine through a secure channel, then restore its
private mode:

```bash
ssh user@192.168.1.60 'install -d -m 700 ~/.config/jwm'
scp ~/.config/jwm/remote.key user@192.168.1.60:~/.config/jwm/remote.key
ssh user@192.168.1.60 'chmod 600 ~/.config/jwm/remote.key'
```

On the machine being controlled:

```bash
jwm-remote host \
  --listen 192.168.1.50:48221 \
  --allow-lan \
  --key-file ~/.config/jwm/remote.key
```

Replace the example with the host's own LAN address, rather than binding all
interfaces. Restrict TCP port `48221` to the intended viewer or trusted subnet
as permitted by your network administrator. Connect to the same address from
the viewer:

```bash
jwm-remote connect 192.168.1.50:48221 \
  --key-file ~/.config/jwm/remote.key \
  --view-only
```

Use brackets for an IPv6 address with an explicit port, for example
`'[fd00::50]:48221'` in both commands.

With a hardware-enabled build on both machines, this connection can select
HEVC 4:4:4 or H.264 automatically. [Automatic hardware video](#automatic-hardware-video)

Once you verify the expected desktop, restart the host with `--allow-input`
and reconnect with `--grab-input` instead of `--view-only` if you need
keyboard and pointer control. Click inside the viewer before using JWM
shortcuts. Press
**Ctrl+Super+F12** (Super is the Win key) to release the local keyboard/pointer
grab and every remotely held key/button. This matches JWM's default shortcut
for third-party remote desktop passthrough. Caps Lock, Num Lock and held mouse
buttons do not prevent release. The client refuses `--grab-input` if its base
keymap has no plain F12 key; `--escape-key` changes the shortcut's base X keysym.
For example, `--escape-key Pause` uses Ctrl+Super+Pause.

Without Ctrl+Super, F12 is forwarded to the remote machine like any other key,
including repeated presses and double taps. The release shortcut itself is
handled locally. Closing the viewer also releases input. If the host allows control and the viewer is not view-only, ordinary pointer
and key events can still be forwarded without `--grab-input` while the viewer
has focus. Local JWM shortcuts may intercept some keys.

### Super+R for bidirectional LAN control

Run a `jwm-remote host` and configure a viewer shortcut on each X11 machine.
The example pairs `alice@192.0.2.10` with `bob@192.0.2.20`. Use your own LAN
addresses, login names, home directories, and monitor names.

For several targets or a peer whose address changes, use the
[Remote Control Hub](#remote-control-hub) for `Super+R`.

On each machine, generate its own inbound key once.

```bash
install -d -m 700 "$HOME/.config/jwm/lan-peers"
jwm-remote keygen --output "$HOME/.config/jwm/lan-peers/listen.key"
```

Copy each machine's `listen.key` to the other machine as `peer.key`. For the
first setup, run the corresponding pair of commands on each machine.

```bash
# On Alice's machine
scp -p bob@192.0.2.20:.config/jwm/lan-peers/listen.key "$HOME/.config/jwm/lan-peers/peer.key"
chmod 600 "$HOME/.config/jwm/lan-peers/peer.key"

# On Bob's machine
scp -p alice@192.0.2.10:.config/jwm/lan-peers/listen.key "$HOME/.config/jwm/lan-peers/peer.key"
chmod 600 "$HOME/.config/jwm/lan-peers/peer.key"
```

Save this example as `~/.config/systemd/user/jwm-remote-lan.service` on each
machine. Bind to that machine's own LAN address and scope the firewall rule
for TCP port `48221` to the peer. Use the installed absolute path to
`jwm-remote` and a local monitor name from `xrandr --listmonitors`. Omit
`--monitor DP-0` to share the entire X11 desktop.

```ini
[Unit]
Description=JWM Remote LAN host
StartLimitIntervalSec=0

[Service]
ExecStart=/usr/local/bin/jwm-remote host --display auto --listen 192.0.2.10:48221 --key-file %h/.config/jwm/lan-peers/listen.key --allow-lan --allow-input --allow-clipboard --monitor DP-0
Restart=on-failure
RestartSec=3s

[Install]
WantedBy=default.target
```

Enable the service on both machines. The host discovers the running JWM X11
session and retries startup if the display or LAN address is unavailable.

```bash
systemctl --user daemon-reload
systemctl --user enable --now jwm-remote-lan.service
```

In each `config_x11.toml`, add or replace the `Super+R` binding. On Alice's
machine it points at Bob's address and uses Alice's absolute path to the
copied `peer.key`. Reverse the addresses and use Bob's key path for his binding.

```toml
[[keybindings.keys]]
modifier = ["Mod4"]
key = "r"
function = "spawn"
argument = ["/usr/local/bin/jwm-remote", "connect", "192.0.2.20:48221", "--toggle", "--key-file", "/home/alice/.config/jwm/lan-peers/peer.key", "--grab-input", "--seamless-input=click", "--clipboard", "--reconnect-attempts", "2", "--notify"]

[[keybindings.keys]]
modifier = ["Mod4", "Shift"]
key = "r"
function = "spawn"
argument = ["/usr/local/bin/jwm-remote", "connect", "192.0.2.20:48221", "--toggle", "--next-source", "--key-file", "/home/alice/.config/jwm/lan-peers/peer.key", "--grab-input", "--seamless-input=click", "--clipboard", "--reconnect-attempts", "2", "--notify"]
```

With `--toggle`, the first press starts the direct viewer. Press `Super+R`
again to cancel startup or close the viewer and release remote input. The
viewer handles the shortcut locally while it holds the keyboard. The slot
belongs to this endpoint on the local X11 screen.

Add `--share-monitor DP-2` to the host service's `ExecStart` to make another
display available. Run `systemctl --user daemon-reload` and restart that host
service after editing it. `Super+Shift+R` brings the direct viewer forward
and cycles through the shared displays in the same window and connection.
From a closed viewer it opens the next display after the default. With one
shared display it opens or focuses that display. During a switch, the viewer
releases held remote keys and buttons, shows the destination in its title,
and waits for the new image before accepting input again.
With hardware video, a switch between matching coded dimensions reuses the
encoder and decoder. A fresh IDR picture starts the new source and the viewer
discards the old decoder's reference pictures before drawing it.

Click the remote image to take control. Move out of the image or press
**Ctrl+Super+F12** to release it. Both sides opt in to clipboard sharing via
`--allow-clipboard` on the host and `--receive-clipboard` or `--clipboard`
on the viewer. See [Clipboard sharing](#clipboard-sharing).

## Tuning and troubleshooting

Interactive sessions default to a 30 FPS upper limit and `--max-width 0`,
which fits the viewer window up to the source's native dimensions. JPEG uses
an adaptive quality of 40–85. A 2560-pixel desktop
previously became 1280 pixels even when the viewer could show more; enlarging
that viewer only magnified the lost detail. Explicit width limits still win,
source dimensions are never upscaled for encoding, and all existing dimension,
pixel-count and payload safety limits remain. With automatic quality and window
size, the X11 viewer negotiates a box covering 90% of each axis of the local
monitor before the first frame. The default monitor is the one under the
pointer. A 5120x1440 desktop viewed from a 2560x1600 laptop opens centred at
2304x648, keeping the aspect ratio. When that first frame already fits the
window, an interactive session can keep the first click and any held keys
without another size negotiation. A tiling window manager can still override
the requested dimensions, and actual frame geometry changes release input.

The quality floor stays 40 so congested sessions can still shed detail. A
higher frame/quality ceiling is not a promise to sustain that rate: two-frame
ACK credit, latest-frame replacement and dirty-tile suppression still bound
work and backlog. For a constrained link or host, opt back into the previous
lower-cost settings:

```bash
jwm-remote host ... --fps 12 --jpeg-quality 70 --max-width 1280
```

Other explicit ceilings remain available:

```bash
jwm-remote host ... --fps 24 --jpeg-quality 80 --max-width 1920
```

`--jpeg-quality` is the adaptive upper bound. Repeated same-setting pressure
from display-ACK latency, viewer superseding or exhausted two-frame credit
causes a multiplicative decrease. A hysteresis score absorbs isolated slow
ACKs. Once that score reaches the threshold, the controller can take two
steps at once if two successive video frames at the same quality, source and
geometry were each at least 4 KiB, held both credits and took at least
350 ms to acknowledge.
It can take three steps if both took at least 750 ms. This acceleration
requires separate ACKs spaced at least 200 ms and at most three quarters
of the shorter send-to-ACK time apart. This avoids treating tightly grouped
ACKs or a long propagation gap between pairs as sustained congestion.
Recovery is additive (`+1`) only after at least three seconds
and an FPS-scaled run of healthy ACKs. `--jpeg-quality-floor` changes the
default floor of 40; when the upper bound is below 40, the implicit floor
follows that upper bound for backwards compatibility. Use
`--fixed-jpeg-quality` to disable adaptation and always use the requested
quality (it conflicts with an explicit floor). Encoder quality changes do not
change the remote wire protocol.

`--max-width 0` permits native width but still fits the negotiated viewer width
and height; it does not force a native-size stream into a smaller window.
Higher resolution, quality, and frame rate increase CPU and bandwidth together. With XRender 0.10+,
`--max-width` also limits the X11 readback size for both overlay and root
capture. Root mode uses an `IncludeInferiors` graphics context to copy the root
and its same-depth children into a full-size staging pixmap, and creates a
Picture only for that pixmap, never for the root Window. It then scales into the
small target used by MIT-SHM or core readback. Core X11 does not guarantee the
result for inferiors at a different depth; a rejected request uses the CPU
path. The staging pixmap is limited to 64 MiB,
including the peak during geometry replacement; an oversized root uses the
existing full-size readback plus CPU resize. The accelerated path prints its
active source/output dimensions. MIT-SHM 1.2 file-descriptor
segments avoid copying image payloads through the X11 socket when the local X
server and transport support them; setup or runtime failure falls back to core
`GetImage` on the same frame and drawable. Standard depth-24, 32-bpp
little-endian TrueColor images are converted directly from native BGRX rows to
owned RGB storage; the host validates the current visual masks, byte order and
row layout before using that path, while all other formats keep the generic
pixel decoder. Capture and JPEG/network sending run as a two-stage pipeline
with one queued latest frame. The host permits at most two frames beyond the
latest one actually drawn by the viewer. While waiting for credit the host
can refresh the queued frame after one capture period, then after two more.
Expensive readbacks lengthen these waits. After two replacements the host
waits three capture periods (capped at one second) from publication between
refreshes, checked on capture ticks. An empty queue resumes the requested
rate on its next tick. Damage tracking can still skip unchanged frames.

On JWM Wayland, desktop protocol v7 adds optional output change notifications.
The compositor arms a notification after delivering an approved image. A
change to the rendered scene wakes the helper once per output until the next
successful capture. Moving an independent cursor leaves the video clean.
Moving a cursor baked into the image still invalidates the video. A first
frame, source switch, resize or changed encoding bounds require a new
readback. The helper also refreshes after two seconds, as on X11. It keeps
processing input, clipboard, revocation and output changes while idle.
Older compositors continue to capture at the negotiated rate. The capture
mode in host statistics indicates whether damage notifications and separate
cursor events are active.

The X11 host caches the root geometry, compositor owner and XFixes cursor shape.
Checked core/RandR and XFixes notifications invalidate those caches, after
which the host performs one authoritative `GetGeometry`, `GetSelectionOwner` or
`GetCursorImage` query. A stable frame therefore fetches only the lightweight
pointer position and reuses the premultiplied cursor pixels, including their
scaled form. A cursor serial change during readback suppresses the stale cursor
for that frame and refreshes it on the next frame. Every source mode tracks
compositor-manager owner changes so a newly started compositor receives a fresh
capture-inhibitor property notification; event-driven stable frames do not poll
that selection, and Root mode never acquires the overlay. If an individual
notification facility is unavailable, only that cache returns to its reliable
polling path. RandR resize or compositor-owner races are reconciled and retried
once before XRender is disabled or Auto capture falls back to root; a transient
overlay-acquire failure is retried with a bounded delay. A staged root capture
also records the geometry epoch before `CopyArea` and validates it after the
small readback drains notifications. One changed epoch retries from an
authoritative geometry; repeated churn uses CPU for that frame. Polling mode
performs the same post-readback check with `GetGeometry`.

When the Composite overlay and XDamage are available, the host also avoids a
full drawable readback on a completely unchanged tick. It captures the first
frame and then whenever the active overlay reports Damage, the compositor owner
or root geometry changes, the composited cursor shape or pointer position changes, or a
two-second forced-refresh deadline expires. A Damage subtract request is queued
only after a tick commits to capture and before the synchronous drawable
readback on the same connection. That reply is the ordering barrier; an
asynchronous Damage rejection is drained before publication and permanently
disables Damage gating. A notification arriving during readback remains dirty
for the next tick, and failed readback never advances the deadline. The cursor
baseline records the position actually composited into the successful frame,
not an earlier gate probe. Root capture never negotiates XDamage. If the
extension is absent or a Damage request is rejected, overlay capture
permanently returns to the existing per-tick path for that session; X11
transport failures still end the broken session instead of pretending to fall
back.

The host emits rolling pipeline telemetry every five seconds, including an
explicit zero-send window while the sender is blocked on display credit or a
socket write. The viewer emits each non-empty five-second activity window. Both
peers emit one final non-empty partial snapshot during cleanup. Host counters
cover scheduled, captured, skipped, `damage-skipped`, published, dequeued,
encoded and sent work,
payload bytes, current/maximum outstanding credit and maximum queue age; its
stage averages cover capture, queue, credit wait, encode and write time.
`skipped` measures capture-mailbox backpressure. `damage-skipped` counts
readbacks avoided using XDamage or native Wayland change notifications,
geometry and cursor state. Those ticks skip unchanged-frame comparison. Host
`replaced` means that a newer captured frame overwrote the one-slot
capture-to-sender mailbox before encoding. Viewer `replaced` instead means that
a newer decoded frame overwrote the viewer's one-slot latest-frame queue before
drawing; the viewer also reports received, decoded, drawn and ACKed counts plus
separate decode, queue and draw time.

A cumulative ACK for sequence B proves only that B was drawn. The host therefore
reports one `drawn-acks` target, all credits through B as `retired`, and the
earlier retired targets without an individual ACK as `viewer-superseded`.
`capture-to-ACK` and `send-to-ACK` end when the host receives that ACK, so they
include viewer queue/draw work, ACK creation and flush, and return-network delay;
they are not the viewer's draw-call duration. `drawn-bytes` counts only the JPEG
payloads of those proven ACK targets. `credit-wait` separately measures how long
the sender waited for an available display credit.

Adaptive quality attaches the exact encoder quality and a local setting epoch
to each in-flight credit. Only ACKs for the current epoch affect its pressure
score, and cumulative superseding counts only earlier frames from that same
epoch; late ACKs from the previous quality therefore cannot cause a second
decrease. Payload size by itself never adds pressure. Frames below
4 KiB are ineligible for the extra reduction steps because smaller updates
offer little bandwidth to recover. The ACK thread queues bounded scalar feedback.
The video sender alone updates and reads quality immediately before encoding,
with encoding, logging and frame destruction outside the controller lock.

### Dirty-tile delta coding

Video is coded as 16-pixel tiles rather than whole frames. Before requesting a
quality setting or encoding, the sender compares the dequeued capture against
the pixels the viewer was last *sent* and collects the tiles that differ by
more than a small per-channel tolerance. Only those tiles are copied into one
packed atlas image, and that single atlas is JPEG-encoded.

The reference is deliberately the last transmitted content rather than the
previous capture. A region drifting slowly therefore still crosses the
tolerance against its own stale copy and is retransmitted, so the tolerance
bounds the error instead of letting it accumulate. It also makes committing a
frame proportional to the dirty area rather than the whole image.

One atlas beats one JPEG per dirty rectangle by roughly 3x on real desktops,
because a few hundred small rectangles otherwise pay a few hundred JPEG headers
and lose all shared Huffman statistics. Sixteen-pixel tiles keep every tile
aligned to a 4:2:0 minimum coded unit, so atlas neighbours cannot bleed chroma
into each other.

A frame with no dirty tiles is not sent at all, which subsumes the previous
exact-duplicate suppressor. At the four-second keepalive boundary an empty tile
frame — a header and a bitmap, no atlas — is sent instead, keeping static
sessions inside the viewer's shared eight-second video idle timeout. The
conservative timing budget is four seconds of keepalive plus the two-second
forced XDamage refresh and one second of scheduling margin, still strictly
below that eight-second timeout.

The first frame of a session, a root geometry change and an encoded-size change
each force a keyframe carrying every tile. A failed write or flush never
advances the reference, so the host's model of the viewer's canvas cannot run
ahead of what the viewer actually received.

Measured on a 3440x1440 JWM session sharing a lightly-active desktop over
loopback, against the previous whole-frame encoder:

| | whole-frame | dirty-tile | |
|---|---|---|---|
| wire, `--max-width 1280` | 10.1 Mbit/s | 0.5-0.9 Mbit/s | ~15x |
| wire, `--max-width 0` | 53.3 Mbit/s | 1.8-2.6 Mbit/s | ~25x |
| encode, 1280 wide | 9-17 ms | 0.4-1.2 ms | ~20x |
| encode, native | 60 ms | 1.5-2.7 ms | ~30x |
| capture-to-ACK, native | 80-89 ms | 12-14 ms | ~6x |

The 60 ms native encode had capped the achievable rate near 16 fps regardless
of link speed; that ceiling is gone.

Host telemetry reports suppressed frames as `unchanged-suppressed` and periodic
empty frames as `unchanged-keepalive`; both are subsets of `dequeued`, while
only the latter is also `encoded` and `sent`. `keyframes` counts frames
carrying every tile, and `tiles A/B (P% dirty)` reports transmitted versus
total tiles for the window — the single best indicator of how much the codec is
actually saving on the content being shared.

The sender writes each JPEG directly behind its frame header in one reusable
allocation while hard-bounding the total payload length, and the viewer's
receiver likewise reuses one authenticated record allocation. After 32
substantially smaller payloads, an allocation retained by an exceptional frame
shrinks toward an 8 MiB ceiling; normal steady frame sizes do not churn
allocations.
After authentication and header validation, an ordinary RGB JPEG is decoded
directly into a reusable RGB allocation. The allocation stays leased while the
frame is queued or retained by the X11 viewer for Expose and resize, then
returns only after replacement, draw failure, or window close; two concurrently
live frames therefore never alias. The best-fit free list keeps at most two
buffers, rejects any slot above 32 MiB, and retains at most 64 MiB total.
Uncommon grayscale JPEGs retain the compatible bounded conversion path.
The X11 viewer reuses its native upload allocation for unchanged display
geometry. On the usual depth-24, 32-bits-per-pixel little-endian TrueColor
visual it writes decoded RGB directly into the verified native layout and uses
an MIT-SHM 1.2 file-descriptor segment to avoid sending that image through the
X11 socket. The segment is reused only after the matching server completion
event; setup or rejected-upload failures retry the same frame with core
`PutImage`. Nonstandard visuals use the general mask-based conversion and core
upload. Expose events copy the last completely uploaded backing image, and
resize event bursts redraw only their final size.
When a large viewer window displays the encoded image at more than its native
width and height, XRender 0.10+ keeps the uploaded image in a source-sized
server pixmap and scales it into the letterboxed backing pixmap. The client no
longer constructs or uploads a window-sized image on every new frame, so a
bandwidth-friendly host `--max-width` can still be viewed fullscreen without
moving the corresponding upscale work through CPU memory. This changes only
local presentation: it does not increase the encoded resolution or network
traffic. One-to-one presentation and downscaling keep the existing CPU path;
an unavailable or unusable XRender path falls back there as well. On NVIDIA's
proprietary driver, XRender composite into backing pixmaps similarly suffers
from asynchronous pipeline races with core CopyArea; under `--scaling auto`
(the default), the viewer automatically upscales on the CPU to prevent blocky
black-and-white noise jitter. `--scaling gpu` overrides this.
When idle, the viewer blocks on its X11 connection, the video receiver's wake
descriptor, and the nearest heartbeat, telemetry or deferred-key deadline; it
also checks x11rb's internal and MIT-SHM-deferred event queues before sleeping.
With input negotiated, closing the viewer flushes the close-time `ReleaseAll`
batch before sending one authenticated `Close`; view-only close sends only the
`Close`. If X11 drawing or network I/O has already failed, the client instead
shuts the session transport down immediately and lets the host's disconnect
cleanup release injected input. Cancellation and shutdown are idempotent, and
the blocking receiver thread gets a bounded join window.
Root capture queues its `IncludeInferiors` `CopyArea` and XRender Composite
before the synchronous small-target readback, then checks both requests against
that ordering barrier. A rejected request cannot publish an older target image.
Older or unusable XRender servers, staging roots above 64 MiB, and per-frame
staging failures retain the full-resolution readback plus CPU-resize fallback;
for those paths, lower `--fps` as well as `--max-width` on very large combined
multi-monitor roots.
Every frame write has a 10-second absolute deadline across its header, JPEG,
authenticator, and flush. If it expires, the host tears down that session and
the normal cleanup path releases any keys or buttons held by its controller.

### A second viewer

Only one controller at a time. A second viewer used to complete its TCP
connect into the listen backlog and then hear nothing until its handshake
timeout expired, reporting a bare end-of-file — indistinguishable from a wrong
address, a firewall, or a host that had died. It is now authenticated, told
`another viewer is already connected to this host`, and disconnected in
milliseconds.

Authentication comes first deliberately: only a peer holding the key learns
that a session is in progress. Each direct connection is authenticated on its own
thread under the five-second handshake deadline, and the single viewer slot is
claimed only after a peer has completed the handshake and sent its `Hello`.
A connection that says nothing therefore cannot make the host look busy to the
real viewer, cannot stall the connections behind it, and cannot learn from
the timing of its greeting whether a session is running. At most eight
unauthenticated handshakes run at once; further connections are closed
immediately. The active session runs on its own thread, so refusing a second
peer never interrupts the first.

### Session resilience

The listener survives everything that concerns a single connection. An
unauthenticated peer that connects and immediately resets, an aborted
connection, an interrupted syscall, or descriptor exhaustion are all logged and
retried rather than ending the host; only a genuinely broken listener stops it.
The peer address comes from `accept` itself, because asking the accepted socket
for it is a liveness question that a reset peer answers with an error.

`--once` returns the first authenticated session's own result, so a scripted
run that failed is distinguishable from a clean one by exit code. Port scans
and peers without the key do not count as that session.

While the controller holds any key or button, the host requires it to stay
audible: 600 ms of silence releases everything held, without ending the
session. The host X server generates autorepeat, so without this a network
partition with a key down kept typing into whatever had focus for the full
eight-second idle timeout. The host waits for the socket to become readable
rather than shortening its read timeout, so a record is never interrupted
part-way through.

A button the peer sends that this host's pointer map does not define — a
12-button mouse, or horizontal-scroll buttons 6 and 7 — is dropped rather than
failing the batch. Because a batch is validated before anything is queued,
failing it also discarded every pointer motion and any release-all travelling
alongside. The physical button is pinned when a press is queued, so a pointer
remap arriving mid-press cannot release a different button and leave the real
one stuck down.

The client bounds its TCP connect. Every later phase already had an absolute
deadline, but a black-holed address otherwise burned the kernel's full SYN
retry budget before negotiation could begin.

An overlay readback failure now arms the same bounded retry as an overlay
acquire failure. Without it, re-acquisition waited for a compositor-owner
transition that never arrives while the same compositor keeps running, so one
transient error downgraded the session to ungated root capture — and with it
the XDamage gate — for the rest of the session.

A failure inside a scaled capture is attributed to the stage that actually
failed. The accelerated path issues `CopyArea` and `Composite` and then reads
the small target back, and a failure of that readback used to be reported as an
XRender fault. Since losing XRender means every later frame reads back the
full-resolution drawable and resizes it on the CPU, one transient readback
error bought roughly a hundredfold host-CPU increase for the rest of the
session. Readback failures now take the ordinary readback path, and a genuine
XRender rejection suspends scaling with a 1 s / 5 s / 30 s backoff, retiring it
only after four consecutive failures.

An unparsed X11 event is attributed to the extension that owns its event code
and demotes only that facility: XDamage for the damage gate, XFixes for the
cursor and compositor-owner caches, RandR for the root geometry. Previously any
single unrecognized event retired all four at once with no path back, taking
steady state from one blocking round trip per frame to about five. An event
belonging to no extension this connection selected cannot have cost a
notification it depends on, so those are tolerated in a run of eight before the
session distrusts its caches wholesale.

### Multiple displays over a relay

On the computer being shared, open **Remote Control → Shared displays**.
This entry is available for the relay service created by `jwm-remote autostart
install`. Choose **Only** for a single monitor, **Whole desktop** for one
combined view, or **All displays** to switch between monitors and the combined
view. Review the scope and the helper path, then choose **Apply**. This
restarts a running host and disconnects its viewer. A stopped service stays
stopped. The picker preserves relay, key, input and clipboard settings. It
declines custom units, pinned X displays, regions and application grants.

For a new enrolled X11 host, enable individual and combined views with

```sh
jwm-remote autostart install --allow-input --share-all-monitors
```

For a manually managed X11 host, add `--share-all-monitors` to the existing
`jwm-remote host` command and restart the host. This explicitly shares **all**
active RandR monitors, up to 31, plus the entire root when multiple monitors
are present. The host starts with the primary or first monitor. An optional
`--monitor NAME` chooses a different initial display and must be available.
Do not combine automatic discovery with manual extra grants. The catalog is
fixed at host startup. Restart the host after attaching or removing displays.
Whole desktop includes every screen in the root. Use a single named grant
to restrict access. No change to a relay server is needed.

In the standalone X11 or native Wayland desktop viewer, move to the **top
center** edge and click **Displays**. Choose a row or use ↑ and ↓ followed
by Enter. The native Wayland viewer follows the local keyboard repeat
settings when you hold ↑ or ↓. Releasing the key, leaving the window's
keyboard focus or closing the menu stops the repeat. Home and End jump
to the first and last rows. Esc dismisses the menu.
**Super+Shift+R** cycles views in the focused window. Holding
this shortcut or **Ctrl+Super+Shift+F12** switches only once. Switching
releases held input and waits for the selected image. Click the image to
resume control. On a relay sharing only one view, the shortcut shows a hint.
A host that already offers several sources works with the new menu even
when it supplies names without resolutions.

Ordinary LAN and relay viewers remember the last successfully presented
choice per endpoint, including the relay routing ID. The private file is
`displays.json` in the peer history directory. A new connection first
presents the host default, then selects the remembered label only if it
matches exactly one current grant. A missing or ambiguous label leaves the
default in place. SSH, toggle and managed sessions retain their own selection
policies. The menu and preferences never grant additional screens.

### Switching among explicitly granted sources

Application protocol v11 adds a host-authored source catalog and in-session
source selection. Upgrade both helpers together; v10 and earlier peers are
rejected, with no legacy fallback. This does not change transport encryption.

The default catalog contains **only** the initial `--monitor`, `--region`, or
root selection. Selecting a monitor or rectangle does not also grant the root.
Add grants explicitly when starting the host:

```sh
jwm-remote host --monitor DP-0 --share-monitor DP-1 --share-region 800x600+0+0
jwm-remote ssh user@desktop --monitor DP-0 --share-monitor DP-1 --view-only
# Include the whole desktop only when that is intended:
jwm-remote host --monitor DP-0 --share-root
```

`--share-monitor NAME` and `--share-region WxH+X+Y` are repeatable; `--share-root`
is explicit whole-root permission. Monitor names are bounded to 256 bytes and
cannot contain control characters. At most 31 extra flag values are accepted,
with at most 32 unique sources including the initial selection. Exact duplicate
grants are collapsed. IDs are deterministic within a session: the initial source
is 1, followed by unique monitors, regions, then root. Names and rectangles are
host configuration, never accepted as arbitrary viewer requests. Every grant
is validated at startup; a missing source is an error, never a root fallback.

In the viewer, **Ctrl+Super+Shift+F12** cycles the granted sources, including in
view-only mode. With `--escape-key Pause`, use Ctrl+Super+Shift+Pause instead.
The shortcut stays local, releases input grabs, and holds input until the new
source's frame arrives. Ordinary Ctrl+Super+F12 still releases control.
The X11 viewer in toggle mode also handles **Super+Shift+R** locally
while it holds input. Use `connect HOST --toggle --next-source` from a
window-manager binding to cycle or open that same viewer regardless of focus.

Grants are immutable for the session. Switching selects only an existing ID;
it cannot broaden sharing, clipboard permission, or input permission. Source
changes reset frame/cursor state and release held remote input so old coordinates
cannot act on the new picture. Invalid requests, unavailable sources, and unsafe
geometry transitions close the session rather than silently changing scope.
Changing the source list requires starting a new host session. Existing per-monitor
SSH launch shortcuts remain a separate close-and-reopen workflow. A changed
extra-grant list gets a distinct session identity, so SSH does not silently
reuse a running session with a different grant list.

### Sharing one monitor

The X root spans every monitor, so a dual 1920x1080 desk is one 3840x1080
drawable; an explicit low-bandwidth `--max-width 1280` delivers each display at 640x360.
On a triple head it is 426x240. Sharing one monitor is what makes that legible
again:

```bash
jwm-remote host ... --monitor DP-1
jwm-remote host ... --region 1920x1080+1920+0
```

`--monitor` takes a RandR monitor name — `xrandr --listmonitors` lists them —
and is re-resolved by name whenever the layout changes. A name that does not
exist is an error at startup, listing the names that do, rather than a failure
discovered when someone finally connects. `--region` takes a fixed rectangle
in root coordinates using the usual X11 `WxH+X+Y` spelling and accepts the
negative offsets a left-hand monitor has.

Either way the shared area is clipped to the root. During an existing
connection, a change to the resolved area's position or dimensions ends the
connection rather than silently reinterpreting the frame and input mapping.
This also applies when root clipping changes a fixed `--region`. Reconnect
after verifying the selected area; layout changes do not move the shared area in place. Explicit selection
of another already granted source uses the v11 switch flow above. A missing selected monitor or an area entirely outside
the root is an error rather than a black rectangle.

Input follows the picture. The viewer maps its window onto the shared area, so
the coordinates it sends are area-relative while XTEST warps in root
coordinates; the host adds the origin before injecting. Without that, sharing
the right-hand monitor would land every click on the left one. The host cursor
is translated the same way and clipped when it leaves the shared area.

Sharing a region also shrinks the root-capture staging pixmap to the region
rather than the whole root, which is what the 64 MiB staging limit is measured
against.

### Clipboard sharing

**Copy on the remote desktop and paste here.** With X11 on both ends,
use the viewer's **F3** shortcut on a saved computer or run one command
over SSH.

```sh
jwm-remote ssh user@desktop --receive-clipboard
```

For a separately started desktop, enable outbound copies there and request
them on the viewer. These permissions work independently of input control.

```sh
# Remote desktop, in addition to your usual connection options
jwm-remote host --allow-clipboard --clipboard-direction from-host --clipboard-mode text-images
# Local viewer
jwm-remote connect HOST --receive-clipboard
```

Copy **after** the connection opens. On a view-only connection, someone at
the remote desktop can do this. Each new remote copy replaces your
local clipboard. The viewer never reads or sends your local clipboard in
this mode. When the title says `text ready to paste` or `image ready to paste`,
release grabbed input with **Ctrl+Super+F12**, switch to a local app and
paste normally. The title briefly confirms the update. A later local copy
replaces it as usual. No keystrokes are injected. Paste before disconnecting if
your desktop has no clipboard manager. If JWM recorded the copy, press
**Ctrl+Alt+V** to open [clipboard history](clipboard.md), select the entry
and press **Enter** to restore it after disconnecting. If the title says
`clipboard update skipped` or `clipboard update unconfirmed`, try copying
again. No clipboard content appears in the status message.

`connect`, `session` and `ssh` accept `--receive-clipboard` for text and
images, `--receive-clipboard=text` for text alone, and
`--receive-clipboard=all` to include files. The shortcut sets the direction
to `from-host` and replaces the viewer's `--clipboard`, `--clipboard-mode`
and `--clipboard-direction` flags. It respects `--clipboard-file-limit`.
**F3** also respects saved text-only limits and requests files only for
profiles already set to receive files.

**Copy and paste both ways.** On the X11 desktop choose **Desktop access →
Control + copies both ways** to allow keyboard, mouse, text and images.
For clipboard sharing without input, use **Customize…** and leave input
off. On the viewer select a saved computer, press **F4** (**Copy both ways**),
review the permissions and choose **Connect once**. Check the desktop
strip for **Copies both ways**. If the host limits the direction or
content, the viewer title shows the granted scope. For example,
`host allows desktop to viewer only` means you can receive copies but
cannot send them. If the title says `check desktop clipboard permissions`,
check host consent and make sure at least one direction matches.

When you copy text locally, `text queued to send` means the viewer has
queued the text. Delivery can take longer on a slow link. Consecutive
unsent text copies collapse to the latest value. In the other direction,
`text ready to paste` confirms local X11 clipboard ownership. If both
people copy before either update arrives, the two machines can end up
with different text. To synchronize again, copy the desired text once
more on one side and wait for delivery before copying in reverse.

**Your current viewer clipboard may be sent as soon as you connect.**
Copy again on the host to share something copied there before connecting.
Each new copy replaces the other clipboard automatically. Switch to the
destination app and paste normally. F4 respects saved text-only limits and
requests files only if the profile already enables files in both directions
with a nonzero limit. The desktop preset excludes files.

For separate endpoints use `--allow-clipboard` on the host and `--clipboard`
on the viewer. SSH sets the host policy for the session. For example, to
share only text and images in both directions, run

```sh
jwm-remote ssh user@desktop --clipboard --clipboard-mode text-images
```

**Narrowing what is shared.** The following options apply to `host`,
`connect`, `session` and `ssh`.

- `--clipboard-mode text|text-images|all` (default `all`).
- `--clipboard-direction both|to-host|from-host` (default `both`). Directions
  always name the viewer and host, even on the host command line.

These flags require the existing explicit consent flag (`--allow-clipboard`
on host, `--clipboard` on the viewer). Each end may narrow policy. Only
content and directions permitted at both ends are shared. Use
`--clipboard-file-limit 0` to disable files.

```sh
jwm-remote host --allow-clipboard --clipboard-mode text --clipboard-direction to-host
jwm-remote connect HOST --clipboard --clipboard-mode text --clipboard-direction to-host
jwm-remote ssh user@desktop --clipboard --clipboard-mode text-images --clipboard-direction from-host
```

SSH session reuse includes clipboard consent, effective content/direction and
file limit, input permission, source grants and frame limits. Local input grabs,
seamless handoff consent and the escape shortcut must also match: reopening an
existing viewer cannot silently enable or disable handoff or change its shortcut.
A different
immutable policy is never applied to or used to focus a broader existing
session. Close that session explicitly, then start the new one; a policy change
does not silently close it. Switching monitors with identical policy retains
the existing monitor-switch behavior. Local window size does not change identity.

Connection identity also includes the exact destination, ordered `ssh -o`
arguments and explicit remote helper path. Different arguments conservatively
require closing the old session, even when they might resolve to the same host.
The legacy lock filename remains unchanged: destinations whose names map to
that same slot cannot run concurrently, but no longer reuse or close each
other's viewer. Existing policy-aware clients reject the new versioned label;
stop or upgrade older clients without policy checks before mixing versions.
This identifies the supplied arguments, not the resolved machine: changes to
SSH config, DNS, proxy state or a helper binary at the same path are not detected.

Text-only does not request image/file payloads or read copied file contents.
A file manager may still offer its paths as ordinary text, which text-only can
share. Receive-only endpoints do not capture local clipboard contents. Initial
direction restrictions stay fixed for the session. Saved profiles preserve
initial narrowing, and missing scope fields retain legacy all/both semantics
only when the required clipboard consent boolean is already true.

**Restrict sharing without reconnecting.** In the viewer, press
**Ctrl+Super+Alt+F12** to narrow content one step: all → text + images → text →
off. With `--escape-key Pause`, use Ctrl+Super+Alt+Pause. This works in view-only
mode and releases remotely held modifiers. Ctrl+Super alone still releases
input; Ctrl+Super+Shift still cycles sources. The shortcut does nothing if
clipboard sharing was not negotiated or is already off. It cannot enable
sharing, restore a removed content type, change direction permissions or modify
a saved profile. Start a new session explicitly to broaden sharing.

The title and terminal distinguish a pending restriction from confirmed scope.
Local admission narrows immediately, but confirmation waits for both endpoints'
transfer workers, backend clipboard fences and ordered outgoing records. Only
one restriction can be pending; repeat presses do not issue overlapping
requests. Failure to confirm within the bounded timeout ends the session without
restoring permissions. Native synchronous X11 or file operations can delay this
confirmation. Newly forbidden transfers are cancelled and unfulfilled offers
abandoned; cumulative transfer accounting remains intact.

Restriction cannot retract bytes already transmitted, files already advertised,
clipboard-manager history, or a paste already underway. Already advertised files
retain the existing staging-retention policy. This is a forward sharing boundary,
not an erasure guarantee. Shortcut, clipboard-owner and live paste behavior still
require isolated live-X11 verification; deterministic tests do not establish it.

With the default all/both settings, whatever you copy on either desktop is what
you paste on the other:

- **Text** in any application, as UTF-8, up to 256 KiB.
  If an application offers only text and the first format contains invalid
  UTF-8, the native Wayland clipboard can try another format from the same
  selection, including Latin-1 `STRING`. All attempts share the original
  15-second deadline and the 256 KiB limit. An empty or oversized response
  stops the copy.
  With file sharing enabled, a browser can offer both a URI list and plain
  text for a copied link. The native Wayland clipboard shares the text if
  both formats contain the same single HTTP or HTTPS link. It skips this
  fallback for mixed lists, private offers and links with account details
  in the URL authority.
- **Images** — a screenshot, an image copied in a browser or an image
  editor — as PNG, up to 32 MiB. JPEG and BMP offers are converted to PNG.
  With files and images enabled, the native Wayland clipboard can also read
  an image offered alongside a single HTTP or HTTPS link when no plain text
  is offered. It reads the image from the same selection without fetching the
  URL. An empty or mismatched text offer still prevents this fallback.
- **Files and folders** copied in a file manager (Nautilus, Thunar, PCManFM,
  Nemo, Caja, Dolphin: anything offering `x-special/gnome-copied-files` or a
  `text/uri-list` of local files). Paste them in the other machine's file
  manager. A terminal or editor pastes their paths there instead.

A file selection can contain up to 4,096 top-level items. The list has a
separate 256 KiB limit for the stored paths and another 256 KiB for the
three clipboard formats together (URI list, GNOME file list and plain text).
A longer destination path can make a selection too large at the receiving
end. If a list exceeds a limit, copy fewer items at a time. The session
stays open for the next copy.

Each side watches its local clipboard on a separate connection and thread.
X11 uses CLIPBOARD and native Wayland uses the compositor's data control
protocol. A separate worker moves the files so clipboard reads can proceed
without blocking video or input.

#### Drag files between desktops

Use an updated host with a single whole-desktop share, pointer control,
and a nonzero file limit. On the host choose **Desktop access → Customize…**
and enable **Input**. Set **Clipboard… → Text, images and files → Both ways**
on both sides (press **F2** to edit a saved viewer connection). For SSH,
`jwm-remote ssh user@desktop --clipboard` requests control and two-way file
sharing. Check the local clipboard first, as connecting can share it immediately.

Place a local file manager beside the viewer. Click to select a file or folder,
then hold the primary button and drag it into a folder in the remote image.
In the native Wayland desktop viewer, look for **Drag files to host** in the
title. The viewer requires `wl_data_device_manager` version 3 and a source
offering COPY. Hovering, dropping on a black bar or offering a private item
does not request the file list. If you turn off file sharing with
**Ctrl+Super+Alt+F12**, the native viewer stops pending reads and cancels
any drop it has yet to send. Files already delivered remain in place.

To drag a file from the host, select it inside the viewer and release
outside the entire window over the local folder. X11 targets receive an
XDND offer for `text/uri-list` with the COPY action. A native JWM Wayland
viewer shows **Drag files out** when receiving is available. To let the
pointer leave the window, use **Input while focused** (omit `--grab-input`)
or seamless click or hover mode. You can hold **Ctrl** while dragging out.
Version 3 of the local `jwm_remote_desktop_v1` protocol checks the press
on the viewer surface and pins the native target at the physical button
release. The peer receives
only a single-use token. A release in the letterbox stays inside the viewer.

For a desktop already joined to a relay, press **Super+R → Ctrl+J** on
the host. Choose **Share this desktop → Share one session… → Customize…**.
Enable **Input**, open **Clipboard…**, choose **Text, images and files**
and the permitted direction, then **Continue… → Whole desktop**. Review
the list and select **Share**. This fixed view includes every screen.
The first screen remains selected by default. **Only …** and switchable
**All displays** allow file copies within the clipboard grant but disable
drag and drop. The local `JWM_REMOTE_DRAG_FILES=0` opt-out still applies.
On the viewer, **F2 → Clipboard…** saves the permitted types and direction
for future connections. Both sides must allow a transfer.

For a command-line JWM Wayland host, start `host --wayland-desktop --once` with input
and file clipboard permissions. Check the requested direction in the
confirmation on the host. **Send and receive files by drag** enables both.
Use `--clipboard-direction to-host` or `--clipboard-direction from-host`
to allow just one direction.

- **Receive files by drag** requires version 2 or later of the local
  `jwm_remote_desktop_v1` protocol. The helper pins the native application
  and its geometry before staging the copy. Only after the clipboard owns
  the completed copy can the application accept a COPY offer.
- **Send files by drag** requires version 4 or later. The press must come
  from this connection. Only its native application can supply a non-private
  URI list with COPY enabled. A local drag on the host is never exported.

Local input on the host, a changed target or revocation can cancel delivery.
Use clipboard copy and paste for XWayland applications and older compositors.
The receiving app handles conflicts and may ask for confirmation.

The normal clipboard direction, size limit and staging rules apply. If the
destination does not accept drops, moves away, or the staged files are not
ready within the 30-second drop window, wait for the copy to finish and
paste in the receiving file manager. A new copy supersedes an unfinished
transfer. Restricting the clipboard to text and images also disables file
dragging. Other input and capture modes retain their ordinary clipboard
behavior. Set `JWM_REMOTE_DRAG_FILES=0` on the viewer before connecting to
an older host that cannot negotiate file dragging.

**How files arrive.** A copy is sent as soon as it is made, not when it is
pasted. The receiving machine takes CLIPBOARD at once, so it changes the moment
the copy was made; if you paste before the last byte has arrived, the paste
waits for it (up to 25 seconds, then it is refused and works once the copy has
landed). The viewer's title shows `receiving 3 files 40%`, then `3 files ready
to paste`; both terminals print a line when a copy starts and lands. Received
files are written under
`$XDG_CACHE_HOME/jwm/remote-clipboard/` (by default `~/.cache/...`), on disk
rather than in the RAM-backed runtime directory, in a private directory per
session. Pasting copies them out of there. The three most recent copies are
kept during a session and the newest one after it, so a paste after
disconnecting still works; the next session removes what a finished session
left behind.

**The newest copy wins**, on both machines. Copying anything while a copy is
still travelling, in either direction, cancels that transfer. A cut is shared
as a copy: the originals are never deleted on the other machine's behalf.

**What is carried.** File contents, names (raw bytes, so any name survives),
folders, modification times and executable bits. Not carried: symlinks inside a
copied folder (a copied symlink itself is followed), devices, sockets and
FIFOs, owners, and set-id bits. Unreadable files are left out and counted in
the terminal. The receiver rebuilds the tree inside a fresh private directory:
every name component is checked, nothing is created through a symlink, and
every file and folder must be new, so a peer cannot write outside it.

Selected top-level items with the same name receive a numeric suffix, such as
`name (2)`. For names near the 255-byte component limit, the duplicate name
is shortened to make room for the suffix; valid UTF-8 is not split mid-character.
The first name and all source files remain unchanged. Different shortened names
are still checked for collisions before the transfer is sent.

If a source changes into a FIFO or another non-regular object after the copy
is measured, streaming refuses it instead of waiting for a FIFO writer. A
source rejected during the initial walk is skipped; a change discovered while
streaming fails that transfer because its contents were already announced.
This is not a filesystem snapshot or a timeout for slow filesystem/device I/O.

**Size.** `--clipboard-file-limit SIZE` (default `2G`, on `host`, `connect`
and `ssh`) bounds one file copy; each end enforces its own limit, as sender
and as receiver, and checks it before reading a byte. `0` shares text and
images only. A receiver also refuses a copy that would leave less than
256 MiB free on its disk. A copy over the limit is not shared and the title
says `copy not shared: too large`.

The sender scans at most 100,000 source entries per copy across all selected
roots and their descendants. Skipped symlinks, unreadable entries and directory
read errors count too. The bound applies while enumerating a directory, before
sorting it, so a huge folder cannot first allocate an unbounded child list.
Exceeding the scan limit rejects the whole copy rather than sharing a truncated
tree. This bounds enumeration work and retained entries, not filesystem I/O time.

**Flow control.** By default each image or file transfer starts with 16 KiB
chunks and a 32 KiB window. The sender times whole windows of acknowledged
bytes against the first ACK, then adjusts the window between 16 KiB and
1 MiB. Each chunk is at most half the window and at most 128 KiB. Starting
small limits the data a new text copy must wait behind if you replace an
image or file before it finishes. Bytes already sent over TCP still drain
in order. The receiver acknowledges a chunk after writing it. Delayed ACKs
for cancelled transfers release session credit without training the new
transfer. The session limit remains 1 MiB of unacknowledged data. A peer
that overruns this limit ends the session.

The sender initially counts at most one second of the first ACK time as
round-trip delay. On longer paths it also times a record queued after that
ACK. Once a cumulative ACK covers that record, the shortest confirmed time
can raise the limit to at most five seconds. This lets the window grow on
links with sustained delays above one second. An isolated startup stall
cannot raise the limit by itself. The sender tracks one record at a time
using offsets within the current copy, without sending extra packets.

The clipboard worker reads files directly into outgoing records. The viewer
passes those buffers to its writer queue, where adjacent cumulative ACKs for
the same transfer can share a slot. A replacement preserves the original
queue age and cannot cross a change in sharing permissions.

Both endpoints recheck the current sharing permissions immediately before
writing each queued record. An allowed file or image chunk uses its existing
buffer. If permission has been withdrawn, only the omitted byte count goes
over the wire for that chunk so the peer can return transfer credit.

When startup ACKs arrive together on a high-latency link, the sender
first doubles the window. A full refill taking between one and roughly
1.25 round trips can then allow fourfold growth if the baseline is at
least 200 ms. A burst shorter than a round trip cannot trigger that step.
For these long round trips, a window of 64 KiB or more is split into
at least four records so credit can return sooner after a slowdown.
While the host also receives video ACKs, it splits these long-latency
windows into eight records so frame writes can interleave with file data.

A cumulative ACK can free several records at once. By default, the host
refills available credit immediately. Set
`JWM_REMOTE_CLIPBOARD_VIDEO_PRIORITY=1` on the host to spread out these
bursts while video and a copy share the connection. This can reduce pauses
between visible frames at the cost of longer copies. If the first ACK
takes at least 500 ms, video ACKs are recent and the window is at least
64 KiB, the host spreads one window over three quarters of the first ACK
time (measured up to one second). Each gap scales with the record's share
of the window and is capped at 100 ms. The host skips further waits for
that copy if a subsequent timed record is acknowledged in under 500 ms
or if the receiver confirms all sent bytes before the next slot.
A replacement copy, permission change or disconnect can interrupt the wait.

For baselines of at least 80 ms, the host also limits queued file data
using the observed delivery rate over one round trip plus 60 ms. This can
lengthen a copy while reducing stalls in the video sharing its connection.
On a path of at least 500 ms, a small window can spend most of its time
waiting for credit. After startup, when a window of at most 128 KiB arrives
within 90 ms of the baseline, automatic mode can use the refill estimate
to recover more quickly. The first window and the 1 MiB session credit
limit stay unchanged. Video priority retains its usual pacing.
Explicit `JWM_REMOTE_CLIPBOARD_BULK_KBIT` settings bypass automatic tuning.

On high-latency links, the sender can finish sending a small file or image
before the first acknowledgment arrives. This applies to the next file or
image in the same direction within five seconds after a fully acknowledged
transfer of at least 1 MiB that averaged at least 640 KiB/s and finished
with a window of at least 128 KiB. The new transfer must be over 32 KiB and
at most 128 KiB including any file manifest. If it is still current after
100 ms and no bytes have been acknowledged, the sender can send the rest.
A quick replacement during that interval keeps the usual startup limit.
If bandwidth drops suddenly, a later replacement can still wait behind
the bytes already sent. An explicit
`JWM_REMOTE_CLIPBOARD_BULK_KBIT` budget always takes precedence.

**On connect,** if its outgoing direction is enabled, the viewer shares what is already on its clipboard — what you
copied just before connecting is usually what you mean to paste — and the host
does not, so the two machines never swap clipboards.

Two limits from JWM's local clipboard history apply here too. Text marked
secret by a password manager — the `x-kde-passwordManagerHint` convention and
its variants — is never shared. And payloads are validated before they are
handed to the local X server: text must be valid UTF-8 within its cap, and an
image must decode as a PNG within 16 megapixels.

**Understand what this shares.** With default all/both clipboard sharing on, everything you copy
on either machine crosses the network to the other, for as long as the session
lasts — including files you copy in a file manager, which are sent whether or
not you paste them there. That is the point of the feature, but it is a much
broader grant than screen sharing alone, so it stays opt-in on both ends rather
than following from `--allow-input`. Use `--clipboard-file-limit 0` to share
text and images but not files.

#### Optional local clipboard staging cap

The per-copy limit above does not bound all received copies across sessions.
To opt into a shared admission cap, run these commands **on each receiving
machine separately**, as the same user and with the same cache environment as
its `jwm-remote` processes:

```sh
jwm-remote clipboard-staging status
jwm-remote clipboard-staging set-limit 8G  # Example only; choose your own limit.
jwm-remote clipboard-staging disable
```

There is **no numeric default**: staging remains uncapped unless you explicitly
run `set-limit`. The setting is local to the private
`$XDG_CACHE_HOME/jwm/remote-clipboard/` root (otherwise
`$HOME/.cache/jwm/remote-clipboard/`). It is not forwarded by `ssh`, negotiated
with the peer, or stored/overridden by a connection profile. A different cache
root has independent settings and accounting. These maintenance commands open
neither X11 nor a network connection and do not grant clipboard consent.

`SIZE` accepts positive whole bytes or binary K/M/G/T suffixes, including
KB/KiB spellings, case-insensitively. Surrounding whitespace and a space before
the suffix are accepted. Exact fractions such as `1.5G` are accepted; fractional
bytes, zero, overflow and scientific notation are rejected. Fractions have at
most 18 decimal places. Use `disable`, not a zero limit, to return to uncapped
admission. The existing `--clipboard-file-limit` parser and defaults are unchanged.

- `status` is read-only: it does not create a missing cache root, write or repair
  accounting, reclaim stale records, or remove files. It prints the escaped
  local root, cap in exact bytes (or `disabled (uncapped)`), reserved archive
  bytes, reservation count and whether accounting has been initialized. Safe
  inactive legacy copies are included through a bounded read-only inventory
  when needed. An initialized accounting file does not mean a cap is enabled.
  Unsafe or uncertain inventory is an error, not an assumed zero.
- `set-limit` explicitly enables or replaces the cap. A requested limit below
  current accounted usage fails without replacing the previous setting or
  evicting copies. Choose a sufficient limit or resolve the existing retained
  files through their normal lifecycle first. Setting a cap does not forcibly
  cancel already admitted transfers.
- `disable` removes the cap while preserving accounting and staged files. It
  does not reset usage, delete copies, or promise that the disk has free space.
  If complete accounting cannot be inspected, it fails without reporting a
  partial total.

**Upgrading an existing cache.** Upgraded receivers track their reservations
persistently even before a cap is enabled. Until the first successful
`set-limit`, they can coexist with untracked live older processes, whose
session directories are not swept while those processes may still be running.
Because those old writers do not report reservations, `status` and first
activation refuse to report a complete total while one is live. Stop older
`jwm-remote` processes that used this root before enabling the cap. A live
upgraded process with tracked reservations does not by itself prevent activation.

First activation imports safe inactive legacy copies without removing them,
checks that the requested cap covers all accounted usage, and permanently
requires tracked writers for that root. **Disabling the cap does not undo that
tracking requirement.** Use upgraded binaries thereafter: old binaries can
bypass the cap, and unexpected untracked directories make newer operations
refuse rather than guess. Incomplete, malformed or identity-mismatched metadata
is refused rather than silently reset. Unknown process state and PID reuse
are treated conservatively, so old files or reservations may remain charged.

The cap charges **logical reserved archive bytes**, including serialized entry
headers, names and file contents. It is shared across cooperating processes
using this one private root. An incoming archive must fit in the remaining
budget before its transfer is admitted; it does not grow unaccounted while
being written. Active and retained reservations both consume that budget.
This is not a filesystem quota, disk-block or metadata/inode limit, a global
per-user limit across different roots, or protection against older binaries or
other same-user writers. The existing per-copy limit and free-disk check still
apply independently.

Admission does not evict an older copy to make room. The separate retention
policy remains newest three during a session and newest one after shutdown,
with the existing conservative treatment of advertised or uncertain clipboard
paths. Deletion failures and uncertain cleanup can leave reservations charged;
turning the cap off does not discard that accounting. A cap refusal means the
incoming copy was not admitted, not that an earlier paste has been revoked.

State changes and reservations use a shared root lock. Contention fails
immediately rather than waiting for another process. Metadata and inventory
work have explicit size/count bounds: 4 MiB metadata, 1,024 recorded sessions,
16,384 reservations and 1,088 root entries. Payload-tree walks are capped at
1,000,000 entries, depth 64 and 4,096 relative-path bytes. These bookkeeping
limits still apply when the byte cap is disabled. Filesystem calls themselves
are synchronous and have no elapsed-time bound. A read-only status failure is not
permission to delete accounting files or repair permissions manually. Stop
conflicting processes or investigate the reported filesystem problem before
retrying. Offline tests cover the local accounting and CLI contracts, not live
X11 pasting, real disk-pressure behavior, or a multi-hour resource soak.

### Independent cursor plane

When negotiated, cursor movement and shape changes travel outside video in
bounded authenticated records. `CursorShape` (kind 15) contains shape ID `u64`,
width/height/hotspot coordinates as four `u16`s, then premultiplied RGBA bytes.
Shapes are at most 256x256, with an in-bounds hotspot; IDs must be nonzero.
`CursorPosition` (kind 16) contains sequence, geometry epoch and shape ID as
three `u64`s, source width/height as two `u16`s, signed `i32` x/y, and a strict
0/1 visibility byte. All integers are big-endian. Shape precedes the first
position that references it. Unknown shape references, replayed positions,
backwards epochs and malformed payloads close the session. Motion uses a
single latest-value slot rather than an unbounded queue.

The tile-frame header appends geometry epoch `u64` after the dirty-tile count,
before its bitmap (32-byte header total). A source/bounds epoch change forces
a keyframe even if dimensions and pixels are identical. Decoder snapshots,
viewer RGB reuse and cursor placement cannot cross epochs. A future cursor is
retained but hidden until matching video geometry arrives; old cursor state
cannot overlay a new same-size source. Source monitor changes that previously
required reconnect still require reconnect; epochs do not expand input scope.

The X11 host polls authoritative XFixes shape and pointer position on a separate
16 ms deadline before video-FPS pacing and credit checks. Video readback can
still delay a cursor poll; this is not a separate capture connection/thread.
Cursor messages do not renew the receiver’s video idle budget. Cursor-only
changes no longer invalidate video Damage gating or composite pixels into
captured frames. The X11 viewer caches an ARGB32 XRender Picture and queues OVER
onto its window
after restoring the clean backing. Same-shape motion performs no GetImage,
full-frame upload or synchronous reply wait. Shape changes perform a bounded
upload. The old cursor rectangle is restored and Expose/resize repaints it.
Host-local motion and view-only sessions use the same path.

The native Wayland desktop viewer places an input-transparent, non-grabbing
popup over the last presented video. Both viewers use the same hotspot,
clipping and geometry checks. A reposition can be outstanding while new
positions arrive. Only the newest pending position is retained. Integer
motion reuses the sprite buffer and damages just the sprite, without a
video commit or presentation acknowledgement. The viewer bounds the two
ARGB buffers to 1024 × 1024 physical pixels each and hides a larger scaled
sprite. The remote cursor remains visible beside the Displays menu. If
any part of the sprite would cover the menu, the viewer hides it until it
moves clear or the menu closes. The local pointer controls the menu.
A discarded picture, source switch or disconnect removes the overlay.
Scoped window viewers
continue to use their existing cursor behavior.

An oversized/unavailable cursor or recoverable XFixes failure sends a bounded
transparent hidden sentinel, removing an earlier visible cursor safely. A cursor
outside the selected sharing region also uses that sentinel and coordinates
(0,0); private off-region cursor shapes, serials and positions are not sent.
Composited fallback keeps the previous cursor-in-video behavior.
Multi-X-screen servers explicitly negotiate composited fallback: XFixes cursor
images have no root identity, so a pointer crossing roots between replies
cannot be safely admitted. Ordinary multiple monitors on one RandR root
remain supported by the independent plane.

On JWM Wayland, only the approved helper may request separate pixels.
The compositor waits for the first successful output readback, then
answers one outstanding request with the latest cursor. It renders the
named or application-provided cursor alone into a transparent target when
its contents, size or hotspot change. The pixels travel locally in a
sealed file. Position-only updates reuse that image. A hidden cursor,
an oversized image or a pointer outside the approved outputs clears it.
The helper also checks the selected monitor, crop and gaps before assigning
a network shape ID. The cursor uses the same connection and revocation
conditions as the display share. `JWM_REMOTE_CURSOR_WORKER` applies only
to X11 sources.

Other screen captures on the same output keep their own pixels. Older
compositors and scene-linear output paths use the cursor-in-video mode.
If an active separated share changes to a rendering path that bakes in
the cursor, the helper must start a fresh share.

Live X11 behavior and end-to-end latency still require validation on a real
server: this cloud environment cannot create the Unix socket Xvfb needs.

### Viewport negotiation

Before negotiation the viewer queries the monitor under the pointer (falling
back to the primary monitor or root dimensions) and includes its bounds in the
authenticated hello. The host applies these bounds before its first capture,
subject to the same operator ceiling and minimum dimensions as later updates.
A missing initial viewport requests host defaults; a half-empty viewport is
invalid. Window-manager resizing and monitor changes after negotiation are
handled by the normal viewport updates.

The viewer then reports its actual window size, and the host stops encoding pixels that
window cannot show. A 640-wide viewer previously received a 1280-wide image and
threw half of it away on arrival; the request is re-sent whenever the window
resizes, coalesced so an interactive drag produces one request rather than one
per intermediate size.

`--max-width` is a ceiling, not a target. A request may only ever narrow it, so
a peer can never make the host spend more readback, encode time or bandwidth
than the operator allowed; requests below the 320x200 floor are clamped to it.
To let a large viewer receive more detail, raise `--max-width` on the host —
that stays an operator decision.

The encode is fitted inside *both* the viewer's width and its height, whichever
binds harder, preserving aspect and never upscaling. Clamping width alone made
one `--max-width` mean very different amounts of work depending on how the
host's monitors are arranged: a 3440x1440 side-by-side root becomes 1280x535,
while a 2560x2880 stacked root becomes 1280x1440 — 2.7 times the pixels for the
same flag — and a portrait root is barely clamped at all. `--max-width` still
has no height counterpart of its own; the viewer's height is what bounds that
axis.

Changing the encoded size retargets the XRender scaler and forces one keyframe,
since the viewer's canvas geometry has changed. Measured on a 3440x1440 host as
a viewer resized from 1280 to 640 wide: capture fell from 18.3 ms to 9.5 ms per
frame, encode from 2.2 ms to 0.6 ms, and capture-to-ACK from 4.9 ms to 2.4 ms.

### Capture scheduling

`--fps` is a rate limiter, not a schedule. The capture loop waits on the X
connection and captures as soon as the server reports something, never more
often than the requested interval. Capturing on a fixed grid instead made every
interaction wait for the next grid point — a mean of half an interval, 42 ms at
the earlier 12 FPS setting — for a tick that had nothing to do with it.

The wait consumes only the remaining rate-limit interval. Once capture is due,
it does not wait a second complete interval for an X11 event: cursor movement
alone need not produce a selected Damage event. The older double wait could
halve cursor-only update cadence. Early events still cannot exceed `--fps`,
and mailbox/ACK backpressure remains unchanged. Shutdown is checked between
wait slices no longer than 20 ms. Notifications x11rb
already buffered while waiting for a capture's own reply are drained before the
descriptor is polled, so an event in hand never waits on a socket with nothing
left to deliver. The damage gate still decides whether a wake is worth a
readback, including its forced refresh and cursor probing, and an early wake
still passes through capture-mailbox backpressure.

Measured on a live 3440x1440 session at the earlier 12 FPS setting, `scheduled` fell
from a constant 60 per five-second window to 21-51, tracking real screen
activity instead of the clock. A change arriving while the rate limiter is
still holding is not lost: it stays pending in the gate and is captured as soon
as the interval allows.

### Reading the capture mode

Each telemetry line begins with the paths the capture loop is actually taking,
and every transition is announced as it happens:

```text
jwm-remote: host 5.0s mode overlay/xrender/shm/damage/cursor-events scheduled 60 ...
jwm-remote: capture mode now overlay/cpu-resize/shm/damage/cursor-events
```

The healthy reading is `overlay/xrender/shm/damage/cursor-events`, or
`overlay/cpu-resize/shm/damage/cursor-events` on NVIDIA's proprietary driver
(see [Half-drawn frames on NVIDIA](#half-drawn-frames-on-nvidia)). Each field
names its fallback explicitly rather than disappearing, so a degraded session
is obvious at a glance: `root`, `cpu-resize`, `core-getimage`, `no-damage`,
`cursor-poll`, and the `geometry-poll` / `compositor-poll` fields that appear
only when those caches have stopped following notifications. `cpu-resize` and
`no-damage` in particular are large, and each of them used to be announced only
once, by a line that had long since scrolled away.

### Machine-readable pipeline timings

For repeatable terminal/browser/Isaac Sim workloads and physical latency
measurement, see [the workload baseline protocol](remote-workload-benchmark.md).
For a local Xvfb comparison with controlled bandwidth, delay, TCP packet
loss and optional concurrent file integrity checks, see
[weak-link measurements](remote-weak-link.zh-CN.md). Offline telemetry
analysis does not certify physical input-to-display latency.

`jwm-remote host --stats-json` replaces the five-second human statistics line
with a JSON object on stderr (`type: "jwm_remote_host_stats"`, schema version 1).
Other diagnostics still use stderr, so select JSON objects by their `type`
rather than treating every stderr line as JSON. The final partial window is
also emitted on shutdown. Statistics contain no screen pixels, clipboard
content, keys or input events.

`connect --stats-json` emits viewer windows as `jwm_remote_viewer_stats`.
`ssh --stats-json` enables both ends and relays the host records on the same
stderr stream. Use the `session_id` and source epoch, geometry epoch and frame
sequence to correlate records. Stage times use the recording process's
monotonic clock. A host's `last_sent_frame` identifies the last emitted frame.
A viewer's `first_frame` and `last_frame` identify the first and last decoded
frames in each reporting window. Compare their `encoded_dimensions` to see
whether the frame size changed during startup. Use `acked` for display confirmation.

To investigate a long pause, inspect these optional schema-1 fields.
Each stores at most one observation per window. An empty observation is
`null`.

- Host `oldest_pending_frame` reports the oldest outstanding display credit
  at sampling time. Its `age_ms` starts at credit reservation, so the frame
  may still be in a socket write. The credit snapshot follows the counter
  snapshot and can reflect concurrent progress.
- Host `slowest_ack` identifies the drawn frame with the longest
  `send_to_ack_ms` among ACKs received in this window. `retired` includes
  any earlier frames covered by that cumulative ACK. Times and bytes
  describe only the drawn frame.
- Viewer `longest_presentation_gap` measures time between consecutive
  video completions in the same source and geometry, including across
  window boundaries. A repair or proof interrupts the pair. Its decode,
  queue and completion durations belong to the later frame. The gap can
  include an idle desktop, skipped frames and network delays.
- Viewer `sender_ack_queue_ms` and `sender_ack_write_ms` isolate frame
  acknowledgements within the existing control stages.

Stage `quantiles.window_max_ms` tracks the full window, including peaks that
have left the 128-sample percentile buffer. Use the
[workload report](remote-workload-benchmark.md) to find these observations
across a run.

Viewer decode timing ends when a complete image is ready. Presentation queue
timing ends at submission, and completion timing covers submission through
the backend's ACK condition. The first presentation stage measures from the
authenticated first-frame wait, and source switching measures from an accepted
`SourceChanged` to the first presentation for that epoch. The hardware stages
measure codec calls, synchronous download, pixel conversion and RGB copy
separately. After the first frame, viewer JSON splits the read of each
authenticated video record into three stages. `frame_header_wait_ms` includes
idle time until the complete header arrives. `frame_body_receive_ms` covers
length checks and buffer preparation through the complete ciphertext and tag
read. `frame_authentication_ms` covers authentication and record validation
after that read. The samples use the viewer clock and complete before decoding
or placement in the read-ahead queue. Sender queue times run from enqueue to
dequeue, and write times cover successful authenticated write and flush. Queue
depth and bytes are maxima among samples taken at dequeue. Each stage exposes
its observation count, mean in milliseconds and recent-window quantiles. An
absent observation produces a null stage mean.

Viewer JSON counts reported hardware RGB materializations in
`hardware_rgb_work`. The pool records fitting checkouts, fresh reserves,
growth reserves, requested bytes and the added `Vec` capacity. The download
counters distinguish initial population, reuse of the same software backing
and replacement of populated backing. The copy counters give visible RGB
bytes written by whole-frame and banded packing. These are logical byte and
capacity counts at those sites. A native frame contributes when it is
materialized as RGB for fallback. Its work may appear in a different window
from the original decode.

Detailed native X11 windows include `native_x11_stages`. They record VA
surface wait and frame export, RGB target allocation, EGL submission and
fence wait, plus the X11 DMA-BUF import, XRender picture setup, clean
backing update and window submission. Window submission ends after issuing
the ordered completion request. The existing presentation completion stage
includes the time to consume its event.

#### Experimental scheduling controls

- With `JWM_REMOTE_GPU_PRESENT` on X11, set `JWM_REMOTE_X11_LAZY_PICTURE=1`
  to create the imported frame's XRender picture only when a draw needs
  scaling. A native-size copy can use the pixmap directly. If a resize
  first needs scaling, the retained pixmap supplies the picture for its
  redraw. Clear the variable to use eager picture creation. GPU storage
  and drawn acknowledgement ordering follow the existing native path.
- With `JWM_REMOTE_GPU_PRESENT` on X11, set `JWM_REMOTE_X11_PREFETCH_TARGET=1`
  to allocate one fresh RGB target ahead on a worker. A late or differently
  sized allocation leaves the synchronous path available. The worker only
  allocates unused storage. The presenter still owns drawing, import and
  completion.

- Set `JWM_REMOTE_CURSOR_WORKER=1` on an X11 host to sample on an independent
  X11 connection when the peer has negotiated the cursor plane. Cursor
  samples are checked against the active source and geometry. Clear the
  variable to use the capture-loop sampler.
- Set `JWM_REMOTE_READ_AHEAD=1` on an ordinary X11 viewer or a native Wayland
  `--view-only` viewer to read authenticated messages ahead of sequential
  decoding. The FIFO holds up to two records, has a byte limit and closes
  the session if the oldest queued record waits two seconds.
  The queue deadline also applies while a decoder is occupied or the reader
  is waiting for the rest of an authenticated record.
  Source transitions and cursor records around a transition retain wire
  order. The X11 experiment also supports XTEST sessions. Clear the variable
  to use synchronous dispatch and decode.
- Set `JWM_REMOTE_CLIPBOARD_BULK_KBIT` to the estimated available send rate in
  kbit/s on the peer sending clipboard files or images. This sizes the records
  and cumulative acknowledgement window using 25 ms and 60 ms budgets.
  For example, `10000` selects 31,250-byte chunks and a 75,000-byte window.
  Clear the variable to restore automatic sizing for each transfer.
  Apply the setting separately on each sending endpoint.
- Set `JWM_REMOTE_CLIPBOARD_VIDEO_PRIORITY=1` on the host to prioritize
  frame updates during high-latency file and image copies to the viewer.
  Clear the variable to restore immediate refills. An explicit
  `JWM_REMOTE_CLIPBOARD_BULK_KBIT` setting takes precedence.
- Set `JWM_REMOTE_X11_REGIONS=1` on an X11 JPEG host to try regional XDamage
  readback. It applies to native-size overlay capture with the independent
  cursor plane. The host uses a private RGB baseline and publishes complete
  snapshots. Large, fragmented or concurrent updates trigger a full readback.
  Host JSON reports regional and full frames, planned readback requests and
  pixels under `x11_capture.regional_readback`. Clear the variable to restore
  ordinary full readback.
- Set `JWM_REMOTE_ADAPT_VIDEO` to `text`, `desktop` or `motion` on a host
  using NVENC. The governor waits for consecutive reporting windows and
  changes one rate target at a time. It reduces bitrate for sustained socket
  write pressure and FPS for sustained capture, encode or feedback pressure.
  A rate change starts a same-format NVENC session with an IDR. Clear the
  variable to use the original fixed hardware settings.
- Set `JWM_REMOTE_ADAPT_RESOLUTION=1` on an X11 NVENC host using the `desktop`
  or `motion` policy to enable 75% and 50% resolution tiers. The percentages
  apply to both axes after the host, viewer and decode limits. A reduced tier
  needs a long axis of at least 320 pixels and a short axis of at least 180.
  Sustained capture, encode or measured decode pressure can reduce the size
  after FPS reaches the policy floor. A viewer-driven reduction needs two
  consecutive windows with mean decode time at least one frame period, or
  above 70% of that period with backpressure in the same window. Backpressure
  means mean credit wait exceeds 55% of a period or skipped captures exceed
  one quarter of completed captures. A decoder that keeps pace at the lower
  FPS can therefore retain fine detail. Recovery restores bitrate, then size,
  then FPS. If decode recovers and viewer scaling remains slow, the host can
  restore a decode-driven size tier while keeping the slower FPS. An authorized
  source change or a new viewer bound starts at full size within the active
  limits. Each size transition advances the geometry epoch and starts with an
  IDR. Clear the variable to keep rate adaptation at the ordinary capture size.
- Set `JWM_REMOTE_ADAPT_FEEDBACK=1` on the hardware viewer to offer the
  application v36 video-feedback profile. A host with NVENC adaptation
  enabled can accept the offer. Its governor uses decode, presentation
  queue and completion durations attached to drawn ACKs for the current
  source and geometry. Repeated viewer pressure lowers FPS. Recovery needs
  a full observation window of current feedback. The timings use durations
  from the viewer's clock. A current helper can select v35 for fixed video
  or JPEG. Leave the variable unset when using a v35-only host.
- Set `JWM_REMOTE_HEVC444_LOSSLESS=1` on a `remote-h264` build of the X11
  desktop host to try HEVC 4:4:4 NVENC with lossless tuning and constant QP 0.
  Enable HEVC on the host with `--allow-h264 --allow-hevc444` and use a viewer
  that offers HEVC 4:4:4. The encoder preserves YUV444 samples from RGB color
  conversion. Start the host with `JWM_REMOTE_ADAPT_VIDEO` and
  `JWM_REMOTE_GPU_CAPTURE` unset to use this mode.
  Other viewer codec offers use their normal negotiation. A failed mode probe
  or an active encode failure, including the 1 MiB access-unit limit, uses
  JPEG on the same capture source. The active encoder log identifies
  `NVENC, lossless constant QP 0` after the first successful picture. Clear
  the variable or set it to `0` to restore the original rate control.
- Set `JWM_REMOTE_PARALLEL_YUV420=1` on an NVENC host to convert RGB to
  4:2:0 in parallel, or on a viewer to convert downloaded 4:2:0 video to
  RGB in parallel. Each endpoint opts in separately. The conversion needs
  at least two workers, even coded dimensions and at least 1,048,576 pixels.
  Workers reuse scratch buffers for the rows around each band boundary.
  The log reports `parallel 4:2:0 conversion active` when this converter
  initializes. The viewer writes visible rows from that scratch storage
  into the recycled RGB frame. Viewer JSON counts that work in
  `hardware_conversion_ms` because the workers convert and pack concurrently.
  Clear the variable to use whole-frame 4:2:0 conversion.
- Set `JWM_REMOTE_VAAPI_DIRECT_MAP=1` on an X11 H.264 viewer using CPU RGB
  presentation to try reading its VA-API NV12 surface directly. The viewer
  copies the active image rows into one reusable padded NV12 frame before
  converting to RGB. If the decoder or surface rejects mapping, the viewer
  downloads the same decoded picture and uses downloads through that source
  and geometry scope. Viewer JSON reports mapped and fallback frames and
  staged bytes in `hardware_rgb_work.vaapi_map`. The
  `hardware_direct_map_ms` stage includes synchronization, mapping, the copy
  and unmapping. Clear the variable to use the ordinary download path.
  The active-plane copy builds against the tested FFmpeg 4.4 and 6.1 ABIs.
- Set `JWM_REMOTE_X11_PREPARE=1` to move CPU scaling and BGRX packing of
  eligible full H.264 or HEVC pictures off the X11 presenter. One job keeps
  its decoded image and the viewport version it targeted. The presenter
  uses it only for that viewport, and a resize can draw the original RGB
  picture through the synchronous path. A new source or frame geometry
  takes precedence over older preparation. The X11 upload and copy
  completion still gate each acknowledgement. The experiment covers compatible
  24-bit BGRX32 visuals with unchanged or downscaled pictures. The detailed
  report exposes `x11_cpu_preparation`, `x11_cpu_prepare_ms` and
  `x11_presenter_submit_ms`.
- Set `JWM_REMOTE_X11_DIRECT_SHM=1` on an X11 viewer to pack a full-size
  RGB image directly into a free MIT-SHM upload buffer on compatible
  24-bit, 32-bits-per-pixel visuals. This applies with or without black
  borders when the image is displayed at its original pixel size. Scaled
  and partial updates use the existing upload path. A busy upload buffer
  ring uses the core X11 fallback. The viewer logs `direct RGB-to-MIT-SHM
  upload active` on its first matching completion event. Clear the variable
  to restore the intermediate XImage for these full uploads.
- Set `JWM_REMOTE_KEEP_WINDOW=1` for direct X11 or Wayland desktop view-only sessions with
  `--reconnect-attempts` and clipboard off. After an eligible transport drop,
  the same window keeps the last picture and shows a disconnected title.
  Closing it during backoff cancels recovery. Closing during authentication
  or the first-frame wait also shuts down that retry socket. A fresh
  authenticated connection starts from the host's initial source and the
  viewer keeps its local size and position. Clear the variable to reopen a
  window on retry.
- Set `JWM_REMOTE_GPU_PRESENT` to the DRM render node used by the X11
  screen for native H.264 presentation. The current path supports VA-API
  NV12 with separate R8 and GR88 planes. It samples them in GLES, renders into
  a linear XRGB8888 DMA-BUF and imports the result as an X11 DRI3 pixmap.
  Use `jwm-remote doctor --viewer-backend x11 --probe-gpu-present /dev/dri/renderD128` on that
  viewer display to check the device, render a cropped test picture and
  compare its colors. On mixed Intel/NVIDIA X11 setups where the normal
  scaling policy disables XRender, choose `--scaling gpu` explicitly when
  running this experiment.
  An unavailable path or rejected import switches to RGB. A failed GPU
  synchronization ends the affected hardware attempt and uses the existing
  cleanup and fallback rules. JSON reports `last_presentation_path`,
  `native_presented` and `native_preparation_and_submit_ms`. A native
  frame's acknowledgement still follows the X11 completion event.
- On a native Wayland viewer, set `JWM_REMOTE_GPU_PRESENT` to the compositor's
  DRM render node. A desktop connection can include input. Use view-only
  mode for a scoped window connection. With negotiated H.264, the
  client uses VA-API and GLES to draw into a linear XRGB8888 DMA-BUF at the
  viewer's current buffer scale. The compositor must advertise that format on
  the same device through `linux-dmabuf` feedback. A recoverable import
  rejection switches the same window to XRGB SHM using the decoded picture.
  Only a matching `wp_presentation.presented` earns a frame acknowledgement.
  Viewer telemetry reports `wayland-vaapi-dmabuf` and counts hardware downloads.
  Run `scripts/test-remote-wayland-cli.sh --gpu-viewer-4k /dev/dri/renderD128`
  for an isolated 3840×2160 H.264 import and presentation check on the
  intended Intel render node.
- Set `JWM_REMOTE_GPU_CAPTURE` to the render node used by the X11 host
  screen and run with `--allow-h264` and explicit `--capture-source root`
  or `--capture-source overlay`. The viewer must offer H.264 and the
  independent cursor plane. Explicit CPU scaling and static lossless mode
  use the ordinary path. The host probes DRI3 export, same-device VA-API
  processing and H.264 encoding with a private pixmap before selecting the
  encoder. An unsupported startup combination uses the ordinary capture
  and codec negotiation. A runtime failure switches to JPEG from a fresh
  CPU capture of the same authorized source. JSON reports
  `vaapi-resize/dri3-dmabuf` in `mode` and the
  `hardware_encode_stages.native_dmabuf_import_ms` timing.
- Both Wayland capture modes below try VA-API video processing for the
  conversion to NV12. If the driver cannot create the processing config
  or context, the host tries GLES before falling back to ordinary capture.
  Check `mode` in `--stats-json` for `vaapi-resize/wayland-dmabuf` or
  `gles-resize/wayland-dmabuf`. Both use VA-API H.264 encoding.
- On a JWM Wayland desktop host, set `JWM_REMOTE_GPU_CAPTURE` to the local
  compositor's render node and use `host --wayland-desktop --once --allow-h264`.
  Choose a single full output with `--monitor NAME` or use a single-output
  desktop. Integer and fractional output scales are supported. The host
  imports the full capture buffer. With local desktop protocol v9, source
  dimensions, cursor placement and input all use upright output pixels.
  Earlier versions use the logical size for a single display. JPEG fallback
  preserves the negotiated coordinates and source identity. The compositor
  must support linear XRGB8888 DMA-BUFs on that device. Region, combined
  multi-output and switchable shares keep the ordinary SHM path.
  Desktop permissions, cursor handling and change notifications are the
  same with either buffer type. The private preflight frame is discarded.
  If a GPU import or render fails at runtime, the host captures a fresh
  image of the same output in SHM and switches to JPEG. Local revocation
  and layout changes still end the session. Run
  `scripts/test-remote-wayland-cli.sh --gpu-desktop /dev/dri/renderD128`
  to check the full desktop path and fallback on an isolated test output.
- With an individual Wayland window, use `JWM_REMOTE_GPU_CAPTURE=/dev/dri/renderD128`
  and run `jwm-remote host --wayland-select --allow-h264`. The peer must
  offer H.264 and view a fixed, authorized window. The compositor needs
  to advertise same-device linear XRGB8888 DMA-BUF capture. The host
  preflights capture and H.264 on that source, then submits GPU buffers
  to VA-API without reading the pixels into CPU memory. A rejected
  import or render uses SHM and JPEG on the same authorized window.
  Scoped Wayland window control and proof modes still use JPEG.
  For an isolated GPU test, run
  `scripts/test-remote-wayland-cli.sh --gpu-capture /dev/dri/renderD128`
  with the intended VA-API driver and FFmpeg development files.

`jwm-remote doctor --probe-gpu-encode /dev/dri/renderD128` exports a
synthetic decoded NV12 surface, imports the DMA-BUF into a separate
VA-API H.264 encoder frames context on that device, and checks the resulting
IDR against four test colors.

Check the separate probe output for the endpoint's encoder, decoder, import
or presenter. `doctor` can pass the display and key checks while reporting
that a codec or import is unavailable. Use the active capture and
presentation paths from a real session when recording device support.

#### Roll back individual remote paths

Restart the affected endpoint with its original source, key and permission
arguments. In these commands, replace `…` with those arguments and `HOST`
with the existing peer. Replace any existing codec or retry setting when the
command explicitly selects one.

| Path to roll back | Endpoint command | Result |
| --- | --- | --- |
| GPU capture | `env -u JWM_REMOTE_GPU_CAPTURE jwm-remote host …` | Ordinary capture on the selected source |
| X11 regional readback | `env -u JWM_REMOTE_X11_REGIONS jwm-remote host …` | Full readback within the selected X11 capture scope |
| Hardware video codec | `jwm-remote connect HOST --jpeg …` | Negotiate JPEG |
| GPU presentation | `env -u JWM_REMOTE_GPU_PRESENT jwm-remote connect HOST …` | Display decoded RGB on the same viewer backend |
| X11 CPU presentation preparation | `env -u JWM_REMOTE_X11_PREPARE jwm-remote connect HOST …` | Prepare CPU pixels on the presenter thread |
| Wayland RGB backing reuse | `env -u JWM_REMOTE_WAYLAND_REUSE_RGB jwm-remote connect HOST …` | Use fresh GBM backing for native presentation |
| NVENC rate adaptation | `env -u JWM_REMOTE_ADAPT_VIDEO jwm-remote host …` | Use the fixed hardware rate |
| NVENC resolution adaptation | `env -u JWM_REMOTE_ADAPT_RESOLUTION jwm-remote host …` | Keep the ordinary capture size |
| Viewer feedback | `env -u JWM_REMOTE_ADAPT_FEEDBACK jwm-remote connect …` | Use the v35 application profile |
| NVENC HEVC 4:4:4 lossless | `env -u JWM_REMOTE_HEVC444_LOSSLESS jwm-remote host …` | Use the original HEVC bitrate control |
| Retained recovery window | `env -u JWM_REMOTE_KEEP_WINDOW jwm-remote connect HOST …` | Open a new window on an eligible retry |
| Automatic retry | `jwm-remote connect HOST --reconnect-attempts 0 …` | Exit on transport loss |

For the `remote-fast-jpeg` build feature, select the previously verified
binary without that feature. Compare the application and transport versions
and build features reported by `jwm-remote doctor` on both endpoints before
starting the session again. Roll back a protocol version with a compatible
pair of binaries and profiles supported by those builds.

[X11 GPU capture and fallback](benchmarks/remote-upgrade-2026-11-20/native-x11-host-smoke.json) ·
[Wayland GPU capture and fallback](benchmarks/remote-upgrade-2026-11-20/native-wayland-gpu-chain-smoke.json) ·
[Wayland reused GPU backing failure](benchmarks/remote-upgrade-2026-11-20/native-wayland-gpu-reused-fence-failure.json) ·
[X11 recovery window checks](benchmarks/remote-upgrade-2026-11-20/x11-viewer-recovery-close.json)

Rust callers can start an independent X11 viewer or a native Wayland viewer
through `jwm::remote::engine::RemoteSession`. A session snapshot carries the
state, presented source catalog, local input state and current timing window.
The controller accepts input requests, release, source selection and
disconnect commands according to the session's capabilities.

### Managed terminal sessions

Launch `jwm-remote session HOST[:PORT]` with piped standard input and output.
It opens its native viewer in view-only mode. On a compatible JWM Wayland
desktop the default is `wayland-desktop`. An explicit X11 display or XEmbed
parent selects X11. In either desktop viewer, `--control` enables
click-to-grab input when the host grants permission. Moving outside the
displayed image or using the viewer release shortcut releases the grab.
With `--viewer-backend wayland --control`, JWM uses the host's one-shot
30-second keyboard and pointer lease for the selected window. The host must
grant scoped Wayland control. `--wayland-scroll` and `--wayland-horizontal-scroll`
request separate host permissions. Managed Wayland control requires the host
helper to acknowledge the confirmed-release input mode in the authenticated hello.
Update the host helper along with the viewer to use this mode.
The standard key path applies unless `--key-file` is supplied.

To enable desktop clipboard sharing, start the host with `--allow-clipboard`.
Pass `--receive-clipboard` on the viewer to receive new remote copies or
`--clipboard` for two-way sharing. Consent applies independently of `--control`.
With `--clipboard`, use `--clipboard-mode` and `--clipboard-direction`
to narrow the request. Either form accepts `--clipboard-file-limit`.
An outgoing grant can share the clipboard already
selected in the viewer's X11 session. When the X11 server reserves the
default function-key chord, `--escape-key Pause` selects Ctrl+Super+Alt+Pause
for clipboard restriction and Ctrl+Super+Pause for input release.
See [clipboard sharing](#clipboard-sharing).

For an X11 application that owns an XEmbed socket, pass its decimal XID as
`--x11-parent-window ID` and select its local server with `--display DISPLAY`.
The socket controls viewport dimensions and must remain alive through viewer
shutdown. An invalid container fails the viewer startup. The managed X11
input-grab rules also apply to an embedded viewer.

For managed X11 or Wayland desktop viewing with clipboard off, enable **Reconnect automatically**
in the terminal panel or pass `--reconnect-attempts 3` on the command line.
The option accepts 0–5 additional attempts and defaults to 0. After an
eligible transport loss and clean teardown, the same viewer window keeps its
geometry and shows the last frame with a disconnected title. While waiting,
the helper clears its active source catalog and timing snapshot. Each retry
reauthenticates and presents the host's default source before publishing a
new catalog. Select a source from that catalog to continue. Disconnect,
closing the viewer or its XEmbed container, and closing the helper's stdin
cancel the retry. See [eligible retry conditions](#recover-deliberately).

For a covered native desktop window, `metrics.presentation_waits` counts
confirmed waits in this reporting interval. Only actual presentations
contribute to `presented_frames` and `acked_frames`. The Wayland viewer
checks that its local compositor is responsive asynchronously, so it can
keep sending heartbeats and process a host disconnect or revocation while
the window is hidden. The reply must arrive before the existing five-second
presentation deadline. Returning to the window cancels the background check.

Standard output emits version 1 JSON Lines with `event` set to `snapshot`
or `command_result`. Snapshots describe the current state, active source
catalog, local grab and latest performance window. The catalog appears after
a source is presented and clears during transitions. A performance window can
span a source change. Match its session ID and latest decoded frame epoch to
the catalog when showing information for the active source. Standard error
carries human-readable diagnostics. Pixels, keyboard events and keys stay
in the viewer and authenticated transport.

For managed X11, `clipboard` carries the currently effective `mode`,
host-relative `direction`, `file_limit_bytes` and optional `transfer`. It is
`null` before negotiation and after the connection closes. `mode` and
`direction` are `null` when negotiation leaves sharing off. The viewer's
clipboard restriction shortcut narrows the reported scope for the session,
including across source changes. A transfer includes `direction`, `kind`,
`bytes_processed` and `total_bytes`. Byte counts and limits are decimal
strings. Upload progress tracks processing credit from the receiver, which
can include bytes discarded during cancellation. The snapshot contains no
copied content or file names.

For scoped Wayland control, `wayland_input` reports `available`, `pending`,
`active`, `releasing`, `released`, or `unavailable`. A successful `release_input`
request stops forwarding immediately. Losing local keyboard or pointer focus,
or deactivating the viewer window, also stops forwarding and revokes the lease.
`released` follows the host's native cleanup confirmation. Viewing and viewer
resize can continue on the same source. Controlling a window again requires a
new session and fresh host authorization.

For a native Wayland host started with `--wayland-select --once
--allow-wayland-control`, the host operator can authorize several windows
by entering comma-separated indices. The snapshot advertises this capability
as `wayland_source_control: true`. Selecting another window while control is
active stops local input and waits for the host's cleanup confirmation before
rebuilding the viewer window. After the new window presents its first frame,
the session is view-only. If that source has an unused grant, choose
**Request Input** and focus both devices on the viewer. Focus the authorized
surface on the host as well. A fresh compositor presentation and another
native lease are required before forwarding starts. Returning to a window
whose grant was already used keeps it view-only.

Use `--allow-wayland-gestures` on the host and `--wayland-gestures` with
`session --viewer-backend wayland --control` for modifier clicks and
in-window dragging. Both peers must confirm the gesture input selector.
Snapshots then carry `wayland_gestures` with `ready_frame` set to the frame
that can start a gesture, or `null` while the gate is closed. For the supported
modifiers, layout changes and native requirements, see
[managed compound gestures](remote-wayland-source.md#compound-gestures-in-managed-sessions).

While the lease is active and the viewer retains focus, a local viewport change
keeps the original host encoding geometry. The viewer discards coordinates and
unfinished clicks from the previous layout. Pointer input resumes after the new
layout has presented a matching proof and the host has marked it ready. The
host can adapt encoding to the new viewport once the managed viewer has
returned to read-only mode.

The confirmed-release mode uses input selector 2 in the existing application
v35 stream capabilities. It requires JPEG and one-shot combined Wayland
control. Existing viewer modes keep input selector 1. The host answers with
the same selector after checking its scoped control permission, and the viewer
requires that answer before it opens the display and requests input authority.

Send one command per stdin line, up to 512 bytes including the newline.
Use a new unsigned 32-bit `request` value to correlate each result.

```json
{"command":"select_source","request":1,"selection":{"session_id":"0123456789abcdef0123456789abcdef","source_epoch":"1","source_id":2}}
{"command":"request_input","request":2,"selection":{"session_id":"0123456789abcdef0123456789abcdef","source_epoch":"2","source_id":2}}
{"command":"release_input","request":3}
{"command":"disconnect","request":4}
```

Copy `session_id` and `source_epoch` from the active catalog. For selection,
use the target's authorized `source_id`. For `request_input`, use the
currently presented source ID and wait for `wayland_input` to be `available`.
Session and epoch fields are strings to preserve their identity in JavaScript
clients. An accepted command was queued. Snapshots report presentation and
input state changes. Closing stdin also disconnects. Forge, Anvil, Ember and
Frost use this interface from their
**Remote Desktop** palette command. In Aether, open the **Remote Desktop**
tab. Each terminal uses its own toolkit for session controls and leaves
presentation to the native JWM viewer.

Aether also has a terminal semantic path for its Rust-owned local PTY. It uses
a stable session ID, acknowledged row deltas and full-snapshot reattachment.
The semantic and desktop viewer transports have independent lifecycles.

### Additional telemetry

The JSON counters `backpressure_skipped` and `damage_skipped` record the
capture attempts skipped under mailbox backpressure and the attempts that
ran the capture path without producing a frame, respectively.
`damage_skipped` includes outcomes from all capture backends, such as a
retained Wayland proof that deferred a readback. Older records may omit
both counters.

`h264_frames` and `hevc444_frames` count successful hardware encodes.
`h264_ms` and `hevc444_ms` cover padding, pixel conversion and encoding on the
video worker. The report weights each stage by the corresponding frame count.
This timing ends before transport and includes packets encoded just before a
source change caused them to be dropped.

Each stage reports its mean and nearest-rank p50/p95/p99 over the **most recent
128 observations per stage in that reporting window**. Means include all
observations; the quantiles are bounded recent samples, not full-session or
full-window percentiles. Empty quantiles are null. Counters and samples reset
between windows. Source/encoded dimensions describe the latest captured frame
in the window (zero dimensions mean no captured frame in that window).

- `capture_ms`: the complete capture call, including readback and resizing.
- `mailbox_age_ms`: capture completion to sender dequeue; excludes capture cost.
- `credit_wait_ms`: sender wait for display credit before taking the mailbox.
- `dirty_scan_ms`: tile planning, including dirty detection/refinement selection.
- `atlas_pack_and_jpeg_ms`: complete encode call, retaining the combined metric
  including wire-header preparation for comparison with older measurements.
- `atlas_pack_ms`: atlas allocation/reuse, tile copying and edge padding.
- `jpeg_ms`: JPEG encoder creation and encoding into the bounded payload writer.
  These two stage samples include only frames carrying an atlas; keepalives
  perform neither stage and do not dilute their means or quantiles.
- `writer_wait_ms`: time before starting the record write, including waiting
  for the shared authenticated-record writer and validating/reserving the frame.
- `socket_write_ms`: record encryption, socket writes and flush after acquiring
  the writer; it is not pure kernel/network time.
- `capture_start_to_ack_ms`: capture **start** through the matching drawn ACK.
  Earlier versions started this timer after capture completed, undercounting
  the end-to-end host pipeline by the capture cost. Historical measurements
  above retain that earlier definition and should not be compared directly.
- `send_to_ack_ms`: publication to the credit ledger through drawn ACK,
  including writer contention, transport, viewer processing and presentation.
  This is application feedback latency, **not network RTT**.

X11 desktop capture adds an `x11_capture` object. Its
`damage_notifications` counter counts received events that match the active
XDamage object and drawable. `forced_refreshes` counts capture attempts
triggered by the XDamage refresh deadline. The `stages` object breaks down
part of the capture call:

- `monitor_geometry_ms` covers the named-monitor RandR validation calls,
  including repeated validation within an attempt.
- `core_readback_ms` starts at the core X11 `GetImage` request and ends at
  its synchronous reply. It covers both X server wait and data transfer.
- `shm_readback_ms` covers the direct MIT-SHM `GetImage` request through
  its reply. The image data is already in the mapped segment at that point.
- On the XRender path, the core or SHM timer measures the scaled pixmap
  readback. It can include time waiting for the preceding XRender work.
  Older builds omitted readback and conversion samples for this path.
- `pixel_conversion_ms` covers layout validation and conversion of the
  direct core or SHM readback to RGB. Older telemetry may omit
  `shm_readback_ms` and samples for SHM conversion.
- `cpu_resize_ms` covers CPU resizing when a frame uses that path.

Each stage sums its measured spans into one observation per capture
attempt. Completed spans can contribute even when the attempt produces
no frame or later fails. `observations` counts all stage observations in
the window. The quantiles still use at most 128 recent observations.
Use separately sampled DPMS power state and compositor frame cadence to
interpret the XDamage counts during display power saving.

Completed-write counts, bytes and both write-stage samples are recorded atomically
in one reporting window. The text `write` average is `writer_wait_ms` plus
`socket_write_ms`, ending at successful flush; it excludes the telemetry update
and subsequent writer-lock release. Older text `write` measurements included that
small accounting/release overhead. Failed or partial writes contribute neither a
completed-write count nor write-stage samples.

The record includes package version and optional compile-time
`JWM_BUILD_COMMIT` (null when not supplied). For reproducible benchmark builds,
set `JWM_BUILD_COMMIT=$(git rev-parse HEAD)` in the build environment and record
whether the checkout is dirty, the backend, driver, monitor topology, refresh
rate, and full benchmark command alongside the output. No hardware performance
improvement is implied by these instrumentation changes.

### Half-drawn frames on NVIDIA

Symptom: the viewer flashes the bare, blurred wallpaper for a frame or a few,
or shows blocky black-and-white noise, most often across the top of the
screen where the clock and status bar redraw every second. The host machine's
own screen shows nothing of the kind.

The host samples the GL-composited desktop after XDamage notifications. On
NVIDIA's proprietary driver, `CopyArea` can capture the compositor after it has
drawn the wallpaper and before it draws the windows. Direct core `GetImage`
can instead pick up black tiles near the top edge.

`NV-GLX` and `NV-CONTROL` are server-wide. On a hybrid laptop, an NVIDIA
offload GPU can register them even when the internal panel uses Intel graphics.
In `--scaling auto`, the host and viewer check the single X11 screen's DRI3
device on Linux when either extension is present. If its kernel driver is
`i915`, `xe` or `amdgpu`, they use the standard XRender path when available.
This avoids two native-size reads and a CPU resize on every scaled frame.
The startup log identifies the detected driver. Multiple X screens, a
missing device or an unknown driver retain the NVIDIA precautions.

With those precautions active, `jwm-remote host --scaling auto` compares
two reads of the granted rectangle. One reads a private pixmap after
`CopyArea`, and the other uses core `GetImage` on the source drawable. The host
uses the frame when their RGB pixels agree. If they differ, the viewer keeps
its last frame and the host retries on the next capture tick. The check also
applies to XDamage region updates and adds a second readback. After one second
of consecutive disagreements, the host sends one direct core frame and then
resumes checking. This lets the stream advance during sustained scene changes.

The pixmap uses MIT-SHM 1.2 for readback when available. If staging fails,
including when the selected area exceeds the 64 MiB pixmap budget, the host
falls back to direct core `GetImage`. `--scaling cpu` selects that direct path
explicitly. Both paths scale on the CPU when needed.

For exact 1/2, 2/3 or 3/4 reductions on both axes, the CPU area filter
processes independent pixel blocks without writing an intermediate image.
The filter preserves the horizontal and vertical rounding of the general
two-pass path. Rounded dimensions and unequal ratios use the general path.
See the [paired CPU measurements](benchmarks/remote-stream-quality/README.md#cpu-area-filter).

On the viewer, `--scaling auto` uses CPU upscaling on NVIDIA screens. Viewer
SHM uploads and the cursor renderer are still available. `--scaling gpu`
selects XRender scaling explicitly.

Software Xvfb regressions check actual core and SHM requests after viewport,
frame-limit, and capture-area changes. Another regression checks top-edge
pixels through encoding, transport, and drawing.

- A black/invalid Composite overlay can be bypassed with
  `--capture-source root`. Root capture is a compatibility fallback and may
  omit compositor-only effects on some X servers.
- `--capture-source overlay` fails instead of falling back, which is useful
  while diagnosing Composite readback.
- “permission denied” for a key is normally fixed with `chmod 600 KEYFILE`;
  symlink key paths are intentionally rejected.
- “connection refused” means the host is not listening on that address/port or
  a firewall blocks it. Check the host's printed listener address first.
- If letters differ between machines, configure matching XKB layouts. Pointer
  and button control are independent of the keyboard layout.

## MVP limits

- One connected controller at a time. A multi-session host authenticates
  a second viewer, reports the busy session and closes that connection.
- One active region, monitor or combined desktop at a time. The viewer
  can switch among at most 32 explicitly granted sources. On both X11 and
  JWM Wayland the host cursor may travel separately or appear in the video.
  The X11 viewer hides its local cursor during ordinary input forwarding
  and active grabs. View-only and released-grab windows keep a local cursor.
- Desktop sessions support JPEG tiles, negotiated hardware video and
  optional clipboard sharing of text, images and files.
- Video uses cumulative display acknowledgements. At most two frames await
  confirmation and the queue keeps only the latest pending frame. A slow
  viewer reduces capture, encoding and network work. When two individual
  video ACKs arrive close together after round trips of at least 200 ms,
  the first replacement goes out immediately even if both ACKs arrived
  before the sender woke. The second targets half a round trip (up to
  250 ms of spacing), with at most 120 ms of extra wait from the second
  ACK. Newer captures can replace it during that wait. On round trips of
  200 ms to 2 s, a cheap capture can refresh the queued frame on the last
  scheduled tick before the expected ACK. This can reduce visible pauses
  at the cost of some peak frame rate. Source and geometry changes, native
  proofs and input repair frames bypass the wait.
- Direct and relayed sessions use encrypted PSK-authenticated transport
  with ephemeral forward secrecy in v3. There is no independent per-device
  identity or automatic key rotation.
- Inter-keystroke timing is visible.
- JWM supports `x11rb`, `xcb` and `wayland-udev` desktop sessions.
  A Wayland host serves one foreground session. Input, clipboard and
  sound require local approval. A lock or layout change ends the share.

`jwm-tool health` prints compact `session_lock` for remote control operators.

### Input responsiveness and fitted-image clicks

Each viewer pass consumes at most 256 queued X11 events before forwarding the
collected input. Continuous motion/Expose traffic therefore cannot indefinitely
postpone that send. Adjacent motion events still coalesce, but key, button,
wheel and ReleaseAll edges keep their order, including across pass boundaries.
When a write stalls, consecutive unsent batches containing just one absolute
pointer position each collapse to the latest point for the same source and
geometry epoch. The input writer allows 30 ms of burst credit, then spaces
a sustained run of lone absolute positions by 6 ms (about 167 Hz).
A pending position stays replaceable until its deadline. Other queued
work wakes the writer and bypasses the wait, preserving input order.
Queue age still refers to the first pending move.
Input is flushed before deferred Expose/resize rendering. If a new frame is
ready, its draw absorbs that repaint instead of first drawing the old frame.
Rendering still runs on the viewer's main thread, so a slow native draw can
still delay the next input pass; no claim of measured end-to-end mouse latency
is made by the offline tests.

Clipboard forwarding also yields to the viewer loop: at most sixteen queued
clipboard records are written per pass. Remaining records stay in FIFO
order for the next pass. The worker wakes the loop when it queues data
or control records. Worker closure is still reported once preceding
records have been written,
potentially on a later pass. On the host, each clipboard record takes the
shared writer for exactly one record, so a frame can always go out between two
chunks of a large copy.

These are work-count bounds, not hard response-time bounds: sixteen records
can still total 2 MiB, and an individual socket write or native draw can
block. Copied files are read and written only by the clipboard worker, never
by the viewer loop or the host's input thread.

Letterbox bars preserve aspect ratio and are not remote desktop content.
Clicks there neither grab nor send a remote button press. A button pressed
inside the image is still released if its drag ends outside, with the pointer
clamped to the source edge; releasing an unforwarded click does not invent a
remote release. ReleaseAll clears both key and button tracking. Pointer events
are converted using the window geometry current at that event, before any
later resize or deferred rendering can reinterpret them.

When adaptive JPEG quality has recovered, unchanged tiles previously sent at
lower quality are re-encoded at the **current** quality. The two-second capture
heartbeat supplies quality repairs without adding another readback producer.
A static batch repairs at most 4,096 tiles (1,048,576 pixels / 3 MiB RGB atlas
input at the default tile size); a batch containing ordinary pixel changes
repairs at most 256 additional tiles. Both use the existing two-frame ACK credit
and authenticated writer deadline. A 2560×1600 static canvas needs four such
batches (about eight seconds under ideal capture/ACK timing) to clear one pass
of debt to the current quality. This is a scheduling bound, not a LAN benchmark;
encoding, slow ACKs and writes can extend it.

The repair cursor advances only after successful record write and flush.
Ordinary damage and repairs share one raster-ordered atlas without duplicates.
Local changes such as a blinking caret no longer reset the repair clock or
prevent unchanged text tiles from being visited. Quality-only refreshes never
downgrade sharper tiles; resizing/reconnecting establishes a fresh keyframe.
After debt is cleared the sender returns to unchanged suppression and
four-second keepalives. Input event draining remains bounded to 256 X11 events
per pass, so encoding/render work cannot indefinitely postpone input edges.

The adaptive controller still requires at least four healthy same-epoch ACKs,
a three-second observation span, low send-to-ACK RTT and no remaining pressure
before increasing quality by one point. Its sample target now follows measured
ACK cadence (bounded to 4–24). Fast bursts retain the 24-sample requirement.
Four healthy four-second keepalives can recover a point in about 16 seconds.
Epoch changes reset that history. Sustained congestion can accelerate
quality reduction as described above. These are controller scheduling bounds.
Actual latency, text clarity and bandwidth still require separate acceptance
evidence.

## Remote Control Hub

Choose [**Share with phone…**](#share-from-the-desktop) to pair a browser.
See [Multiple displays](#multiple-displays-over-a-relay) to share or switch screens.

On JWM X11 and Wayland, press **Super+R** to open **Remote Control**. JWM keeps
existing bindings and chord leaders, including shortcuts to a particular
viewer or to the hub. You can also use the launcher (**Alt+R**), the Shell
Hub (**Alt+F10**, then **R**) or run `jwm-remote pick`.

The built-in shortcut and Shell Hub prefer a personal installation when the
first `jwm-remote` on JWM's PATH is `$HOME/.local/bin/jwm-remote`. Otherwise
they keep the bundled helper preference. With an older shell, launch the
**Remote Control** application from **Alt+R** to use the standalone package.

**Saved** holds your connections. **Recent** shows other destinations from
history. **Tools** includes setup, transfer and display settings when available.
Use **Tab** or **Shift+Tab** to change lists. Typing searches all three lists.
**Esc** clears a search, then closes the hub. **Ctrl+U** clears search or a
non-secret text field.

Press **F1** for the quick guide. Search words can appear in any order.
Press **F5** to [check relay status](#check-status), then try
`studio is:ready` or `is:busy` for idle and occupied hosts on newer relays.
`is:online` includes both and any hosts registered on older relays. Use
`is:offline` for free relay IDs or `is:unknown` for entries
without a verified result, including LAN and SSH. The equivalent filters
include `状态：就绪`, `状态：忙碌`, `状态：在线`, `状态：离线` and `状态：未知`.
After **F5**, wider windows show clickable status counts. **Ready** and
**Busy** count subsets of **Online**. Click a count to filter, another to
switch, or the same count to remove that filter. Other search words stay
in place. Filtering sends no new network requests.
If a status update removes the highlighted computer,
choose another row before connecting.

Add a connection method or list to narrow a search. For example,
`in:saved via:relay is:online` lists saved, online relay computers.
Use `via:lan`, `via:ssh` or `via:relay` for direct, SSH or relay routes.
Use `in:saved`, `in:recent` or `in:tools` for the three lists. Chinese
forms include `方式：中继`, `方式：局域网`, `方式：SSH`, `分组：已保存`,
`分组：最近` and `分组：工具`. The route comes from the connection
settings even if the display name mentions another method.

| Action | How to use it |
| --- | --- |
| Connect | Press **Enter**, click **Connect** or double-click a computer. On failure, choose **Retry** to repeat the same request or **Back** to return to the list. |
| View once | **Ctrl+Enter** or **View only** disables input, input grabs and clipboard sharing for this session. Saved permissions stay unchanged. |
| Manage | **F2** or **Options** checks one connection, shows details, renames the entry or removes it from Saved. Removal leaves keys, history and the host intact. |
| Add | **Ctrl+N** opens connection setup. |
| Set up a computer | **Ctrl+J** creates or imports an invitation, manages sharing and moves connections. |
| Phone | **Ctrl+P** opens phone sharing, paired devices and the HTTPS test. |
| Move computers | Use [Back up and Restore](#move-to-another-controller) with **Ctrl+B** and **Ctrl+R**. |

When the controller already has a default relay and per-device keys,
**Add** lists unsaved local IDs under **My relay**. Choose an ID, check the
suggested name and press **Enter**. You can also enter just the ID under
**Internet relay**. This uses the local relay key and the matching
`remote/hosts/ID.key`. A bare ID cannot recover a missing key. Restore a
trusted backup on a new controller.

For a custom relay, enter `ID@HOST[:PORT]` and the absolute paths to the
relay and desktop key files. Leave the desktop key field blank to use the
default desktop key. For LAN, the host must already be listening and you
need its shared key. SSH accepts a login or alias.

For X11 connections configured to grab input, click the remote image to take
control when the host allows it. Move out of the image to return input to your
local desktop, then click the image again to resume. A small excursion takes
500 ms to release. Moving 24 pixels beyond the image releases immediately
once any drag has ended. **Ctrl+Super+F12** releases immediately with the
default shortcut.

On the **Remote Control** panel, click the arrows in a computer’s **Image
quality** column or highlight the computer and press **Left/Right**. Each step
updates the displayed preset. Saved connections remember it immediately.
Recently seen computers use the displayed choice for this launch. Press
**Enter** to connect. Reconnect an existing session to use a new setting.
**Image quality…** also edits saved connections. Manual connections start on
High. Local device IDs and existing profiles without a preset start on Auto.

| Image quality | Requested stream size | SSH hardware video target | SSH adaptive JPEG quality |
| --- | --- | --- | --- |
| Auto | Fit the viewer window | Saved settings | Saved settings |
| Economy | Up to 1280 × 720 | 3.8 Mbit/s | 40–72 |
| Balanced | Up to 1920 × 1080 | 8 Mbit/s | 55–85 |
| High | Up to 2560 × 1440 | 14 Mbit/s | 72–93 |
| Native | Source resolution | 20 Mbit/s | 82–97 |

Fixed presets keep their stream size when the viewer window changes. All
sizes preserve the source aspect ratio and respect host width and frame
limits. LAN and relayed hosts control their own encoder settings. For SSH, selecting a
preset supersedes saved low-bandwidth and JPEG-quality settings for that
session. Switching back to Auto restores them. The same presets are available
with `--quality auto|economy|balanced|high|native` on `connect` and `ssh`.

The Hub launches the viewer directly. If OpenSSH asks for a host key decision,
password or key passphrase, JWM shows a temporary graphical prompt. Review the
host fingerprint before accepting an unfamiliar key. OpenSSH applies its usual
host key policy and uses your existing SSH configuration and agent.

### Check status

The list opens immediately and checks known TCP endpoints in the background,
without loading keys or changing row order. **Relay reachable** describes
the server. **Check status** (**F5**) repeats the TCP checks and uses each
saved relay access key to check the corresponding ID. Like `doctor --relay`,
it makes a read-only query on updated relays. Older relays require a brief
registration of an unused ID. Neither method opens a desktop or consumes a
waiting host. Results expire after one minute. Press **F5** to refresh.

- **Ready** means a host is waiting. **Busy** means a viewer has taken the
  slot. Older relays report **Online** for either state.
  A latency shown for a relay measures the TCP connection to
  the server. Desktop authentication happens when you connect.
- **Offline** means the ID was free. **Unverified** means the check was
  inconclusive. **Check relay key** indicates a key or authentication problem.
- LAN, SSH and unsaved destinations get TCP checks only. Proxy or dynamic
  SSH configurations may remain unchecked. `jwm-remote pick --list` also
  performs only TCP checks. Use `jwm-remote pick --list --check-status`
  to request authenticated relay status from a terminal.

### Older X11 installations

If your version of JWM lacks the default shortcut, add this binding to
`config_x11.toml` when **Super+R** is free, then run
`jwm-tool msg reload_config`. Use a different key if you already assigned it.

```toml
[[keybindings.keys]]
modifier = ["Mod4"]
key = "r"
function = "spawn"
argument = ["jwm-remote", "--notify", "pick"]
```

### Connection history

Successful outgoing sessions move their target to the top after the viewer
presents a frame. A running JWM host remembers the source IP of incoming
authenticated sessions after their first frame acknowledgement. The picker
offers LAN and SSH for those IPs, which can be addresses translated by the
network. Loopback sessions, relays and TCP probes do not add incoming candidates.
Outgoing relay history records the routing ID and server address together.
History is private under `$XDG_STATE_HOME/jwm/remote-peers` (default
`~/.local/state/jwm/remote-peers`). Existing saved profiles are also shown.

## Saved connection profiles

Profiles save connection settings, not a running session. Nothing reconnects at
startup. Create a dedicated private directory first (use `$XDG_CONFIG_HOME/jwm`
instead of `$HOME/.config/jwm` when configured):

```sh
jwm-remote profile init
jwm-remote profile save office -- ssh user@office --monitor DP-0 --view-only
jwm-remote profile save lan -- connect 192.0.2.10 --key-file /absolute/private/remote.key --view-only
jwm-remote profile save home -- connect --relay home@relay.example.org --relay-key-file /absolute/private/relay.key --key-file /absolute/private/desktop.key --view-only
jwm-remote profile list
jwm-remote profile show office
jwm-remote profile run office
jwm-remote profile remove office
```

`profile --directory /absolute/private/directory ...` selects a different existing
directory. Saving never connects, reads a key, starts a host, or changes existing
permissions. Replacing a name needs `profile save NAME --replace -- ssh ...`.
`show` prints the complete settings so input/clipboard permissions can be reviewed
before `run`. The saved `connect`/`ssh` defaults match those commands: input is
permitted unless `--view-only` is present. Clipboard is off unless
`--receive-clipboard` or `--clipboard` was explicitly saved. Use `--view-only` when saving a viewing-only profile.

Saved direct, relayed X11 and SSH profiles use automatic codec selection. An SSH profile
can opt into `--low-bandwidth`. The `--jpeg`
override is for a single `connect` or `ssh` command. Saving a profile with
`--jpeg` is rejected.

Supported settings include the address/SSH alias, the remote SSH desktop
(`--wayland-desktop` or X11 by default), monitor selection for SSH,
local display, input mode, grab-release keysym, clipboard consent and file limit.
Save `--viewer-backend x11` or `--viewer-backend wayland-desktop` to pin a
local desktop viewer. If omitted, the viewer follows the current desktop each
time the profile runs. Existing profiles without a preference use the same
automatic selection. A portable relay backup omits this local preference.
Wayland socket names, scoped window leases and reconnect requests cannot be saved.
SSH also accepts `--fps`, `--jpeg-quality`, and `--max-width`, with the same ranges
as the host command, and persists these host quality settings. For example:

```sh
jwm-remote profile save office --replace -- ssh user@office --monitor DP-0 --fps 24 --jpeg-quality 70 --max-width 1280 --clipboard --clipboard-file-limit 512M
jwm-remote profile run office --view-only --no-clipboard
```

Run-time profile overrides can only reduce permissions. Direct and relayed viewers can select only displays already shared by the host.
They cannot edit the running host’s capture policy or encoder settings. Profiles can reapply an
explicitly saved startup size and best-effort position; they do not reconnect
automatically. Extra source grants are not
stored: saving an SSH command with any `--share-monitor`, `--share-region`, or
`--share-root` flag fails rather than silently dropping it. Use `ssh` directly
for a session with extra grants. Existing profiles retain their original scope.
To request and explicitly save a local viewer client size:

```sh
jwm-remote connect desk --window-size 1280x720 --view-only
jwm-remote profile save office --replace -- ssh user@office --view-only --window-size 1280x720
jwm-remote profile run office
```

`--window-size WIDTHxHEIGHT` accepts ASCII decimal dimensions from 1 through
8192, with at most 16,777,216 pixels. This requests the local client area, not
window borders or source geometry. The window manager may tile or resize the
window differently; its actual size is then reported normally. Explicit sizes
are centered using the existing placement policy and are not reduced to fit a
smaller monitor. Without this option, the existing centered, aspect-preserving
90%-monitor fit remains unchanged.

The requested size also supplies the initial viewport before the first capture.
It remains independent of decoded-frame safety budgets: those limits still cap
video allocation and never enlarge to accommodate a requested window. The
viewer can scale or letterbox a smaller decoded frame into the requested area.
SSH uses the size only in its local viewer, never in the remote host command.
Only an explicit `profile save` stores the supplied size. No desktop geometry is
observed for persistence, and no last-selected source, extra grant, credential,
or clipboard-transfer state is saved. Old profiles without a size keep the
original default. Parsing, profile round trips and startup selection have
deterministic tests; actual window-manager placement and presentation have not
been live-X11 validated in this checkout.

An optional `--window-position X,Y` requests the local client area's root-relative
origin, using signed ASCII decimal coordinates from -32768 through 32767. For
example:

```sh
jwm-remote profile save office --replace -- ssh user@office --view-only --window-size 1280x720 --window-position 100,80
```

The saved position is advisory. Before mapping, the viewer checks current RandR
monitor rectangles clipped to the root screen. It applies the position only if
the entire client rectangle fits on the monitor containing that origin. An
origin in a monitor gap or outside the current layout, a partially off-screen
client rectangle, or unavailable monitor information produces one terminal
warning and uses local fallback placement. A requested origin on a known monitor
selects that monitor even when the rectangle must be centered instead. Otherwise
normal pointer/primary selection is preferred. An explicit oversized size is
not reduced; fallback keeps its origin visible. This does not guarantee visible
window decorations or prevent the WM from moving or tiling the window afterward.

With position alone, the initial viewport and automatic sizing use the selected
monitor rather than the pointer's monitor. Explicit size still controls the
initial viewport independently. Monitor layout is checked again when the window
is created. Only an accepted position receives a user-position WM hint; fallback
does not force a saved position. No-position behavior and the existing size-only
behavior remain unchanged. Position is saved only by explicit `profile save`,
never observed or updated when the user moves a window. It is never sent to the
SSH host. [Remembered displays](#multiple-displays-over-a-relay) live outside the profile.
A profile never restores a running session.

The version-1 JSON schema rejects unknown fields and missing permission booleans.
Names are 1–64 ASCII letters, digits, hyphens or underscores. The dedicated directory
has a maximum of 128 profiles (256 total entries including crash leftovers), each
profile at most 16 KiB. Writes use a mode-0600
temporary file, sync and atomic rename under a directory lock. Existing directories
must be owned by the current user with no group/other permissions; files must be
owned, private regular files with one link. Symbolic links in the directory path
or profile filenames are rejected. The Linux implementation uses pinned directory
descriptors through `/proc/self/fd` and requires procfs. Busy stores fail rather
than wait indefinitely. No chmod or permission repair happens implicitly.

Key paths must be absolute; key contents, passwords, arbitrary SSH options and
remote executable commands cannot be stored. Use a trusted SSH config alias for
advanced SSH configuration. A saved profile is local configuration, not an import
format for untrusted third parties. A crash before atomic rename can leave a
`.write-*` temporary file: bounded, private, owned regular files with the exact
temporary filename format are ignored under the directory lock, not deleted.
Other unexpected or unsafe entries fail closed. `profile init` explicitly creates
missing directories privately and never changes existing directory permissions.

### Explicit discrete Wayland scroll (v18)

Version 18 extended the stream profile to 29 bytes; v19 adds the video-only
copy selector for a total of 30 bytes. Byte 28 remains a strict boolean scroll capability,
independent of byte 27's pointer permission. It must be false unless pointer is
also true. Both `host --allow-wayland-pointer --allow-wayland-scroll` and
`connect --wayland-pointer --wayland-scroll` are required. A missing or unsolicited
scroll grant terminates negotiation, with no fallback to older peers or a native
v1 lease. Native manager v2 creates an explicitly scroll-enabled lease; the old
lease request remains motion/click only. Action kinds 2 and 3 are one up/down
notch respectively, keeping the 45-byte scoped action format. Each consumes a
fresh presented frame; waiting/held-click wheel input is discarded, never queued.
No horizontal/smooth scroll, drag, new input permission, or lease extension is added.

### Experimental vertical scroll-copy codec (v19)

`jwm-remote host --scroll-copy` explicitly enables a CPU tile-codec optimization.
It is off by default and is not saved in profiles or implicitly enabled by SSH.
For direct viewers, `jwm-remote connect HOST --jpeg` advertises support for
copy deltas in the JPEG stream profile.
The flag grants **no input permission**: `--allow-wayland-scroll` remains a
separate, explicitly authorized single-notch input capability.

Application v19 introduced scroll-copy negotiation. Use matching application
versions on both endpoints. Codec support is negotiated separately from
keyboard, pointer, clipboard and scroll permissions.

A candidate copies a full-width vertical overlap by an integral displacement
of ±1 through ±64 encoded-image pixels, strictly less than the encoded image
height. This does not move the source window or change input coordinates. The encoder
requires at least half the image to overlap and an exact match of every raw RGB
pixel in that overlap. Newly exposed pixels are sent through the existing tile
path. Partial-column scrolling, fixed toolbars, unrelated changes and unsafe
size changes do not qualify for that copy; ordinary tile encoding remains the
fallback. Copy records bind to the exact previous decoded sequence and current
source/geometry scope; stale, missing or cross-scope bases must not be applied.

The detector ranks candidate displacements using sampled full-width RGB rows,
then verifies each row in the selected overlap before encoding the copy.
With `--stats-json`, `scroll_copy_frames` counts successfully flushed copy
frames in a host reporting window. `last_sent_frame.scroll_copy_dy` gives
the signed encoded row displacement when the last frame carried a copy.

Copied pixels are the existing decoded pixels, not re-quantized JPEG. This does
not guarantee lower image error than a fresh JPEG update. The experiment is
software-only; no GPU acceleration, physical presentation latency, network
latency or general bandwidth improvement is promised. Bounded offline A/B
measurements compare the same deterministic RGB frames and JPEG quality.

### Explicit native Wayland viewer keyboard mode

With a `remote-wayland` build, use `connect HOST --viewer-backend wayland`
and choose exactly one [scoped viewer mode](remote-wayland-viewer.md#deliberately-narrow-permissions).
The viewer prepares its local window before connecting. Both endpoints need
the same private session key. Each input mode requires separate host consent.

| Viewer option | Host option alongside `--wayland-select --once` |
| --- | --- |
| `--view-only` | No input permission |
| `--wayland-keyboard` | `--allow-wayland-keyboard` |
| `--wayland-pointer` | `--allow-wayland-pointer` |
| `--wayland-control` | `--allow-wayland-control` |
| `--wayland-text-stdin` | `--allow-wayland-text` |
| `--wayland-popup-pointer` | `--allow-wayland-popup-pointer` |

Keyboard admission retains full keymap compatibility and the exact selected
surface/receiver identity. It lasts at most 30 seconds without renewal and is
revoked on the existing focus, local takeover, lock and lifecycle boundaries.
The scoped viewer excludes clipboard, grabs, source resize/follow, automatic
reconnect and saved-profile authorization. For desktop access, see
[Wayland desktop sharing](#wayland-desktop-sharing).
`--viewer-wayland-display` names a native socket; there is no X11 fallback.
See [native Wayland source safety](remote-wayland-source.md) for limits and
commands. This does not change the network protocol or imply physical-display,
two-computer or latency acceptance.

While scoped keyboard authorization is waiting for the host grant, do not type
into the viewer. Any actual key edge during that interval, even a balanced
press/release pair, cancels the attempt and terminates the session rather than
being silently dropped and later granting control. This safety rule applies to
both the X11 and native Wayland scoped-keyboard viewers.

In the native Wayland keyboard viewer, local keyboard focus loss is fail-closed:
the session terminates rather than reusing the lease after focus returns. Start
a new explicitly authorized session to regain control.

Native pointer mode observes a new local left-button press followed by its release
before emitting an atomic click. An unmatched release cancels the candidate; it
never synthesizes a press. Wayland enter events do not report an initial held-button
snapshot, so this is not proof that all buttons were initially released. Non-left
buttons, unsupported axis events or leaving the viewer surface permanently revoke the pointer
lease, while video may continue read-only. Returning does not automatically
regrant input. Unlike native keyboard focus loss, this need not close the session. There is no
drag or button chord support. Optional native scrolling requires both viewer
`--wayland-scroll` and host `--allow-wayland-scroll` in addition to pointer consent.
Only protocol-v5–7 Wheel-source vertical axis_discrete ±1, with a matching finite
nonzero axis and a complete frame, is accepted. No v8 value120, smooth/finger or
horizontal scrolling, multi-notch batches or mixed button/axis input is enabled.
Waiting scroll is discarded, not queued for a later Ready. Every motion/click still needs the matching
fresh, genuinely presented frame and host Ready ticket; the 30-second lease is
not renewed. Default read-only viewing does not bind input devices.


### Explicit native pointer-only plus static lossless (application v27)

This combination was introduced in v27; both peers must now use the same current application version. A host may explicitly combine
`--wayland-select --once --allow-wayland-pointer --allow-static-lossless`, and
the viewer must separately request
`connect HOST --viewer-backend wayland --wayland-pointer --static-lossless`.
Do not add `--view-only`. This default-off combination permits only the existing
motion/atomic-left-click lease, not keyboard, unified control, scroll, text,
clipboard, grab, popup capture or resize-follow. It grants no new input actions.

Repair cannot generate authorization: another actionable scope requires a new
native proof and actual presentation acknowledgment. The original 30-second
lease is not renewed. Candidate `9b3105` passed general, Wayland and X11 CI,
including all seven new module tests; all four baseline mainline workflows
subsequently passed. This does not validate the separate natural-expiry-to-read-only
candidate, whose new tests have not yet run. The owned software-GL 800×600 test reached full-frame exactness
in eight batches, then performed an actual click. This does not imply physical
hardware acceptance or common-desktop full-frame convergence: 1080p needs at
least 32 batches and 64 seconds in the ideal budget, longer than the lease.
See [pointer plus lossless boundaries and evidence](remote-pointer-lossless-preparation.md)
for observed times, permission restrictions and the unchanged cooldown limits.

## Seamless input handoff

For click or hover control in X11 and native Wayland desktop viewers, see
[Seamless input](remote-seamless-input.md). Both use the same 500 ms dwell
and 24-pixel release threshold at an image edge inside the viewer.
The same guide documents the separate experimental JWM udev Wayland mode,
`--wayland-seamless-input`, with explicit host permission and a nonrenewable
30-second default budget. The client may explicitly request 30..=300 seconds
with `--wayland-control-duration`; the host independently sets its ceiling with
`--max-wayland-control-duration`. Requests above the ceiling are refused, not
silently shortened; pauses consume the original budget. Both helpers require
application protocol v35. Default duration retains source control v4/local
handoff v2 compatibility, while longer budgets require v5/v3 respectively.
It is not support for arbitrary Wayland compositors or evidence of physical
hardware acceptance. Read its escape, Super-key, cross-monitor, earlier-failure
and validation limits before enabling it.
