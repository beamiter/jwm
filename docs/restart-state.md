# X11 restart state

`Alt+Shift+R` (`restart`) on both `xcb` and `x11rb` replaces JWM while the X
server keeps application windows alive. JWM hands the replacement process:

- Each ordinary live window's complete tag bitmask, output identity, and
  per-window tiling weight (`client_fact`).
- Each output's current and previous tag views.
- Every tag's layout and previous layout, master count and fraction, gap, and
  bar preference, including the all-tags layout slot.
- The managed client order (tiled group before floating group) and current
  selected window where it remains eligible for focus.
- Each output's most-recently-used window order and every tag's remembered
  selected window where still eligible, including tags that are not currently
  visible.
- The return position of a tiled window promoted by maximization, so leaving
  maximization after restart restores its place in the tiled group when its
  saved successor survives.
- Optional committed physical resize intentions and scrolling column groups,
  width factors, per-column focus, and new-window attachment mode.

The one-restart snapshot takes precedence over new-window placement rules and
closed-window memory. Ordinary minimized, sticky, and swallowed windows are
included; their existing specialized state/admission handling still applies.
Named scratchpads and shell bars/docks keep their own ownership paths.

Window weights are restored only after the same XID and generation checks as
tags and output placement, before arranging the adopted windows. Older snapshots
without weights use `1.0`. Non-finite weights or values outside `0.25..=4.0`
reject the entire snapshot; invalid live weights cancel capture before any
property writes.

Outputs are matched by unambiguous stable identity and connector, never by a
reused monitor index. If an output is missing, its clients move to the nearest
remaining output, retaining their valid tags. Its saved layout does not
replace that other output's layout. If the selected output disappears, keyboard
selection follows the verified formerly focused window to its destination;
that window regains focus only if it is visible in the destination's existing
view. Hand-float restore rectangles follow a moved
or resized output, or the replacement for a missing output, and fit its current
work area including borders. Unchanged output geometry preserves the exact
saved rectangle, including deliberate partial off-screen placement.
Ambiguous duplicate identities do not
silently select the first panel. If the configured tag count shrinks, masks
are clipped; windows left with no valid tag use their destination's active
view. A view that becomes all tags uses the all-tags layout slot.

XCB's RandR 1.5 enumeration resolves connector names after creating its output
records. The finalized name now also initializes the connector identity before
the records are cached. This fixes snapshots whose tags and layouts were saved
but could not match any output on restore. X11 identities currently use the
connector name; moving a panel to a different connector is not guaranteed to
preserve its identity.

An upgrade can receive a snapshot from an older XCB process with both identity
strings empty. Those anonymous outputs may match by geometry only when the
entire saved and current topology has the same output count and a unique,
one-to-one correspondence of unchanged rectangles. Named outputs in a mixed
snapshot must also match their identities at those rectangles. A changed output
count, a changed set of rectangles or ambiguous mirrored rectangles does not
qualify. This limited migration recovers the original screen positions: an
anonymous snapshot cannot identify panels swapped or replaced within the same
rectangles. Named snapshots continue to require identity matching.

Focus history, MRU entries and maximization anchors refer only to windows that
pass the same generation and runtime-key checks as ordinary adoption. Stale,
removed, recycled or moved references cannot inherit another client's state.
New windows retain normal insertion and focus fallback behavior. After adoption,
the normal bounded mouse-focus guard is renewed and the actual pointer monitor
is recorded, so startup-generated enter events do not immediately replace the
restored keyboard selection, including on empty desktops.

The snapshot is temporary X-server state, not a saved login session. The
replacement must have the explicit same-exec intent, the matching root
snapshot, and the same generation marker on each still-live window. This
prevents accidental reuse of stale window IDs; it is not authentication or an
isolation boundary between clients on the same X server. Normal starts do not
adopt abandoned restart snapshots, and applications are never relaunched.

All property writes are checked and read back before destructive cleanup.
An incomplete or oversized base snapshot cancels restart and leaves the current
JWM running, with an error toast and log. The snapshot limit remains 64 KiB.
Optional shape contexts are lower priority: if they do not fit, complete contexts
are omitted deterministically with a warning, preserving the base client, tag,
layout, and order handoff. A scrolling grouping and its resize anchor are one
atomic context; neither is partially truncated. Startup consumes the snapshot only
after setup succeeds; bounded startup retries and the existing exec-failure
fallback can reuse it. Cleanup errors are logged, and leftover properties
cannot enable restoration without the matching one-shot intent.

Existing `[[layout.tags]]` persistence remains the durable default for future
sessions. A restart snapshot also preserves current layout values when the
configuration file is read-only. No configuration migration is required.
Before an exit flush, JWM checks the configuration's modification time again
and preserves any user revision observed as pending. The transient snapshot
still carries the current in-memory layout; it does not need to overwrite the
user's durable defaults to survive this restart.

For a refresh of the same set of X11 output IDs, enumeration reordering and
geometry changes keep each monitor's existing tags, layout and keyboard
selection attached to its output. This does not change the separate X11
add/remove policy, which still reconciles monitor slots positionally.

## Committed layout shapes

A shape belongs to an exact output identity, tag mask, and canonical layout.
Resize targets are normalized fractions of today's usable output, with one
verified live anchor; fresh native layout frames and size hints constrain them.
Pixel rectangles and scrolling viewport offsets are not saved. Only the
pre-grab intention is captured during an unfinished pointer resize.

