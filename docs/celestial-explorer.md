# Celestial explorer: bodies, close-ups and the whole sky

JWM's desktop wallpapers include twelve scenes covering the Sun, eight planets,
Moon, a 3D Solar System and a Milky Way panorama. Turn a globe with the mouse,
zoom into its surface, or drag empty sky to look around a complete celestial
sphere. In Solar System, click the Sun or a planet for an isolated close-up
that keeps following it as the scene animates.

These controls run inside the existing compositor background, below ordinary
windows. They work on X11 (xcb and x11rb) and native Wayland (DRM/KMS)
without a new desktop window or an additional enable setting.

## Start exploring

Open the Wallpaper picker with `Alt+Ctrl+W`, choose **Apply to: All screens**
or a connected display, then select a body, Solar System 3D or the Milky Way.
**Span** joins the desktop, **Mirror** repeats one view, and **Independent**
allows a theme per connector or a named shared group. The picker saves these
choices. Reference facts, material notes and source URLs are in
[Astronomy science](astronomy-science.md).
The common configuration uses `wallpaper_effect = "astronomy"` with
`wallpaper_astronomy_scene`, `wallpaper_astronomy_layout` and optional
`wallpaper_astronomy_outputs`. The earlier `wallpaper_effect = "solar-system"`
and `wallpaper_astronomy_layout = "earth-moon"` configurations remain supported.
The full settings and examples are in
[Astronomy wallpaper](astronomy-wallpaper.md),
[Solar System wallpaper](solar-system-wallpaper.md) and
[wallpaper.toml](examples/wallpaper.toml).

Start with a visible patch of desktop. A window, bar, modal panel or configured
mouse binding receives the input before the wallpaper. The wallpaper uses unmodified
mouse buttons and the vertical wheel.

| Where the pointer starts | Action | What changes |
| --- | --- | --- |
| Body surface in a single-body Astronomy scene | Hold left and drag | The selected globe turns in all directions; edge drags also roll it |
| Body surface in a single-body Astronomy scene | Wheel up/down | That body's size increases/decreases from 0.35× to 8× |
| Empty sky in any celestial effect | Hold left and drag | The viewing direction turns through 360°, including both poles |
| Empty sky | Wheel up/down | The perspective lens narrows/widens |
| Milky Way field or its blue locator ring | Left-click or zoom all the way in | Approach the 3D model |
| Milky Way close-up | Wheel up/down | Move closer or farther away. Scrolling out fully returns to the overview |
| Milky Way close-up | Hold left and drag | Orbit the nebula or galaxy |
| Milky Way close-up | Right-click | Return to the overview where the approach began |
| Sun or planet in Solar System | Left-click | A close-up opens for the selected body |
| Visible body in Solar System | Hold left and drag | The camera orbits the overview or current close-up target in all directions |
| Focused body in Solar System | Wheel up/down | The camera approaches/recedes from that body |
| Any uncovered wallpaper during a Solar close-up | Right-click | The saved overview returns, including its camera orientation and lens |
| Astronomy overview | Right-click | The pointed scene or shared group's interactive view resets |

Each Independent output has its own body pose, zoom, sky orientation and lens,
even when two outputs show the same planet. Explicit shared groups and Mirror
copies share navigation state; Span uses one desktop canvas. The legacy
`per-output` and `earth-moon` layouts retain their previous sharing rules.
Solar System follows the same connector/group assignment and owns its camera
and focused-body state per scene. Orbital time and presentation settings are
global, so independent navigation does not give each screen a different date.

## Immersive mouse controls

Middle-click an uncovered part of a live celestial wallpaper on the active
display. JWM hides that display's status bar. The pointer stays visible and
the scene stays interactive throughout the tour.

