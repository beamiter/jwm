# Celestial science, sources and display limits

JWM's celestial wallpapers combine source-backed reference facts, historical
spacecraft maps, approximate date-derived planetary positions and interactive
3D presentation. The default scientific presentation uses observed maps where
they are available and restrained materials where they are not. Its purpose is
to make the underlying astronomy understandable while keeping the boundaries
of the data visible.

**Solar System is an approximate, distance-compressed model.** Its planets are
enlarged, its camera is freely movable, and its images are historical composites.
The single-body gallery is an interactive presentation of a body, not a
spacecraft reconstruction at a calibrated position and epoch. These distinctions
apply even when `wallpaper_astronomy_presentation = "scientific"` is selected.

For gestures and output configuration, see
[Celestial explorer](celestial-explorer.md) and
[Astronomy wallpaper](astronomy-wallpaper.md). Exact image bytes, credits,
derivations and checksums are in the
[astronomy asset attribution](../assets/astronomy/README.md).

## What the two presentation settings mean

The material setting and the orbital model are independent:

| Setting | Scientific/date-derived option | Illustration option |
| --- | --- | --- |
| `wallpaper_astronomy_presentation` | `"scientific"`: observed maps with analytic optical display layers and subdued fallback materials; no generated planetary terrain or named storms; nebula volume depth is a visual model | `"illustrative"`: optional artistic material detail, nebulae and enhanced lighting |
| `wallpaper_solar_orbit_mode` | `"ephemeris"`: offline JPL fitted Keplerian positions for the selected date | `"illustrative"`: the legacy animated orbital tour |

Both presentations retain finite map resolution and enlarged display bodies.
Changing appearance does not turn a processed mosaic into a calibrated albedo,
elevation, atmospheric, or live-observation product. If an image is unavailable,
scientific mode uses an explicitly simplified material rather than assigning
another world's geography to that body. Without a sky atlas it omits the
catalogue stars and figures. The Milky Way model remains visible.
User-provided images retain their own provenance. The catalogue's
image credits describe the installed defaults.

## Reference facts in the catalogue

`celestial_catalog.rs` supplies stable identifiers, English and Chinese names,
mean radius, sidereal rotation and orbital periods, obliquity, a short
description, material status and direct source links. The catalogue order is
Sun, Mercury, Venus, Earth, Mars, Jupiter, Saturn, Uranus, Neptune, Moon. Galaxy
is a sky scene and does not acquire an invented planetary radius or period.