Scrolling preserves the order of surviving groups and members, each group's
width and remembered focus, and the existing new-window attachment policy.
Hidden, minimized, swallowed, floating, removed, or otherwise ineligible members
are pruned under the existing visible-membership contract. There is no dormant
hidden-column or hidden-anchor promise. New windows use ordinary insertion
policy. The saved monitor selection retains normal precedence over column focus.

While JWM stays running, a tiled window temporarily removed by minimizing
or entering fullscreen can return to its previous row, group and column
width on the same output and tag set. A surviving group keeps any width
changes made while that window was away. These temporary positions are
private to the live layout and expire when the window leaves it. They do
not change the restart file or expose hidden windows in the overview.

Shape references must pass the existing generation check and retain the exact
adopted runtime client identity. Missing or ambiguous outputs never transfer a
shape to a fallback output. If configured tags change, an optional context whose
exact mask is no longer legal is dropped rather than clipped into another scope.
The base window placement fallback is unchanged.

For a verified shape handoff, initial adoption defers layout arrangement until
the root-child scan completes and order, groups, and intentions are restored.
Both ordinary arrange and focus-triggered direct layout arrangement honor the
barrier. A scan/manage error releases it and retains the handoff for the existing
retry path; successful adoption then arranges from the complete restored state.

Old snapshots without optional shapes still load. Older strict binaries reject
new snapshots containing added fields and use ordinary window adoption on a
downgrade; this transient handoff does not promise reverse-version compatibility.

## Scope

This change does not alter Wayland restart behavior or promise to preserve
Wayland/XWayland client connections across compositor replacement. The manual
`save_session`/`restore_session` feature remains separate.

Manual session saves take a single snapshot of the connected outputs for
both window placement and tiling order. Restore matches ordinary windows by
class and instance. Desktop surfaces, docks, status bars, scratchpads and
windows parked on no tag cannot claim a saved application slot or make its
identity ambiguous. When a snapshot contains windows and none uniquely match,
the restore command and Eva report failure. An empty snapshot remains a
successful no-op. A restored sticky window takes the destination monitor's
current tags even if it was already sticky, so unpinning it keeps it on the
current view.

Pure state/codec and mock-backend tests cover identity, hotplug matching,
write/readback failure ordering, focus history, maximization return order, and
off-view adoption without creating a native connection. A private Xvfb test
exercises the XCB RandR 1.5 output producer, including cached enumeration and
cache invalidation. Actual Xorg multi-monitor restarts, compositor-on/off
behavior, and live hotplug still require hardware/session validation.

## Native wallpaper resource ownership

Root-window wallpaper properties can survive a restart even after the X server
has released their pixmaps. Their numeric XIDs can then identify a new JWM
resource or another application's resource. They are publication metadata, not
proof of ownership: calling `KillClient` on such an ID can disconnect the new
window manager during wallpaper initialization.

Both X11 backends now release only the previous pixmap recorded as owned by
that backend, using `FreePixmap` after publishing its replacement. They never
terminate a client based on an old `_XROOTPMAP_ID` or `ESETROOT_PMAP_ID` value.
The ordinary user-requested window kill command is unchanged.

The native regression
`native_root_wallpaper_does_not_kill_unproven_property_owners` uses private Xvfb
connections to publish IDs belonging to JWM and another live client. It checks
that both connections survive and that only the tracked previous pixmap is
freed. The desktop regression exercises actual Alt+Shift+R and IPC restarts,
with a real PNG wallpaper and preserved application windows:

```sh
cargo test --locked -p jwm --lib native_root_wallpaper_does_not_kill_unproven_property_owners -- --test-threads=1
python3 scripts/test-restart-x11.py --jwm target/release/jwm --compositor both --triggers hotkey,ipc --stale-published-owner foreign
```

The script owns hidden Xvfb/Xephyr servers and private configuration and IPC
paths. It never connects to the user's desktop. The `foreign` variant writes a
still-live test application's XID into the wallpaper properties before restart
to exercise stale resource ownership deterministically.

Local validation on 2026-10-30 passed both native ownership tests, all-target
Clippy, and eight real hotkey/IPC restarts across XCB/X11rb and compositor
on/off under private software-rendered Xephyr. Each restart retained the JWM
PID/start time, application PID/XID, tag view and layout, and initialized the
replacement wallpaper. The old XCB binary failed the foreign-owner case by
terminating the test application. These isolated tests do not replace an Xorg
hardware-session check.

## External X11 panels and work areas

During startup and restart, mapped override-redirect panels keep their existing
unmanaged status. A nonzero strut is rediscovered without waiting for the panel
to rewrite its property. JWM observes later property changes without replacing
its other event subscriptions. Unmapping or destroying the panel removes its
reservation; remapping rereads it. Hidden panels cannot reclaim space through
a property update. Failed attribute, observation or host-geometry queries do
not create a reservation. Inverted spans on nonzero edges are rejected for
these unmanaged observations; legacy zero/zero spans retain host attribution.

A mapped override-redirect window explicitly typed as `DOCK` is also observed
before its first nonzero strut, allowing a panel to publish the property after
mapping. Untyped windows with no strut at scan/map time are not subscribed: if
such a window declares both its dock type and first strut only later, a remap is
needed for this discovery path. Ordinary menus and compositor overlays do not
become managed clients or receive focus through this handling. Wayland's
layer-shell exclusive zones retain their existing behavior.
