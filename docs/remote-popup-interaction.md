# Isolated popup interaction foundation

The current candidate connects the native isolated-seat foundation to an
explicit, experimental `jwm-remote` popup-pointer mode. It is not a portal
permission prompt or a claim of general GTK/Qt menu compatibility. Existing
read-only `--wayland-popups` capture remains read-only. The existing keyboard,
pointer and unified-control modes retain their single-surface restrictions.

## Explicit network use (application protocol v35)

Upgrade both endpoints together: application protocol v35 requires an exact
match and rejects older peers rather than falling back to ordinary input.
Transport v3 is unchanged; the host compositor must provide the native popup
protocol v2 capability. Both helpers need native Wayland support.

At startup JWM checks dynamic global creation and removal on a private Wayland
display. The popup input manager is available only when the active runtime
filters both events. Upstream libwayland 1.20 broadcasts newly created globals
without consulting the filter. Upstream 1.21 applies the filter to the
broadcast. On an unsupported runtime the compositor reports the unavailable
capability before any popup seat can be created. [Wayland 1.20 server source](https://github.com/wayland-mirror/wayland/blob/1.20.0/src/wayland-server.c#L1149-L1188) · [Wayland 1.21 server source](https://github.com/wayland-mirror/wayland/blob/1.21.0/src/wayland-server.c#L1156-L1195)

When you run `host --wayland-select --allow-wayland-popup-pointer`, the host
checks for the version 2 manager before listing windows or asking for an
index. If it reports `native interactive popup v2 unavailable`, check the
host's JWM version and the Wayland server library loaded by its compositor.
After updating either, start a new JWM session. This check creates no lease.
Lease creation still requires explicit agreement from both peers.

Application v35 retains the v34 popup terminal-delivery and orderly-close
contracts described below; it adds duration negotiation only for separately
opted-in resumable combined control. **Popup leases remain nonrenewable and
limited to 30 seconds.** Neither duration CLI flag applies to popup mode.
Versioned candidate/verification sections below describe their historical
protocol stages, not permission to connect an older helper to a v35 peer.

Using an existing private pre-shared key securely installed on both endpoints,
run on the host's JWM Wayland session:

```sh
jwm-remote host --wayland-select --once --max-width 0 \
  --allow-wayland-popup-pointer --key-file "$HOME/.config/jwm/remote.key"
```

Select the intended live root locally. On the viewer, connect through the
loopback listener (or an explicitly arranged tunnel):

```sh
jwm-remote connect 127.0.0.1:48221 --viewer-backend wayland \
  --wayland-popup-pointer --key-file "$HOME/.config/jwm/remote.key"
```

The key-file paths are examples, not key-generation instructions. For an
explicit trusted-LAN connection, the host also needs `--allow-lan --listen
HOST_IP:48221`, and the viewer must use that address. This does not replace
protecting the key or obtaining both endpoint permissions.

Both popup-pointer flags default off and are required. Do not add `--view-only`
or the older single-surface pointer flag. This mode cannot be combined with
keyboard, unified control, text commit, either scroll axis, clipboard, PNG
repair, scroll-copy, source resize/follow, read-only popup derivation, input
grab or automatic reconnect. It is not saved as profile authorization or
implicitly enabled by the SSH helper. The root canvas stays unscaled: nonzero
host `--max-width` is rejected, and negotiated frame limits must admit the
actual canvas rather than silently resizing it.

## Network proof and lifetime boundaries

The viewer configures its local Wayland window before dialing. If this fails,
the one-shot host has received no connection from this attempt. You can
correct the local display and try again while the host is still waiting.
The prepared window has no image or input binding. Reusing it after
negotiation keeps local window setup outside the first proof's freshness
budget. On JWM Wayland udev the native pointer viewer skips its opening
animation. A click still requires mutual permission and real presentation.

One native lease is created after explicit negotiation and retains its original
30-second deadline. Successful captures, ACKs, arm completion, clicks and idle
refreshes do not renew it. Each proof has a separate one-second freshness bound
measured from the actual capture request. Missing presentation ACKs expire the
proof and end the session; a successful socket write alone cannot arm input.

After arming, the host can wake for a queued frame acknowledgement, click
or revocation while it waits for activity on the current proof. The wake
only prompts a queue check. The same freshness, presentation and input
checks apply to each request.

The host sends a bounded family-metadata frame, commits it only after the full
record flush, and requires the exact sequence ACK produced after actual viewer
presentation. Arming consumes that first proof. A new capture and actual
presentation are required before a user click, and every accepted click consumes
its proof again. Old, future, duplicate or mismatched ACKs cannot grant input.

After accepting a root click, the host immediately reports acceptance. It
schedules the next capture at least 100 ms after completion, respecting
slower frame rates. This gives the application time to map its menu before
a capture would straddle the first popup commit. The host keeps processing
native events. Input must wait for a new, presented proof. The original
lease still expires on schedule. A change during capture can still end
the session.

On a fast link the host schedules idle refresh at 500 ms of capture age.
When capture and presentation take longer, the host aims to leave 400 ms
after flushing Ready, scheduling refresh by 750 ms of capture age even on
slow links. This leaves time for a click to reach the host and compositor
before the original one-second cutoff. Ready can still be brief, especially
with a late ACK. The host flushes Waiting before retiring the proof and
capturing its replacement. Only a click for the exact Ready proof
retired by this active refresh may receive `RejectedStale`: an explicit
zero-delivery result, never an acceptance or automatic retry. The next command
sequence and legal coordinates must match, and that proof must not have been
dispatched. Unknown proofs, repeats, other retirement causes and uncertain
native outcomes still terminate the session.

On this narrow rejection the host discards any current replacement proof,
flushes the rejection first, and captures again strictly after dequeuing the
rejected click. That new frame still needs successful flush and actual viewer
presentation before input resumes. A single exact ACK for an already-sent,
unacknowledged replacement that was discarded can be drained without granting
input; it cannot renew a deadline or revive the discarded frame. Network
processed-command numbering is separate from native accepted-action numbering.
The viewer does not replay the old click and requires a new complete press and
release after the replacement is Ready. Revocation, local takeover, lock, source
loss and original expiry terminate authority without reconnect or regrant.

Read the viewer title before making another selection.

- `Release left button` means the held press can no longer complete a click.
  Press and release within 250 ms on the same presented frame. The viewer
  updates this hint even while the pointer and image are stationary.
- `Waiting for click result` means the viewer sent a command and still needs
  its exact receipt. A new frame alone cannot settle that command.
- `Last click not delivered` means the viewer discarded a local gesture or
  the host explicitly rejected the exact click without dispatch. Wait for
  `Ready (one click)` and check the current target before clicking again.
  Closing the connection or losing a receipt does not produce this hint.

## Explicit close acknowledgement (introduced in v33)

An orderly viewer close sends the existing authenticated Revoke with its exact
20-byte binding. The host sends `WaylandPopupRevokeAck` carrying that same
binding only after native authority has been retired and a native synchronization
has confirmed the cleanup. Merely queueing or flushing Revoke is not proof of
that cleanup, and EOF is not a successful acknowledgement.

The viewer's close wait is bounded by two seconds intersected with the original
lease deadline. It accepts only the matching acknowledgement within that bound;
late, unsolicited or mismatched replies do not certify closure. No ACK renews
the lease, restores input, or permits automatic reconnect. The v34 session
retains this v33 close contract, also preserved by current v35. Both endpoints
must now use v35 rather than falling back to older close behavior. This close receipt is not an
application-action completion receipt.

## Terminal delivery receipt (introduced in v34)

A real menu may hide or destroy its popup immediately after selection. If the
adapter verifies the exact native Accepted event and subsequent revocation for
the pending click, the host can send one `DeliveredTerminal` receipt with zero
remaining authority. It replaces, rather than follows, ordinary Accepted.
The receipt is tied to the exact pending frame and network command; it is not
inferred from a socket close, application callback or generic native failure.

The toolkit runs on a separate Wayland connection. Its menu can close just
after the host's display sync completes. For an accepted click inside the
menu, the host processes native events for up to 125 ms from acceptance.
It stops as soon as the revocation arrives. It shortens or skips this
wait to reserve the last 32 ms before the original deadline for completion.
Only an accepted click in a mapped popup incurs this wait. An open menu
still gets ordinary Accepted. A later revocation cannot retroactively
create a terminal receipt.

This means native input delivery was confirmed, not that the application saved
or completed an operation. The viewer clears pending input and ends the session;
the host never captures a replacement, publishes Ready or regrants input after
this receipt. Revocation without verified acceptance, uncertain dispatch,
identity mismatch and expired deadlines still fail closed. The original
30-second lease and operation deadlines are unchanged. Both peers must upgrade
to current v35, which preserves the v34 terminal state and exact orderly-close
acknowledgement described above. Older network peers are not silently accepted.

## Current network verification status

The authenticated popup tests cover an exact pending click followed by
revocation, revocation without acceptance, mismatched receipts and the
absence of a further grant after terminal delivery. In an isolated pair of
virtual KMS desktops, the Qt 6.4.2 test window opened a menu and activated
the selected action once. On the confirmed terminal path the one-shot host
exited with status 0. The viewer exited with status 1 and reported
`popup click delivered to native recipient; authority revoked; application completion unconfirmed`.
The activation count came from the test application itself. Check the
application before repeating a command when the session ends.

Slow presentation can still expire the first proof or interrupt a click
during refresh. Both occurred in the virtual desktop runs. Wait for
`Popup pointer: Ready (one click)` and press and release on the same
presented frame. A refresh never replays a press onto another frame.
Neither a missing receipt nor a disconnected viewer proves zero delivery.

All presentation evidence is from owned software-GL test environments, not
physical display hardware, two-machine latency or arbitrary toolkit acceptance.
GTK3 dynamic isolated-seat operation is not established as compatible; an app
that does not use the authorized seat/serial must fail closed without a local
seat fallback. The native foundation and its earlier validation history are
outlined below.

## Intended authority

A separate explicit lease binds one selected root instance and its application
client. Its pointer-only seat is visible only to that application. It must not
change the local seat's focus, pointer position, buttons, grabs, keyboard,
selection or cursor. Failure to bind the separate seat has no main-seat fallback.

The initial scope is the fixed root canvas and at most one direct child popup.
Once the child exists, root-area actions and outside-click dismissal are not
supported; the child must have completed its dedicated grab and initial mapping.
Nested or sibling popups, another root or client, unsupported transforms,
ambiguous hit regions and out-of-canvas targets must fail closed. No keyboard,
scroll, drag, independent button edges, resize, PNG repair or automatic renewal
is included. The original 30-second lease budget starts at creation.

Root clicks may create only a dedicated, one-use popup-grab capability. Such a
serial must never be an ordinary implicit-grab serial authorizing window move,
resize or drag-and-drop. A popup must request its dedicated grab before first
mapping. A captured frame does not grant permission to add a different popup.

## Capture and input proof

An interactive family source is separate from existing read-only derived
sources. Every usable frame must freeze the root, optional direct child,
geometry, mapping, input region, stacking and family generation that produced
its pixels. Renderer completion and input consumption revalidate that evidence.
An old layout or a destroy/recreate cycle cannot revive an earlier proof.

Input is checked in root-canvas coordinates and delivered only to the exact
surface and receiver set authorized by that proof. Changing or newly registering
receivers invalidates the old authority. Each action consumes a fresh frame;
arming or acting never extends the lease.

The native capture protocol proves captured pixels and native dispatch. Actual
viewer presentation remains an obligation of the trusted host. The v34 network
path adds the exact viewer-presentation ACK gate described above; native capture
`ready` by itself must still not be described as actual viewer presentation.

## Original native verification scope (historical)

At the first native candidate, implementation and independent static review
were complete while real CI validation was pending. Fifteen native protocol
tests and two pure lease tests were compiled as part of that candidate. Native tests include a
real root click, direct popup creation and pre-map grab using the emitted
serial, captured popup pixels, exact popup-local click delivery, unchanged local
seat state, and zero input to other clients. Negative coverage must reject old
frames, unsupported actions, wrong parents/owners, nested families, serial
replay, generic move/resize/drag use, lifecycle ABA and late input after revoke. Additional tests cover both directions of exclusion
with older input leases, stale or foreign export requests, and an owner
requesting a second capture source. A real timer test waits for the original
30-second expiry and checks private-seat retirement without submitting input.

All real Wayland and software-GL tests run in CI, not in the local restricted
execution environment. Those tests do not establish physical DRM,
two-machine performance or arbitrary toolkit compatibility. A subsequent
GTK/Qt integration must actually bind the isolated seat and open/select a real
menu, with no synthetic action callback or local-seat fallback.

## Dynamic global filtering prerequisite

The first native CI candidate passed the three cross-lease/export cases but all
12 main fixtures stopped at the private-seat visibility precondition. The
system backend called `wl_global_create` before registering the resulting global,
so synchronous registry advertisements treated it as an unknown foreign global
and bypassed its visibility callback. The separate bind check was still present;
this result does not establish unauthorized input delivery.

That follow-up candidate included a documented local patch to the same official
`wayland-backend` 0.3.17 release. It identifies only the exact in-progress Rust
global by display/state, type and userdata identity, preserves genuinely foreign
global handling, and guards lifecycle operations during creation/destruction.
Callback-owned data is cloned before reentrant code runs. An isolated harness
executes three production FFI-free guard tests; a separate real owned-display
regression checks callback reentrancy and registered handler retrieval in CI.
The registry visibility assertions remain strict. At that stage, these fixes required successful real CI before validation; this
historical failure is not evidence that the new v34 network candidate has passed.

The development run with libwayland 1.22 and Qt 6.4.2 verified a real Qt Widgets
menu on the isolated seat. It checked captured menu pixels, item activation and
seat retirement. Two separate authenticated popup tests covered presentation
and endpoint permission. Ubuntu's libwayland 1.20 withheld the popup manager, and
the isolated 1.21 test process passed the compositor regression suite.
[Test environments and assertions](benchmarks/remote-upgrade-2026-11-20/wayland-gestures-popup-runtime-smoke.json)