| Gesture while immersed | Result |
| --- | --- |
| Wheel up at either side edge | Advance one scene |
| Wheel down at either side edge | Go back one scene |
| Wheel up over a body in the Solar System overview | Open that body's close-up |
| Wheel down over a Solar System body at its initial close-up distance | Return to the overview |
| Wheel elsewhere inside the margins | Zoom the body, camera or sky under the pointer |
| Left-click without dragging on empty sky or the current subject | Hide the visible titles for this tour, or bring them back on a clean view |
| Mouse forward / back buttons | Step in either direction anywhere on the wallpaper |
| Middle-click again | Restore the configured scene and the current workspace's bar preference |

Each side margin covers 6% of the display width, with a minimum of 32 pixels.
Move into the margin and scroll once, then move back over the scene to
explore. Point at a crater or coastline and scroll. The globe turns slightly
as you move in so the detail stays under the pointer. Tracking softens near
the horizon. Scrolling over the rings beyond Saturn's disc keeps its pole
steady. The globe, sky lens and Solar System close-ups ease towards the new
scale over 180 ms. Reversing the wheel changes direction from the current
scale. Rapid ticks during a scene transition are absorbed. Drag, click and
right-click retain the controls above once the new scene is visible.

When a tour reaches a deep-sky field, JWM holds the previous image while
the new material loads. The 1.4-second approach starts when the compositor
begins revealing the field. A slow texture upload or a first-time shader
build does not shorten that camera move. Only the arriving
display or shared group waits. The other cameras keep moving. If a
loader stalls, the transition can proceed after three seconds.

In the Solar System overview, point at a planet or the Sun and scroll up.
The camera follows the moving target, centres it and moves in over 1.28 seconds.
Scroll the other way during the approach to reverse the move from the current
position. Right-click also takes you back. With crossfade enabled, the other
planets and orbit lines follow the moving camera as they fade out. Reversing
the wheel brings them back along the same path. This handoff uses the
configured fade duration up to 420 ms within the flight. The overview keeps
its orientation and field of view while the planets continue along their orbits.

With `wallpaper_galaxy_guide = "atlas"`, the tour identifies each new subject
in English and Chinese on the active display. A body gets its approximate
mean radius, a telescope field gets its catalogue ID and approximate distance
from the Sun. These come from the [installed catalogues](astronomy-science.md).
The identification clears after 4.7 seconds. Staying on the same subject,
dragging it or zooming it keeps the view clear. To record a sequence without
titles, click empty sky while the name is visible. Click again to identify
the current subject and resume automatic titles. A click on a Solar System
target or Milky Way locator still opens it. The telescope credits stay
visible below the title. On a short display the title moves to the upper
left. If all three lines cannot fit, JWM keeps the credits and omits the
title. Leaving the tour clears the temporary choice. Use `"lines"` or `"off"`
for a tour without these titles. With reduced
motion, each new view opens directly and the title appears without a fade.