Planetary radii are **volumetric mean radii** from
[JPL's planetary physical parameters](https://ssd.jpl.nasa.gov/planets/phys_par.html).
They are distinct from equatorial radii, particularly for the giant planets.
The standalone globe and Solar System use the same NASA polar/equatorial
radius ratios for the four giant planets. Screen size is not a physical
radius measurement. Rotation, orbit and obliquity values link to the
individual [NASA planetary fact sheets](https://nssdc.gsfc.nasa.gov/planetary/factsheet/).
These are conventional reference quantities, not constantly refreshed
measurements.

Several definitions matter when comparing bodies:

- A sidereal rotation is measured relative to the distant reference frame.
  Earth's approximately 23.9345-hour rotation differs from its 24-hour solar day.
  The Moon's approximately 27.3217-day sidereal orbit differs from its roughly
  29.5-day phase cycle. The lunar orbital period describes an orbit about Earth;
  planetary orbital periods describe orbits about the Sun.
- The catalogue stores Venus and Uranus with signed retrograde rotation periods
  and full, greater-than-90° obliquities. Rendering must apply this reversal
  once: a flipped angular-momentum axis uses the magnitude of the spin period.
- The Sun's adopted 609.12-hour reference rotation is measured at 16° latitude.
  Solar differential rotation is not represented by a single rigid period.
  Gas-giant reference rotation systems likewise do not make changing cloud
  bands and storms rigid surface markings.
- The Moon's listed 6.68° obliquity is relative to its own orbit; it is not its
  approximately 1.54° inclination to the ecliptic. A tilt angle alone does not
  specify a pole's direction on the celestial sphere.

The specific reference pages for these distinctions are
[Earth](https://nssdc.gsfc.nasa.gov/planetary/factsheet/earthfact.html),
[Moon](https://nssdc.gsfc.nasa.gov/planetary/factsheet/moonfact.html),
[Sun](https://nssdc.gsfc.nasa.gov/planetary/factsheet/sunfact.html),
[Venus](https://nssdc.gsfc.nasa.gov/planetary/factsheet/venusfact.html),
[Jupiter](https://nssdc.gsfc.nasa.gov/planetary/factsheet/jupiterfact.html),
[Saturn](https://nssdc.gsfc.nasa.gov/planetary/factsheet/saturnfact.html) and
[Uranus](https://nssdc.gsfc.nasa.gov/planetary/factsheet/uranusfact.html).

## Solar System positions and time

The offline model implements Table 1 from
[JPL's Approximate Positions of the Planets](https://ssd.jpl.nasa.gov/planets/approx_pos.html).
Six fitted orbital elements and their secular rates determine each body's
ellipse. A double-precision Kepler solve determines its position, including
faster motion near perihelion. The Sun occupies the origin. This is a fitted
low-accuracy model, not an integrated N-body calculation or a bundled DE/SPICE
ephemeris. The third output represents the **Earth–Moon barycentre**; the Solar
System Earth display is placed there rather than at an independently calculated
geocentre. The Moon remains a separate gallery scene, not a propagated lunar
orbit in this eight-planet model.

The direct numerical API accepts Julian dates in TDB from 1800-01-01 to
2050-01-01, including the endpoints. It rejects non-finite values and dates
outside the fitted interval instead of extrapolating. The runtime UTC playback
window is narrower: **1972-01-01 00:00:00 through 2049-12-31 23:58:00 UTC**.
The upper margin keeps the dynamical date within the fit after the UTC-to-TDB
conversion. At either boundary the displayed date stops advancing; an
out-of-range playback does not silently become a fictional orbit.

The UTC conversion follows the leap-second offsets and short periodic
TT-to-TDB approximation documented in
[NAIF's public leap-second kernel](https://naif.jpl.nasa.gov/pub/naif/generic_kernels/lsk/naif0012.tls).
The embedded table covers integer leap-second transitions from 1972 through
the 2017 offset of 37 seconds. Before 1972, UTC requires a different historical
model, so the POSIX conversion rejects those instants. Future leap seconds
require updating the table. POSIX timestamps do not represent the leap second
itself. No local-time-zone or daylight-saving offset is added to astronomical
time.

### Orbital playback and surface rotation are separate

`wallpaper_solar_time_scale` controls date-derived orbital playback. Its range
is 0 to 1,000,000: zero holds the orbital date, one follows current UTC, and
86,400 advances one simulated day per real second. The offset setting,
`wallpaper_solar_time_offset_days`, reanchors the timeline relative to current
UTC. Rate changes integrate the previous rate before switching, so pause and
resume preserve the displayed date. Selecting real time or changing the offset
explicitly reanchors it.

Solar surface rotation has a separate `wallpaper_solar_spin_speed` multiplier.
The default 718.035 makes Earth's sidereal rotation take 120 seconds; **it is
accelerated even when orbital time is 1×**. Set it to one for reference-period
rotation, or zero to pause it. Changing this rate preserves the current surface
phase. Its elapsed-time phase is not an IAU prime-meridian solution at the
selected calendar date. General single-body tours also remain presentation
controls. Earth's day/night calculation and the Moon's phase in the independent
Astronomy gallery retain their actual UTC clock; the Solar orbital timeline
does not retime them.

### Coordinate systems and the compressed scene

The numerical model returns heliocentric astronomical units in the mean
ecliptic and equinox of J2000. One astronomical unit is exactly
149,597,870.7 km under the
[IAU definition recorded by JPL](https://ssd.jpl.nasa.gov/astro_par.html).
The renderer uses the right-handed mapping
`[x, y, z] → [x, z, -y]`: its positive Y direction is ecliptic north.

For planet `i`, the entire orbit is uniformly rescaled by
`display_semimajor_axis[i] / astronomical_semimajor_axis[i]`. This preserves
that ellipse's eccentricity, orientation, inclination and heliocentric direction.
Each orbit has its own factor, so distances between planets and views from an
off-centre camera do not preserve a common physical scale. Planetary radii are
enlarged separately. Apparent separations, occlusions and transit timings in
this navigable scene are consequently display effects.

The CPU computes each planet centre and the corresponding ellipse's centre
and two axes from the same date and elements. The shader's guides and mouse
picking use this shared geometry. A planet therefore remains on its visible
inclined ellipse, and clicking it follows the same position used to draw it.
Viewed edge-on, the near and far arcs can fall within the same pixel. The
renderer then projects the viewing ray onto the orbit plane and filters
both crossings together. This keeps the guide visible through a plane crossing
and limits its ends to the projected orbit.

A close-up isolates the selected body and its own rings, hiding other bodies
and orbital guides so an enlarged neighbour cannot obscure the inspection.
Picking uses the same isolation rule. Sunlight still comes from the scene's
solar direction, and returning to the overview restores the complete system.

In date-derived Solar mode, background rays are rotated from J2000 ecliptic
coordinates by JPL's adopted 23.43928° obliquity into equatorial coordinates,
then into the standard Hipparcos/ICRS Galactic frame. The Galactic convention
is documented by the official
[IAU SOFA manual, `iauIcrs2g`](https://www.iausofa.org/s/manual_c.pdf).
The sky shader then samples NASA's corrected Galactic atlas with longitude
zero at the centre and increasing longitude to the left. This aligns the
reference directions of the orbital model and the atlas; it does not turn
the compressed camera into an observer at a real location.

The independent body/galaxy gallery keeps its presentation frame. Its camera,
lighting and body poles are not registered together to a common IAU observer
epoch. Star proper motion, parallax, atmospheric refraction, aberration,
light-time corrections and observer-location horizon coordinates are not
computed by these wallpapers.

## Accuracy checked against independent ephemerides

The regression suite includes independently requested JPL Horizons DE441
heliocentric vectors at JD TDB 2451545.0 (J2000) and 2461330.5
(2026-10-17 00:00 TDB). These checks can catch coefficient transcription,
rotation-sign, unit and time-scale mistakes. They also expose the finite
accuracy of the fit instead of testing only against copies of its own equations.

The following are the measured Euclidean position differences in the
uncompressed model, rounded to the nearest kilometre. Angular differences
are the angle between heliocentric position vectors; they are not ground-based
observing errors.

| System barycentre | J2000 position difference (km) | 2026-10-17 difference (km) | Largest angular difference across these two samples (arcsec) |
| --- | ---: | ---: | ---: |
| Mercury | 1,030 | 2,865 | 8.46 |
| Venus | 8,112 | 1,188 | 14.80 |
| Earth–Moon | 2,006 | 7,925 | 10.76 |
| Mars | 8,193 | 25,991 | 18.86 |
| Jupiter | 1,149,745 | 461,899 | 309.03 |
| Saturn | 3,848,253 | 1,817,169 | 516.84 |
| Uranus | 1,077,769 | 805,680 | 70.55 |
| Neptune | 1,099,195 | 697,446 | 45.03 |

These selected-date results and the test tolerances are not a guaranteed error
envelope over 250 years. JPL publishes nominal errors for the approximation;
they are not strict maxima against every later integrated ephemeris. Numerical
Kepler convergence does not eliminate model error. High-precision applications
should obtain an appropriate integrated solution through
[JPL Horizons](https://ssd.jpl.nasa.gov/planets/orbits.html).

The reference request uses the
[Horizons API](https://ssd-api.jpl.nasa.gov/doc/horizons.html):

```text
https://ssd.jpl.nasa.gov/api/horizons.api
format=text
COMMAND='1' through '8'         # planetary system barycentres
CENTER='500@10'                 # heliocentric
MAKE_EPHEM='YES'
EPHEM_TYPE='VECTORS'
TLIST='2451545.0,2461330.5'      # Julian dates in TDB
REF_PLANE='ECLIPTIC'
REF_SYSTEM='ICRF'
OUT_UNITS='AU-D'
VEC_TABLE='2'
CSV_FORMAT='YES'
```

Tests additionally check independent geometric constraints: Mercury's
perihelion/aphelion distances and orbit-plane orientation, equal-area Kepler
motion, points lying on their corresponding ellipses, prograde motion in the
J2000 frame, leap-second transitions, invalid input rejection and timeline
clamping. They do not claim a terrain, weather or photometric validation.

## What each visible map represents

| Body or scene | Installed scientific source | Interpretation and remaining limits |
| --- | --- | --- |
| Mercury | [MESSENGER PIA16298](https://science.nasa.gov/photojournal/a-world-view/) | Monochrome observed surface mosaic; inherited illumination, seams and small polar no-data regions; not calibrated albedo or true colour |
| Earth | [Blue Marble Next Generation](https://science.nasa.gov/earth/earth-observatory/blue-marble-next-generation/base-map/) | October 2004 historical surface composite; the cloud layer is a separate historical composite, not current weather |
| Moon | [NASA SVS CGI Moon Kit](https://svs.gsfc.nasa.gov/4720/) | Processed 2025 LROC colour with lower-resolution polar coverage. A 2019 LOLA elevation grid supplies radial displacement and relief lighting on the Moon globe. |
| Mars | [NASA Viking/USGS texture](https://science.nasa.gov/3d-resources/mars/) | Historical colour mosaic with optional [MOLA relief](#mars-relief). Illumination is a display model |
| Jupiter | [Cassini PIA07782](https://www.jpl.nasa.gov/images/pia07782-cassinis-best-maps-of-jupiter-cylindrical-map/) | Clouds observed in December 2000; a near-visible reconstruction from two filters; historical storm positions |
| Sky | [NASA SVS 2020 star maps](https://svs.gsfc.nasa.gov/4851/) | Gaia DR2 faint stars plus Hipparcos/Tycho foreground; a distant catalogue panorama, not a navigable stellar volume |
| Sun, Venus, Saturn, Uranus, Neptune | Explicitly simplified material | No globally measured default cloud/surface map is supplied; analytic optical layers and broad cloud reflectance are display approximations, not observed activity or terrain |

The Mercury and Mars colour maps retain their original JPEG bytes. Jupiter's
original 3601 × 1801 latitude/longitude grid is resampled once over its full
domain to 3600 × 1800 for the exact 2:1 decoder contract. It is not enlarged,
cropped, flipped or supplied with synthetic detail. The attribution file
records both source and derived checksums and a reproducible conversion command.
Native map meridian order is preserved, but exact epoch-dependent surface
longitude registration has not been independently established for these JPEGs.

NASA's hosted [Saturn 3D texture](https://science.nasa.gov/3d-resources/saturn/)
is identified by its source as a Don Davis fictional map. It was deliberately
excluded from observed materials. An image hosted by a scientific institution
still needs its own provenance check. Likewise, Venus radar surface imagery
would require a labelled radar mode; it cannot serve as visible-light cloud
colour through an opaque atmosphere.

### Mars relief

The globe and perspective camera use the same [registered MOLA map](../assets/astronomy/README.md#mars-relief).
The map keeps the original 5760 × 2880 grid when the device permits. Height
differences use 120 metres per code and a reference radius of 3389.5 km.
An east–west and north–south difference gives the local surface normal.
The sampling baseline widens with distance and corrects for converging
meridians. Slope lighting fades at the pole, the silhouette and unresolved
scales. Near the terminator, up to seven filtered samples towards the Sun
estimate the local horizon, including curvature. The effective solar
half-angle uses a representative distance of 1.524 au. A 12% contribution
from lighting the smooth sphere approximates diffuse daylight in shadow.

The globe uses a fixed oblique display light in camera coordinates. The
solar system uses the direction to the Sun and rotates the elevation field
with Viking colour. The model leaves the silhouette and pointer intersection
spherical. It cannot resolve sub-grid relief or reconstruct current dust
conditions. Baked illumination in the historical mosaic can remain visible.

### Lunar relief

The Astronomy Moon globe samples [LOLA heights](../assets/astronomy/README.md#moon-relief)
in the same lunar coordinates as the LROC colour mosaic. Central differences
estimate east and north slopes relative to the 1,737.4 km reference sphere.
Sampling follows the screen footprint and accounts for the convergence of
meridians near the poles. When the footprint fits within one texel, all
four slope taps use bilinear filtering at the base level. Larger footprints
still use the selected mip levels. A higher resolution colour map cannot
add spatial information to the 4096 × 2048 height grid.

Near the poles the slope calculation can select a finer mip level than
the colour lookup. When both screen gradients already fit within a texel
before the polar correction, the shadow calculation reuses the height
from the colour lookup. On a ridge visible beyond the tangent, the local
tilt has faded to zero, so the renderer skips its four slope samples.

The loader resamples the height grid into the alpha channel after sizing
the colour map. Both the 2K and 8K maps use the same encoding. A height
code of 128 marks the reference sphere and each step represents 88 metres.
Valid codes range from 0 to 254. Missing or invalid grids and custom images
use alpha 255 everywhere, leaving the surface spherical. The first height
lookup inside the disc detects this case. Grazing rays check the map type
separately before searching for the nearest ridge.

At low solar elevations the shader looks toward the Sun along a great circle.
It samples up to five points at increasing distances, accounting for the
curvature of the reference sphere. A ridge above this estimated line of sight
attenuates the direct light. The search stops once even the highest possible
remaining peak cannot change the shadow. This test accounts for both the
Sun's elevation and the steepest apparent ridge found so far. The renderer
skips the search on unlit slopes and where the pixel footprint has already
suppressed terrain shadows. Narrow ridges or distant peaks can be missed.
The estimated local slope and the surface area covered by a pixel determine
how gradually the shadow changes as the camera moves across a ridge.

The orthographic camera ray intersects a radially displaced surface.
Away from the limb, the renderer projects onto the local height shell
and refines that intersection if the predicted shift is visible. Within
roughly 2% of the outer radius it searches a vertical section through the
ray for the visible ridges and outermost silhouette. Each ridge contributes
only the portion of the pixel that nearer terrain has left uncovered.
Integrating depth and the radial slope across these portions makes the
lighting continuous as one ridge passes another. The map still supplies
the transverse slope. A high far-side ridge can rise above the reference sphere. The bounded
search can miss narrow peaks. The displaced direction drives the albedo
and lighting lookup. UTC phase and pointer picking use the reference sphere.

At a radius of 64 shaded pixels or less the outline stays spherical.
Displacement fades in up to 128 pixels to avoid subpixel shimmer. The
search bounds follow the same fade as the valley and peak heights, with
a quarter of a height step on each side to allow for rounding. The model
cannot predict illumination inside permanently shadowed regions.

## Visible-light geometry and lighting

The giant planets in both views are oblate spheroids using the following
[NASA NSSDCA reference dimensions](https://nssdc.gsfc.nasa.gov/planetary/factsheet/).
Their equatorial radii are defined at the 1 bar atmospheric level; these are
reference atmospheric shapes, not solid surfaces. The polar/equatorial ratio
is calculated from the listed radii, rather than exaggerating the flattening.

| Body | Equatorial radius (km) | Polar radius (km) | Polar/equatorial ratio |
| --- | ---: | ---: | ---: |
| [Jupiter](https://nssdc.gsfc.nasa.gov/planetary/factsheet/jupiterfact.html) | 71,492 | 66,854 | 0.9351256 |
| [Saturn](https://nssdc.gsfc.nasa.gov/planetary/factsheet/saturnfact.html) | 60,268 | 54,364 | 0.9020376 |
| [Uranus](https://nssdc.gsfc.nasa.gov/planetary/factsheet/uranusfact.html) | 25,559 | 24,973 | 0.9770727 |
| [Neptune](https://nssdc.gsfc.nasa.gov/planetary/factsheet/neptunefact.html) | 24,764 | 24,341 | 0.9829188 |

The orthographic globe and the perspective Solar System camera intersect
the same tilted spheroid. Viewed over the equator, Jupiter and Saturn look
visibly wider than they are tall. Viewed from a pole, the outline is circular.
Illumination normals and CPU picking share these dimensions.
Mapped planetocentric latitude is derived from the position relative to
the centre, independently of the geometric normal, so
flattening does not shift the Cassini cloud map's latitude bands. Saturn also
casts its oblate shadow onto its rings. Display radii and orbital distances
still have separate scale factors; this shape refinement does not make the
whole scene a common-scale physical model.

When a map is unavailable for Venus, Saturn, Uranus or Neptune, both views
use the same latitude-dependent cloud reflectance in Scientific mode.
Narrow bands fade as their projected width falls below a pixel. The profiles
illustrate colour differences across latitudes and encode no measured weather
or localized storms. Solar System reduces the display exposure as an
illuminated cloud deck fills the frame. Jupiter's historical mosaic supplies
both the broad belts and the fine structure. The renderer compares three
filtered scales of the same pixels to restore local contrast.

The near-white solar photosphere uses limb darkening and pixel-filtered
analytic granulation, following the qualitative features described by
[NASA's solar-physics reference](https://solarscience.msfc.nasa.gov/surface.shtml).
Granules follow the rotating solar surface. The renderer smooths them as
their projected size approaches a pixel. They are illustrative and encode
no observed sunspots or active regions. Both cameras integrate a faint
envelope along the visible part of each ray, weighting the column by the
inverse fourth power of distance from the centre. Broad fans and finer
filaments sample a common rotating field at the closest point on that ray.
The display enhances their contrast and filters detail smaller than a pixel.
The warm lens glow has its own angular profile. The globe viewer lowers the
sky exposure around the Sun and combines these contributions in linear light.
In visible light the real corona is normally overwhelmed by
the photosphere, as described in [NASA's Sun facts](https://science.nasa.gov/sun/facts/).
The glow therefore does not represent calibrated coronal radiance or a plasma
and magnetic-field simulation.

Saturn's flat rings use C/B/A regions based on
[NASA's ring dimensions and optical-depth ranges](https://nssdc.gsfc.nasa.gov/planetary/factsheet/satringfact.html).
The radial density profile and fine ringlets are analytic approximations with
pixel-footprint filtering. Beer-Lambert transmission depends on viewing angle.
At a ring edge this attenuation applies only to the fraction of a pixel
covered by ice. This keeps the Cassini division steady as the camera moves
close to the ring plane. Sun-facing reflection and opposite-side transmission
use distinct phase responses. Planet-on-ring and ring-on-planet shadows share
this geometry and optical depth. These reproduce the translucent rings and shadows in
[Cassini imagery](https://science.nasa.gov/photojournal/rings-and-shadows/),
without reconstructing individual particles or measured ring photometry.

### Earth clouds and atmosphere

Both Earth views use a spherical layer extending from about 2 to 14 km
above the surface. The historical cloud image sets horizontal coverage.
The renderer estimates extinction in three strata along the viewing ray
and combines the contributions front to back using Beer–Lambert transmission.
Where parallax is unresolved the strata share a lookup. In the globe
view, the renderer checks each sample’s projected footprint in both screen
directions. If neither spans a cloud texel, it samples the base image directly.
Larger footprints keep trilinear filtering across the longitude seam and
near the poles.

To estimate self-shadowing, the renderer traces a ray from the middle of
the layer towards the Sun and samples the upper deck near 13 km. A denser neighbour
can shade the visible cloud top as well as the lower strata. The renderer
skips this extra lookup for faint clouds, night, a high Sun or unresolved
lateral offsets. A separate ray from the surface estimates ground shadow.
Signed differences in horizontal coverage approximate the tilt of the
illuminated cloud face. The estimate wraps at the longitude seam and
fades near the poles as meridians converge. The layer has no measured
vertical profile, live weather or simulated wind.

Sunlit clouds have a forward scattering lobe and a diffuse component.
The latter uses three equal optical intervals in a local column. A
two-stream model exchanges light between their midpoints, including
transmission across the middle interval. A closed-form solution sums
successive exchanges without tracing extra rays. The assumed diffuse
albedo (0.96) and reduced optical depth (0.33 times the column) approximate
droplet scattering. The three viewing samples still use their individual
densities for extinction. The model does not resolve individual droplets
or lateral diffusion between cloud banks.

A blue-colour mask inferred from the surface image limits GGX ocean
reflection. The mask and roughness are estimates. The
[2016 Black Marble grayscale composite](../assets/astronomy/README.md#earth-at-night)
provides the geographic light pattern. At high magnification both Earth
views reconstruct each light from a three-by-three neighbourhood. A radial
filter softens square texel boundaries. A compact core preserves peaks
that stand out from their neighbours. Emission fades in as the solar
elevation descends from approximately −1° to −12°. Dense clouds reduce
the visible light. Warm colours and brightness are artistic choices.

Both Earth projections split an exponential air column with an 8 km
scale height at about 11 km. The upper quarter of the mass can still
receive direct sunlight when the lower layer is in shadow. The renderer
uses the local solar angle at each layer and integrates the two sources
in viewing order. An unobstructed tangent ray crosses both halves of the
column and attenuates the stars behind it. The path stays finite at the
horizon. The renderer estimates the column from the zenith cosine
using a rational fit to the radial density integral on a sphere. For
an 8 km scale height and 6371 km radius the maximum relative error in
the fitted column is below 0.1% over 20,001 evenly spaced cosines from
tangent to zenith. This measures the column approximation alone. The
two-layer lighting model still approximates the variation along a ray.

When a ray passes entirely above the split, the lower air can still
illuminate the upper layer indirectly. Each half of the ray estimates
sunlight at the optical midpoint of the lower column beneath it.
Near a tangent the air density along the ray is approximately Gaussian.
The mean distance along each half of that distribution sets the solar
angle for the corresponding column. The estimate blends in between
about 11 and 13.4 km to keep the limb continuous at the layer boundary.

The front cloud stratum near 12 km sits between the two air layers.
It obscures light from below, including haze, while the upper air still
attenuates its sunlit face. A ray that misses the ground can graze the
deck up to 14 km above the surface. Within that narrow rim one sample
estimates extinction and lighting for the near side of the shell.
Even when the Sun is below the horizon, dense clouds can hide stars.

The estimated ground shadow also reduces the direct beam in the lower
air layer. Diffuse light from the upper layer can still enter the shadow.
Near the horizon, the ground and air can see different cloud columns.
This approximation fades out at grazing solar or viewing angles.

The first scattering event uses Rayleigh and Henyey–Greenstein phase
functions. Subsequent scattering exchanges light between the two layers.
For each colour, a two-stream approximation uses zenith cosines ±1/√3
to estimate the fraction of light scattered within each layer and
transmitted to its neighbour. Solving the two coupled equations sums
all higher orders with constant coefficients and no per-pixel iteration.
The model omits transport between adjacent columns and light reflected
back into the atmosphere by the ground. RGB extinction, ozone absorption
and limb exposure are display approximations. Other planets in Solar
System retain the bounded six-sample model. These layers also run in
Scientific mode.

Image inputs are decoded once and the layers are combined in linear light,
followed by one filmic tone map and display transfer. Solar, planetary and sky
exposure factors are adjusted separately for legibility. This is not the
dynamic range of a single camera exposure: NASA's
[Cassini exposure example](https://science.nasa.gov/photojournal/not-really-starless-at-saturn/)
explains why most stars disappear when bright rings are correctly exposed.
No new textures or runtime downloads are needed for these optical layers.
Their reference sources were checked on 2026-10-18.

## Rendering fidelity that remains a presentation choice

The immersive tour uses catalogue values for mean radii and approximate
distances. The camera moves through the compressed scene. The duration of a
move has no physical interpretation.

The renderer approximates twilight scattering above Earth's shadow, airglow
on the night limb and phase-dependent Earthshine on the lunar surface.
Shadows close to the lunar and Martian terminators sample their elevation grids.
Fine solar granulation, contrast in the cloud belts and the brightness
variations across Saturn's rings depend on how much detail a pixel can resolve.
These effects change the displayed light and leave the source maps intact.
The colour of the airglow, brightness of Earthshine and small-scale ring
structure are illustrative.

Reference spheroids, surface reflection, tone mapping, atmospheric layers, the
solar luminous surface and Saturn's ring optical depth remain approximations.
Outside the Moon globe the renderer uses smooth reference surfaces. It omits
full spectral transport, thermal emission and changing weather. A finite mosaic cannot reveal unlimited real
detail as the camera approaches.

In date-derived Solar mode, each planetary spin axis preserves the catalogue's
obliquity relative to its actual fitted orbit plane. The direction of the tilt
within that plane is chosen reproducibly by projecting display +X into the
plane. This fixes an earlier mismatch with the legacy illustrative plane,
but it does not calibrate the pole azimuth to an IAU orientation solution.
General planetary prime-meridian phases also remain uncalibrated.
Historical cloud features are rotated as a texture;
their longitude at a selected date is not a current observation. Gallery
dragging is a camera/presentation action, not a change to the body's physical
rotation or the time driving Earth and Moon illumination.

## Milky Way geometry

The star atlas records directions on a distant sphere. It supplies no
per-star distances or parallax. Both presentation modes use an analytic
approximation to integrate light along each line of sight through a thin
blue disc and a thicker, warmer disc. Each has a Gaussian density profile.
The model adds a central bulge and extra light in the directions of spiral
arms. Dark lanes in the atlas dim that light. Colours and brightness are
display choices, independent of the observer's location and local horizon.

The wide view adds two local layers of modelled light and dust. During a
drag, the renderer intersects each viewing ray with two spheres from a
moving eye. This gives the two layers different apparent speeds. The
effect fades at narrow fields of view. The catalogue stars, constellation
lines, labels and locator rings keep their sky directions. No distances
are assigned to individual catalogue stars.

Constellation searches start with celestial north up and increasing right
ascension to the left. [D3-Celestial](../assets/astronomy/README.md#constellation-labels)
supplies the label positions and initial framing. The lines come from the
[NASA star atlas](../assets/astronomy/README.md#full-sky-star-and-constellation-atlas).
Neither the labels nor the lines define official IAU constellation boundaries.

For the [twelve telescope fields](celestial-explorer.md#sky-catalogue-and-nebulae),
the published J2000 coordinates, angular extents and image north angles set
the framing. A field can cover only part of the named object. Approximate
distances set the physical scale. Both presentation modes use the images for
gas colour and local detail. Close-ups place observed features along a
modelled curved ionization front or a tilted galaxy disc. Local contrast
uses the luminance of the published colours. In M31 and M33 only the
positive residual above the surrounding light is added to the modelled
disc. A wider sample softens unresolved stars as the camera moves. Inside
each disc, the sampling grid shifts towards the observer. This keeps the
nearest layers of dust from breaking into concentric bands as the camera
turns. The integration budget stays at up to 24 samples per ray. This
display processing does not preserve stellar magnitudes.

Intervening dust absorbs more blue light than red. The depth of each
feature, turbulent gas and embedded lights are illustrative. The lights
have no catalogue identifiers. Views from the side or rear show the
model beyond what the observations can establish.

In close-ups the camera orbits the centre of the model. A small lateral
offset changes the ray origin and direction together to keep the plane
through the centre fixed. The baseline decreases inside the gas. In
nebulae, the model approximates illumination from a stellar group with a
softened inverse-square falloff. The distant panorama turns with the
orbit using the field's image orientation. It provides visual context and
cannot predict the view of the stars from inside that nebula.

Solar System sources, image provenance and regression references were checked
on 2026-10-17. Any future replacement map, expanded epoch interval or stronger
accuracy claim should update its source record and independent validation
together with the implementation.