From Earth, forward steps visit Solar System, Moon, Sun, Mercury, Venus, Mars,
Jupiter, Saturn, Uranus, Neptune and the Milky Way. Continue to enter each of
the [twelve telescope fields](#sky-catalogue-and-nebulae) in catalogue order,
from Orion through Bubble. The next step returns to Earth. Every stop lasts
until you navigate away. You can pick a field directly and resume from there.

The tour uses the current display's scene group. Displays in a shared canvas
or mirror follow that group. Other independent scenes keep their settings.
Changing the active display or workspace, locking the display, reconfiguring
outputs or reloading settings ends the tour. The tour never saves a scene
choice or a bar preference. It respects reduced motion and the wallpaper
crossfade setting. When a material takes time to load, the compositor holds
the outgoing wallpaper during the handoff.

## A short tour

1. In Astronomy, place the pointer on Earth and scroll up a few steps. Keep the
   pointer over the body when changing its scale; scrolling over sky changes
   the sky lens instead. Earth can grow beyond the edges of its canvas.
2. Drag across the globe to inspect another hemisphere. An edge drag rolls the
   view. Release and grab again to keep rotating through either pole. Repeat
   on Moon to inspect the lunar map at a larger scale.
3. Place the pointer on empty sky and drag horizontally, vertically or
   diagonally. You are changing a perspective viewing direction, so the
   catalogue, constellation figures and nebula landmarks turn together.
   Scroll over sky to inspect a smaller field, then scroll down to widen it.
4. Switch to Solar System 3D. Click the Sun or any visible planet; Saturn's
   visible rings also select Saturn. The selection approaches the illuminated
   hemisphere and follows the body along the selected orbital model. The
   default uses date-driven JPL approximate positions. The close-up isolates
   the selected body, its rings where present, and the sky so enlarged
   neighbouring planets cannot obscure the inspection.
5. Drag a body in the close-up to orbit it, or wheel over the focused surface
   to approach. Surface patterns stay attached as the body turns. Dragging
   empty sky instead turns the camera's gaze from its current position, so the
   planet can leave the view while the rest of the sky comes into view.
6. Right-click any uncovered part of the wallpaper to return to the overview
   you left. This also works when a zoomed planet covers the entire canvas.

The initial press determines the gesture. Pointer capture keeps it attached to
that view even if you pass over a window or another output. The last release
position is included. A Solar click requires a natural left-button release and
at most four pixels of movement from the press; moving farther and then returning
does not open a planet. Wheel and secondary-button events during a held drag do
not retarget the gesture. Locking, modal capture, loss of the native pointer grab
or removal of the starting output ends it safely. There is no global Escape
shortcut for navigation.

All manual poses, zoom, lens and focus state are session-only. They do not
rewrite configuration. Changing an Astronomy body's configured orientation,
view mode or rotation period resets its manual pose and zoom; changing the
Astronomy sky-tour period resets the manual sky view. Restart restores configured
views and default navigation state.

On native Wayland, two-finger touchpad pinch gestures over uncovered desktop
smoothly zoom the pointed globe, sky lens, deep-sky volume or Solar System
camera without intercepting pinch gestures over application windows. When
`behavior.wallpaper_colors = true`, active 3D scenes also provide harmonious
live accent palettes (including day/night shifting for Earth), and the native
picker displays compact scientific reference badges beside each scene and
deep-sky entry.

### IPC status, focus and session bookmarks

Three typed IPC commands expose 3D celestial state and automation through
`jwm-tool msg`:

- `get_celestial_status` (alias `get_celestial`): reports active scenes per
  connector, focus/zoom/FOV, Solar System ephemeris time, FP16/10-bit/8-bit
  cache precision, shader binary cache hit/miss counters and saved bookmarks.
- `celestial_focus` (`{"target": "saturn" | "M42" | "Orion", "connector": "DP-1"}`):
  switches to any of the twelve scenes or flies directly to a constellation or
  deep-sky field.
- `celestial_bookmark` (`{"action": "save" | "load" | "list" | "delete", "name": "..."}`):
  manages up to 32 session-only scene/camera/clock presets atomically.

## Zoom, maps and detail

To inspect a star near the edge of a screen, point at it and roll the
wheel. Sky zoom keeps that direction under the pointer, including after a
drag and on a canvas spanning several displays. A running sky tour keeps
moving. In the Solar System overview you can also point at a planet to
zoom in around it while its orbit continues.

Body magnification and sky perspective are separate controls. Astronomy's
panorama starts at a 60° vertical field of view and accepts 8°–110°, or
2°–110° in the Milky Way. Solar uses the 8°–110° range to scale its focal
length. Its exact vertical angle depends on the viewport.
In a Solar close-up, scrolling on the focused body moves the camera instead,
bounded to 1.12–40 body radii so it stays outside the sphere.

### Milky Way close-ups

[Find Orion in the picker](astronomy-wallpaper.md#find-a-constellation-or-nebula)
or drag the sky until a blue ring comes into view. The ring marks the centre
of a telescope field, even when the field covers less than a pixel. Aim near
the centre and scroll up. The zoom follows the marker so a small aiming error
doesn't push the object off screen. Elsewhere, zoom follows the pointer.

Click the ring or reach **2°** over the field to start a **1.4-second**
flight. The camera centres the target before the close-up fades in.
Keep scrolling through the transition. The part of a wheel movement
beyond 2° carries into the 3D view, even in a single large scroll. The
camera eases into the requested distance as the volume becomes visible.
Right-click to fly back to the saved overview. A full return takes
**0.9 seconds**. Scroll down during the approach or up during the return
to retrace just the part you've travelled. Hold the left button to pause
either flight and release to resume. Keep scrolling down during the return
to pull back beyond the saved field of view. Zoom in the overview and
close-up settles over **180 ms**. Disabling animations makes the transitions
immediate.

Drag slowly across the Milky Way. The closest specks of light move
faster than the dust lanes, while names and rings follow their catalogue
directions. Zoom in for a clear view as the foreground fades away.
In a close-up, drag sideways to look around a cloud. The centre stays
in focus while structures in front and behind move in opposite directions.
Flick and release to coast briefly, or grab again to stop. For precise
framing, hold still for a moment before letting go.

Try orbiting **M16** to see the dust pillars pass in front of each other,
or **M31** to see a spiral disc edge-on. The wheel moves the camera between
**0.7 and 30 model half-heights**, close enough to look through the gas.
As you scroll, each wheel step adjusts the ongoing zoom, even when several
steps arrive between frames. The automatic sky tour pauses in a close-up and
resumes on return.

### Surface maps

The renderer loads modest body images first, then requests larger maps when
they can improve a close-up. This work uses the bounded background decoder;
pointer motion does not perform file I/O or decode a new image each frame.

| Material | Initial image bound | Additional detail |
| --- | --- | --- |
| Astronomy Earth | 4096×2048 | The bundled October map's native 5400×2700, requested above 1.3× body scale |
| Astronomy Moon | 2048×1024 | Optional 8192×4096 LROC colour above 1.3× body scale. Both levels use the 4096×2048 LOLA elevation grid when available. |
| Mars in both cameras | 1440×720 Viking colour | Optional 5760×2880 MOLA height map loaded in the same worker request |
| Solar Earth | 2048×1024 | Up to native 5400×2700 when an Earth close-up opens |
| Shared sky atlas | Up to 4096×2048 | Mip levels select catalogue detail appropriate to the lens and screen footprint |

The GPU's reported texture limit can reduce these sizes. A pending or failed
optional detail request leaves the current base image visible. A smaller source
is not enlarged to pretend it has more detail. Explicit custom Earth/Moon paths
remain authoritative when magnified; user data overrides are preserved too.
An optional user Moon 8K map can accompany a user base map, while a base-only
override keeps its own content. [Crater shadows](astronomy-wallpaper.md#crater-shadows-on-the-moon)
use only a matching grid beside the catalogue image. Explicit image paths
keep smooth lighting. All images are installed data. JWM downloads
nothing while running. Sources, checksums and reproduction scripts are listed
in the [asset attribution](../assets/astronomy/README.md).

High-resolution images use more GPU memory. Each native single-channel
Mars height texture needs 15.82 MiB before mipmaps, about 21.1 MiB with
the complete chain. The Viking colour texture stays at native size. An 8192×4096 RGBA image alone is
128 MiB before its mip chain; a complete chain adds approximately one third.
Detail is loaded only when needed, retained for reuse and released with the
material. Mipmaps and analytic longitude/pole gradients reduce shimmer when
fine image features shrink on screen. On the Moon globe the renderer also
uses [measured radial displacement](astronomy-science.md#lunar-relief)
to position the terrain and trace the horizon. Illustrative surface grain
does not change those heights. Magnifying a finite image cannot
reveal unlimited real-world detail.

## Sky catalogue and nebulae

The shared `galaxy-nasa-4k.png` comes from
[NASA SVS's 2020 star maps](https://svs.gsfc.nasa.gov/4851/): Gaia's faint stars
are combined with the Hipparcos and Tycho foreground. Faint constellation figures
help connect familiar patterns across the whole sky. Those conventional figures
are distinct from official constellation boundaries. Stars and figures
share a galactic projection, with the figures stored in the fourth channel.
In the Milky Way overview the lines fade as you zoom in. Names stay horizontal
as the sky turns. The guide gives field codes priority and skips labels that
would overlap or fall outside the canvas.

During a drag the renderer can shade a coarser grid to save work. The
camera still controls sky exposure and the fade of constellation lines.
Star filtering follows the actual pixel spacing. As you orbit a nebula,
the filter also accounts for the smaller patch of sky that each pixel
covers near the corners of the view.

The prior `milkyway-nasa-gaia.jpg` remains available for compatibility and user
overrides. The Milky Way scene adds twelve observed telescope fields in both
presentation modes. Each field uses its published J2000 right ascension,
declination, angular width/height and north angle, plus an approximate distance,
to place the centre and projected extent of a 3D volume in light-years. Physical
width is derived from distance and angular size. Locator rings grow as you
zoom in without changing the angular size of the field. Picking accounts for
the way the rings stretch near the edge of a wide view.

| Observed field | Approximate distance (ly) | Image/coordinate source |
| --- | ---: | --- |
| Orion Nebula / M42 | 1,400 | [Source](https://esahubble.org/images/heic0601a/) |
| Lagoon Nebula / M8 | 4,000 | [Source](https://esahubble.org/images/heic1808a/) |
| Carina Nebula / NGC 3372 | 7,500 | [Source](https://esahubble.org/images/heic0707a/) |
| Eagle Nebula / M16 | 7,000 | [Source](https://esahubble.org/images/heic1501a/) |
| Andromeda Galaxy / M31 | 2,500,000 | [Source](https://esahubble.org/images/heic1502a/) |
| Triangulum Galaxy / M33 | 3,000,000 | [Source](https://esahubble.org/images/heic1901a/) |
| Rosette Nebula / NGC 2237 | 4,700 | [Source](https://www.eso.org/public/images/potw1847a/) |
| Veil Nebula / NGC 6960 | 2,100 | [Source](https://esahubble.org/images/heic1520a/) |
| Crab Nebula / M1 | 6,500 | [Source](https://esahubble.org/images/heic0515a/) |
| Helix Nebula / NGC 7293 | 650 | [Source](https://esahubble.org/images/heic0307a/) |
| Horsehead Nebula / Barnard 33 | 1,300 | [Source](https://esahubble.org/images/heic1307a/) |
| Bubble Nebula / NGC 7635 | 8,000 | [Source](https://esahubble.org/images/heic1608a/) |

The complete coordinates, image orientations, distance references and source
checksums are in [deep-sky-catalog.json](../assets/astronomy/deep-sky-catalog.json).
The atlas and its CPU/GPU geometry are generated together by
`scripts/prepare-astronomy-nebulae.py`; no network access occurs at runtime.
Image credits remain attached to each field and are collected in the
[asset attribution](../assets/astronomy/README.md#observed-deep-sky-fields).
These are historical multi-filter observations, including infrared images and
assigned-colour composites; their colours are not a naked-eye simulation.

Close-ups preserve the observed filaments on a curved surface inside each
modelled cloud. The two spiral galaxies use tilted stellar discs. When you
orbit a field, foreground dust moves across that detail and absorbs light.
The depth is illustrative. If the atlas is unavailable, the gas model still
renders on its own.

The renderer takes up to 24 samples along each ray through the model.
Rays that graze the edge or meet dense dust can use fewer samples.
Near the boundary the renderer checks how far a filtered star can
reach, accounting for both the shape of the cloud and the size of a
pixel. It keeps the outer samples whenever a halo could still be visible.
A direct draw skips the gas hidden by a fully opaque credit. While
moving, the renderer still shades behind the text so the final filter
can use those colours at the edges.
Inside a dark pillar the renderer follows the light until the least
absorbed channel transmits less than two parts per million or the ray
ends. This avoids a visible brightness step when adjacent rays reach
different depths while orbiting a silhouette.
Dust attenuates blue light more strongly than red. The same estimated
extinction applies to glowing gas, embedded points of light and the
star map behind the cloud. In nebulae with an available atlas, dust
also scatters light from a modelled cluster. Orbit the Horsehead to
see the forward glow change as the viewing angle shifts. A local
density estimate screens the cluster light inside dense columns.
This single-scattering approximation uses the existing samples and
does not trace shadows from distant dust. The two spiral galaxies
retain their distributed stellar lighting.

A close flyby limits the angular size of each modelled point source
so it stays compact. These colours and source profiles are visual
approximations in both presentation modes.
See [Milky Way geometry](astronomy-science.md#milky-way-geometry) for
the limits of the observations.

## Time, space and rendering limits

Astronomy Earth's day/night boundary and the Moon's phase continue to follow
the actual system instant converted to UTC once. Body dragging, body zoom and
sky navigation do not advance or freeze that physical time. A timezone or DST
change does not add another light offset. The configured decorative body and
sky tours pause while their respective view is held and resume from the released
orientation. `wallpaper_sky_rotation_minutes = 0` stops the automatic Astronomy
sky tour while leaving manual panorama navigation available.

Solar System uses 3D spheres, a perspective camera, intersections, occlusion,
sun-facing lighting and tilted rings. Its default orbital model evaluates
JPL's approximate Keplerian elements at a UTC-derived dynamical date. The
native clock supports pause, 1×, one day per second and date offsets within
the implemented playback range. Distances remain compressed and bodies
enlarged for readable navigation. The separate default spin multiplier is
718.035×; choosing orbital 1× does not reset surface spin to real time.

An optional illustrative orbit tour retains decorative speeds. **Scientific**
presentation reduces invented surface detail and artificial night-side fill;
it does not turn approximate materials into measured terrain. The distant
star sphere supplies view direction rather than stellar distances or parallax.
Free translation between stars, gravitational N-body integration, a DE/SPICE
ephemeris, unrestricted interstellar flight and surface terrain traversal are
not implemented. See [scientific model notes](astronomy-science.md) for orbital
accuracy, source materials and the distinction between reference quantities
and display geometry.

Automatic animation remains capped at 15 Hz, with Astronomy adapting down to
1 Hz for slow views. Pointer-driven rendering is coalesced at up to 60 Hz.
Holding still retires the fast rendering deadline; the pointer watchdog remains
active for capture recovery. Native left-button motion samples are kept to
distinguish a real click from an out-and-back drag, and input is processed in
bounded batches. Very high mouse polling rates can therefore still increase CPU
input work. Fully covered or unpowered views pause animation under the existing
compositor gates.

The [Astronomy](astronomy-wallpaper.md#validation-and-limits) and
[Solar System](solar-system-wallpaper.md#rendering-cost-and-validation) validation
sections describe the production math, native input and GL/GLES regressions.
Headless Mesa checks support correctness and regression comparison; they do
not establish a frame rate, power saving or driver result on a particular GPU.

Run `python3 scripts/test-celestial-tour-x11.py --all` after building the
debug JWM binary to exercise the gestures on both X11 backends. The test
uses private Xvfb displays, simulated monitor power and a managed test bar.
It checks the settled identification at every stop and compares each line
of telescope credit with that field's atlas entry. At Orion the script also
hides the title and checks that every pixel in the credit strip stays put.
Add `--evidence-dir /tmp/jwm-tour` to save a frame at every stop.

The deep-sky renderer can be checked independently with
`python3 scripts/test-deep-sky.py`. It compiles the actual GL330/GLES300 shader
and reads scene IDs and camera fitting from Rust. It checks all twelve volumes
from the front, edge-on and rear, a complete 360-degree return, independent
geometry without a source texture, camera dolly, an inside-volume view, growing
locators, transition frames and rejection of targets behind the observer.
It also compares projected marker positions with the rendered rings, checks
label orientation and clipping, and verifies that the guide setting leaves
the Sun scene unchanged. Horizontal camera steps must reveal two distinct
foreground displacements in the wide field and none at 2°. Each volume must
show a change when the camera moves sideways and return to the original
pixels when it recentres. The test checks the credit strip separately from
the gas. Software render timings and preview frames accompany the metrics.
