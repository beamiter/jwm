# Astronomy textures

## Earth (default October surface)

Credit: NASA Earth Observatory / Blue Marble Next Generation, October 2004.
This is a fixed historical monthly surface composite, not live satellite imagery,
current weather, or an automatically changing monthly map. October is selected
for the autumn visual reference; sunlight still follows the actual UTC/date.

- Source: https://science.nasa.gov/earth/earth-observatory/blue-marble-next-generation/base-map/
- Original 5400 × 2700 JPEG: https://assets.science.nasa.gov/content/dam/science/esd/eo/images/bmng/bmng-base/october/world.200410.3x5400x2700.jpg
- File: earth-nasa-october.jpg (1,766,694 bytes, unchanged original)
- SHA256: ccfd9b7a5e5ee601e1466556716bba50ea418f3a8e068ab0194ae0425815b1b0

## Earth (retained January surface)

The prior January image remains bundled and installed for explicit texture paths.
An existing user-owned legacy January override in the data-home directory remains
preferred over the bundled October default when no newer October override exists.


Credit: NASA Earth Observatory / Blue Marble Next Generation, January 2004.
This is a monthly surface composite, not live satellite imagery or weather.

- Source: https://science.nasa.gov/earth/earth-observatory/blue-marble-next-generation/base-map/
- Original 5400 × 2700 JPEG: https://assets.science.nasa.gov/content/dam/science/esd/eo/images/bmng/bmng-base/january/world.200401.3x5400x2700.jpg
- File: earth-nasa-january.jpg (1,884,678 bytes, unchanged original)
- SHA256: 99f5faad74efe985fbf1714c8be7296ca9999759a1215b65f99b7f1df278dde5

## Moon

Credit: NASA's Scientific Visualization Studio. CGI Moon Kit color map (2025),
visualized by Ernie Wright (USRA), from Lunar Reconnaissance Orbiter Camera
(LROC) and Lunar Orbiter Laser Altimeter (LOLA) data.
This is a processed surface color composite for visualization, not live imagery
or a scientific measurement product. Polar gaps use lower-resolution LOLA data.

- Source: https://svs.gsfc.nasa.gov/4720/
- Original 2048 × 1024 JPEG: https://svs.gsfc.nasa.gov/vis/a000000/a004700/a004720/lroc_color_2k.jpg
- File: moon-nasa-lroc.jpg (457,942 bytes, unchanged original)
- SHA256: f7130a1822681fa7512d7dcfd40db8c10b9ba4f06777910348698260ed7a2170

### Moon close-up detail

The optional 8192 × 4096 detail asset uses the same NASA SVS 2025 LROC/LOLA
colour composite as the startup map, retaining four times its width and height.
Credit and scientific limitations are the same as above: source camera coverage
extends from 70°S to 70°N, with lower-resolution LOLA albedo filling polar gaps.
The JPEG supplies surface colour. The separate [Moon relief](#moon-relief)
grid supplies heights for displacement and lighting.

- Source: https://svs.gsfc.nasa.gov/4720/
- Original RGB16 sRGB TIFF: https://svs.gsfc.nasa.gov/vis/a000000/a004700/a004720/lroc_color_16bit_srgb_8k.tif
- Original size: 243,289,792 bytes
- Original SHA256: db7808e878b6a55eb409bb231eab8deb477f84b5c9d7396d76ff73e5d54992d9
- File: moon-nasa-lroc-8k.jpg (8192 × 4096, 8,018,121 bytes)
- File SHA256: 821831cacac483ebb5390e1c6b4039b6274f7d1f9c10b3c35259496af6b0cac0
- Derivation: FFmpeg 6.1.1 decodes native RGB16 sRGB to RGB48LE; each channel is
  quantized using `(value + 128) / 257`, rounded down, then saved by Pillow 12.3.0
  as an RGB8 JPEG at quality 91 with 4:4:4 chroma. No resampling, extra gamma
  transfer, exposure adjustment, sharpening or generated image detail is used.
- Reproduction: `python3 scripts/prepare-astronomy-moon-detail.py SOURCE.tif`
- Runtime: the small original map remains the required startup asset. The detail
  texture is requested lazily only after approaching the Moon, decoded through
  the bounded wallpaper worker, and capped by both 8192 pixels and the GPU's
  supported texture dimension. Failure retains the startup image. No runtime
  download occurs. Optional shader material grain is artistic microcontrast,
  separate from the geographic features supplied by this image.

## Moon relief

NASA's Scientific Visualization Studio provides the lunar elevation grid in
the [CGI Moon Kit, visualization 4720](https://svs.gsfc.nasa.gov/4720/).
Ernie Wright (USRA) and Noah Petro (NASA/GSFC) are credited for the
visualization and science respectively. The grid comes from the Lunar
Orbiter Laser Altimeter (LOLA) aboard Lunar Reconnaissance Orbiter, using
the gridded data available in spring 2019. The [SVS reuse policy](https://science.nasa.gov/svs/svs-faq/)
places SVS content in the public domain unless otherwise marked. The
elevation map carries no exception.

- [Original unsigned 16-bit TIFF](https://assets.science.nasa.gov/content/dam/science/cds/svs/a000000/a004700/a004720/ldem_16_uint.tif), 5760 × 2880 at 16 pixels per degree, 33,201,026 bytes
- TIFF SHA256 `45a2b32d56e81ed30db07fead8abc842b249b6511219d9ca2c53f81bc2dc5d62`
- Bundled `moon-nasa-lola.png`, 4096 × 2048 single-channel, 2,436,538 bytes
- PNG SHA256 `fdd125f184f960f9b566fd82da5fd0a160d4a0fb4a1897ff3a42ce1d35b2b713`
- Decoded row-major grid SHA256 `1a203cabcffbe22f69faa12dbb6e52e8d46e8f001781f19110523279a7bd76c0`

Both the elevation grid and LROC colour maps use north-up cylindrical
coordinates centred on 0° longitude, with east to the right. The TIFF stores
heights in half metres with an offset of 20,000 units relative to a sphere
of radius 1,737.4 km. The converter averages the source samples by exact
pixel overlap in map coordinates and rounds once to the nearest 88 metres.
The PNG stores linear data. Decode a byte as `(value - 128) * 88` metres.
The grid occupies values 26 through 248. JWM reserves 255 for missing relief.

The equatorial spacing is about 2.67 km. Quantization contributes at most
44 m of error relative to each filtered sample. These are display data.
The renderer uses these heights for crater lighting and the lunar outline.

To reproduce from the repository root, supply the original TIFF to
`python3 scripts/prepare-astronomy-moon-relief.py /path/to/ldem_16_uint.tif`.
Add `--check` to verify the decoded grid without replacing the PNG.
The bundled file used NumPy 2.3.5 and Pillow 13.0.0 with zlib 1.3.1.
Different compressors can encode the same grid with different bytes.

## Earth at night

NASA Earth Observatory, 2016 Black Marble grayscale composite, using Suomi
NPP VIIRS data. The historic, cloud-screened map records light sources
including settlements, flares and boats. Its pixel levels are for display.
JWM applies a warm tint, night-time fade and cloud attenuation. The result
does not report current power, population, weather or measured radiance.

- Source [Earth at Night, 2016 Grayscale](https://science.nasa.gov/earth/earth-observatory/earth-at-night/maps/#2016-grayscale)
- [Original 3600 × 1800 JPEG](https://assets.science.nasa.gov/content/dam/science/esd/eo/images/imagerecords/144000/144897/BlackMarble_2016_01deg_gray.jpg)
- File `earth-nasa-night.jpg` (365,655 bytes, unchanged original)
- SHA256 `4d2158f59123dadf0696a1cf8909c45018a1de8d0daab40da04122a5aa7f27c6`

## Earth clouds

Credit: NASA Goddard Space Flight Center / Reto Stöckli (clouds), with
Blue Marble compositing enhancements by Robert Simmon. Terra/MODIS.
This static historical Blue Marble 2002 visualization composite combines two days
of visible imagery and a third day of thermal infrared imagery over the poles.
It is not current weather, a single observation, or a climatological average.

- Source: https://science.nasa.gov/earth/earth-observatory/the-blue-marble-true-color-global-imagery-at-1km-resolution/
- Original 2048 × 1024 JPEG: https://eoimages.gsfc.nasa.gov/images/imagerecords/57000/57747/cloud_combined_2048.jpg
- File: earth-nasa-clouds.jpg (829,367 bytes, unchanged original)
- SHA256: daddaad84d7a33bbbc86cdda3f591099f57cee8607b7bcf3b67eb7e4f7a1c793
- RGB grayscale with identical channels and no alpha. Black denotes clear areas;
  white denotes dense clouds. Luminance is used as a visual opacity mask, not
  calibrated cloud optical depth. Source polar/land residuals may remain.
- North-up, Greenwich-centered map orientation is visually verified from residual
  land outlines; no independent georeferencing metadata is supplied with this JPEG.
- Reuse guidance: https://science.nasa.gov/earth/faq/ (reuse including commercial
  use is permitted except where copyright is indicated; none indicated here).

## Milky Way background

Credit: NASA/Goddard Space Flight Center Scientific Visualization Studio.
Gaia DR2: ESA/Gaia/DPAC. Visualization by Ernie Wright (USRA).

This is NASA SVS's catalogue-derived faint-star map in galactic coordinates,
not a photograph, live sky, nebula gas simulation, or view from the user's location.
It omits the bright Hipparcos/Tycho foreground. Its stellar-density structure
reveals the Milky Way and dark dust lanes. The independent sky/body gallery uses
a rotated presentation frame and reduced display brightness. Date-derived Solar
System mode transforms its J2000 ecliptic directions into this Galactic frame;
its compressed scene is still not an observer-location sky chart.
No constellation overlays, logos, third-party photographs, or AI-generated pixels
are included. No procedural stars are added when this texture is available.

- Source: https://svs.gsfc.nasa.gov/4851/
- Original: https://svs.gsfc.nasa.gov/vis/a000000/a004800/a004851/milkyway_2020_4k_gal.exr
- Source SHA256: fad63b36aa632c691d521cd9d8b828de9d29b4c2784276eec44e54c6cb159a49
- File: milkyway-nasa-gaia.jpg (2048 × 1024, 567,194 bytes)
- File SHA256: 0c9247995a0f31eebe8ba49e3994d3fcc468c4cd4bf9a1555445141d81c8078e
- Derivation: decode the 4096 × 2048 linear EXR using FFmpeg 7.1.5 to planar
  float RGB, downsample each linear channel using Lanczos, clamp to [0,1],
  apply the standard piecewise sRGB transfer, round to 8-bit, and encode JPEG
  at quality 91, 4:4:4. Reproduction tool: scripts/prepare-astronomy-sky.py.
  Source EXR is not bundled. JPEG decoding uses ordinary UNORM sampling;
  the Astronomy Earth/Moon shader does not apply a second gamma transfer to the
  sky. Solar System decodes this sRGB sample to linear light before applying its
  scene-wide tone mapper and output transfer, at reduced exposure.
- SVS usage: https://svs.gsfc.nasa.gov/help/ identifies its content as public
  domain unless otherwise noted. The source item lists no copyright exception.
- Gaia data credit guidance:
  https://gea.esac.esa.int/archive/documentation/GDR2/Miscellaneous/sec_credit_and_citation_instructions/
  Gaia data are open and free to use with credit to ESA/Gaia/DPAC. This source
  credit is retained here alongside the NASA SVS credit; it is not a claim that
  all ESA imagery is public domain.
- Gaia acknowledgement: This work has made use of data from the European Space
  Agency (ESA) mission Gaia, processed by the Gaia Data Processing and Analysis
  Consortium (DPAC). Funding for the DPAC has been provided by national
  institutions, in particular the institutions participating in the Gaia
  Multilateral Agreement.
- If this optional asset is missing or cannot be decoded, JWM keeps a plain
  background in science mode. Illustration mode can use the procedural sky.

## Full-sky star and constellation atlas

Credit: NASA SVS / Goddard; Ernie Wright (USRA). Gaia DR2: ESA/Gaia/DPAC.
The full star map includes the Hipparcos and Tycho foreground along with Gaia's
faint stars. Constellation figures follow Alan MacRobert's patterns developed
for the IAU, with credit to Sky & Telescope, Roger Sinnott and Rick Fienberg.
These figure shapes are conventional illustrations, not official IAU borders.

Both input maps use NASA's corrected galactic projection: longitude zero is at
the centre and positive longitude runs left. This is a distant sky panorama,
not a volume simulation or the current sky above the user's geographic location.
Nebula artwork and text labels are not baked into this data asset.

- Source: https://svs.gsfc.nasa.gov/4851/
- Star source: https://svs.gsfc.nasa.gov/vis/a000000/a004800/a004851/starmap_2020_8k_gal.exr
- Star source size: 160,735,772 bytes (8192 × 4096, linear half-float EXR)
- Star source SHA256: d70924422d3e0159764b16a19658784befcf73b97e06e5c16614860c1514bb58
- Figure source: https://svs.gsfc.nasa.gov/vis/a000000/a004800/a004851/constellation_figures_4k_gal.tif
- Figure source size: 363,912 bytes (4096 × 2048, grayscale TIFF)
- Figure source SHA256: acca4620586513dec05eb22920ac6ba8847a5ce8902a85fb37f386b32aa08757
- File: galaxy-nasa-4k.png (4096 × 2048, 12,359,357 bytes)
- File SHA256: f92ee3d1eff038c93200a79f0a0496edb4bb37cf397de676d7d57c1e85cc8d94
- Derivation: FFmpeg 6.1.1 decodes RGB radiance; Pillow 12.3.0 downsamples each
  linear channel with Lanczos. Values are clamped to [0,1], encoded with the
  standard piecewise sRGB transfer, and rounded to RGB8. The PNG's fourth channel
  is `255 - figure_intensity`, copied from the native grayscale figure map.
  No premultiplication, exposure adjustment, generated imagery or text raster is
  applied. The exported PNG is verified against every source-derived RGBA byte.
- **Alpha is data, not opacity.** The shader reads `1 - alpha` as line intensity.
  RGB beneath zero alpha must be preserved. An ordinary opaque fallback image
  supplies alpha 1 and therefore contributes no constellation overlay.
- Reproduction: `python3 scripts/prepare-astronomy-galaxy.py STARS.exr FIGURES.tif`
- Runtime decoding preserves straight RGBA through the shared bounded worker.
  It retains the native 4K size where supported and downsamples to the observed
  GPU limit when needed. The prior faint-star JPEG remains a compatibility asset.
  NASA SVS usage and Gaia acknowledgement above also apply to this atlas.

## Mercury: observed monochrome MESSENGER mosaic

Credit: NASA / Johns Hopkins University Applied Physics Laboratory /
Carnegie Institution of Washington. The MESSENGER Dual Imaging System (MDIS)
wide- and narrow-angle cameras supplied the primary-mission mosaic in NASA
Photojournal PIA16298, *A World View*. The source reports more than 99.9% surface
coverage and a simple cylindrical projection.

- Source: https://science.nasa.gov/photojournal/a-world-view/
- Original JPEG: https://assets.science.nasa.gov/content/dam/science/psd/photojournal/pia/pia16/pia16298/PIA16298.jpg
- File: mercury-nasa-messenger.jpg (3060 × 1530, monochrome JPEG, 1,125,514 bytes,
  unchanged original)
- SHA256: 6a99105fd4bcf9649977b5f163db0303bfe07c48354bcc3f1bc69ccd9566a438

This is an observation-derived morphology mosaic, not a true-colour image or
photometrically calibrated albedo texture. Lighting and seams inherited from
the source remain visible; small dark polar gaps are not invented terrain.
JWM preserves the original north-up image and native longitude sequence. The
JPEG does not provide independently verified longitude-registration metadata;
the displayed prime-meridian phase is not an IAU rotation solution. Lambertian
display lighting over this mosaic can therefore include both its original
shading and the renderer's shading. No crater or colour detail was generated.

## Mars: observed Viking surface mosaic

Credit: NASA / JPL / USGS. NASA's 3D resource identifies this global colour map
as Viking imagery processed at the USGS. JPL's texture catalogue documents
the same Viking/USGS map family and the native 1440 × 720 grid.

- NASA source: https://science.nasa.gov/3d-resources/mars/
- Provenance: https://maps.jpl.nasa.gov/tmaps/mars.html
- Original JPEG: https://raw.githubusercontent.com/nasa/NASA-3D-Resources/master/Images%20and%20Textures/Mars/Mars.jpg
- Source Git blob: d60372df53b665e7fb05b4e1757d68b9152e6278
- File: mars-nasa-viking.jpg (1440 × 720 RGB JPEG, 972,896 bytes, unchanged original)
- SHA256: 12ec6bf02ebd42a246edc778cb2ce8c595b4d9f0892badf0bfff8abb2303c780

The source is a historical, processed colour mosaic for visualization, not
current surface conditions, dust, weather or a measured elevation model. JPL's
[texture catalogue notes](https://maps.jpl.nasa.gov/tmaps/) explain that its
display textures can include aesthetic processing and are not scientific
measurement products. Geographic features are observations; the rendered
colours and added illumination are not calibrated radiance.

The colour map stays north-up at its original resolution. The registration
check below supports east-increasing longitude centred on the prime meridian.
The JPEG alone does not establish an epoch-calibrated rotation.

## Mars relief

Credit: NASA / Mars Global Surveyor, Mars Orbiter Laser Altimeter (MOLA)
team, NASA Planetary Data System. The
[16 pixels per degree collection](https://pds.nasa.gov/ds-view/pds/viewCollection.jsp?identifier=urn%3Anasa%3Apds%3Amgs_mola_topography_derived%3Adata_meg016)
supplies topography relative to the Martian areoid. The gridded product
includes interpolation between ground tracks. The 120 m display step is
a storage choice, independent of the instrument's precision.

- Source [MEGT90N000EB](https://pds-geosciences.wustl.edu/mgs/urn-nasa-pds-mgs_mola_topography_derived/meg016/megt90n000eb.img) and [PDS4 label](https://pds-geosciences.wustl.edu/mgs/urn-nasa-pds-mgs_mola_topography_derived/meg016/megt90n000eb.xml)
- Source SHA256 `d18d9b9ab8c5516d02e157dd2cde0f1d0d160c21940e953ba22391269a545e7b`
- File `mars-nasa-mola.png` (5760 × 2880, single channel, 2,726,270 bytes)
- PNG SHA256 `fee3172fbc6023891aac34f772c65f16e95794a120bd2c4038c89fbceaeac42e`
- Decoded R8 SHA256 `2881281352367499e9236f55ebe92d07f567eb0b33f4581a0163ba87ad864c8f`

Read signed big-endian metres from north to south. Rotate longitude by
2880 columns to change 0…360° east into −180…180° east. Keep all samples.
Round each height to the nearest 120 m and add 72. The resulting codes
span 4…248. Code 255 is reserved.

As a registration check, average the raw heights in 4 × 4 cells to match
Viking. Compare the sum of absolute row and column gradients with that of
the greyscale mosaic. Excluding 106 rows at either pole and removing each
row's mean, circular correlation peaks at zero shift in both axes (0.346,
versus 0.049 after reversing longitude). The renderer tests check Olympus
Mons and Hellas independently.

Run from the repository root with NumPy and Pillow. Use the second command
to check every decoded value across different PNG compressor versions.

```sh
python3 scripts/prepare-astronomy-mars-relief.py /path/to/megt90n000eb.img
python3 scripts/prepare-astronomy-mars-relief.py /path/to/megt90n000eb.img --check
```

## Jupiter: observed Cassini cloud mosaic

Credit: NASA / JPL / Space Science Institute. NASA Photojournal PIA07782,
*Cassini's Best Maps of Jupiter (Cylindrical Map)*, combines 36 Cassini images
from 11–12 December 2000. The source used 750 nm near-infrared and 451 nm blue
filters to reconstruct a near-visible colour appearance. Its finest discernible
features are approximately 120 km; polar projection and haze reduce detail.

- Source: https://www.jpl.nasa.gov/images/pia07782-cassinis-best-maps-of-jupiter-cylindrical-map/
- Original JPEG: https://d2pn8kiwq2w21t.cloudfront.net/original_images/jpegPIA07782.jpg
- Original size: 3601 × 1801 RGB JPEG, 441,285 bytes
- Original SHA256: 6b835ddd8036ea9efd25def04f75aa60b69b096025a37eeae5e9b6978e0a2281
- File: jupiter-nasa-cassini.jpg (3600 × 1800 RGB JPEG, 1,293,216 bytes)
- File SHA256: 147a68a29590299a052d402cda76c29877ba5ebd4a6cab752aeb5e5166f507ec
- Derivation: Pillow 12.3.0 resamples the entire 3601 × 1801 grid once with
  Lanczos to 3600 × 1800, then encodes JPEG at quality 95, 4:4:4, optimized,
  non-progressive. No crop, flip, tone adjustment, sharpening or synthetic
  detail is applied. This small downsampling satisfies the globe decoder's
  exact 2:1 requirement.
- Reproduction: `python3 scripts/prepare-astronomy-jupiter.py SOURCE.jpg`

The source describes equal increments of planetocentric latitude and longitude
covering 180° latitude and 360° longitude. The odd original dimensions are
consistent with an inclusive grid. However, the first and last JPEG longitude
columns are similar rather than byte-identical, so this derivation does not
claim to delete an independently established duplicate endpoint. It resamples
the full image domain, preserves its native meridian orientation and does not
discard a row or column. The reconstruction remains a historical cloud map;
the Great Red Spot, storms, colours and cloud drift are not today's weather or
an IAU System III longitude observation at the selected playback date.

## Sources deliberately not promoted to measured maps

NASA hosting alone does not make a texture an observation. NASA's 3D
[Saturn resource](https://science.nasa.gov/3d-resources/saturn/) and its
[JPL provenance](https://maps.jpl.nasa.gov/tmaps/saturn.html) identify the
Don Davis map as fictional, including the storms. It is not bundled as an
observed Saturn map. Saturn's default cloud material and analytic rings are
explicit visual approximations. Venus radar surface data are likewise not a
visible-light view through its opaque clouds; no such map is silently used as
visible cloud colour. Venus, Saturn, Uranus and Neptune have restrained
scientific fallback materials unless a user supplies an appropriate image.
The Sun uses an analytic photosphere. Optional illustration mode may use
clearly described procedural detail.

## Analytic Solar System rendering

The visible-light rendering layers add no image assets or runtime downloads.
Observed maps above remain the preferred material inputs. Scientific
presentation also includes analytic optical effects; these are not additional
NASA/ESA imagery, measured terrain, current sunspots or a new storm catalogue.

The Sun's near-white photosphere, limb darkening and filtered generic granules
follow [NASA's description of the photosphere](https://solarscience.msfc.nasa.gov/surface.shtml).
Its pale limb glow has a separate enhanced display exposure, not measured
coronal brightness. Saturn's filtered radial ring bands use optical-depth
ranges and dimensions from the
[NASA ring fact sheet](https://nssdc.gsfc.nasa.gov/planetary/factsheet/satringfact.html);
angle-dependent reflection/transmission and mutual shadows remain analytic
approximations. Giant-planet oblateness uses the NASA polar/equatorial radii
listed in the [science notes](../../docs/astronomy-science.md#visible-light-geometry-and-lighting),
with matching rendering and CPU picking geometry.

The existing Earth cloud image supplies opacity on an independent shell.
Ocean reflection is constrained by a blue-colour heuristic from the existing
surface map, not a new water or roughness dataset. Nearby atmospheric colour
and density use at most six integration samples and are display approximations,
not spectral multiple scattering or weather observations. All layers are
composited in linear light before one display tone map. Separate Sun, planet
and sky exposure factors, together with compressed distances and enlarged
bodies, do not represent one calibrated camera exposure or a common physical
scale. Source image bytes and their derivations are documented above.

The Mercury, Mars and Jupiter maps above are installed, offline data. A missing
or rejected map uses the selected mode's fallback. User-supplied maps keep
their own provenance; catalogue credits describe the bundled defaults.

## Usage and installation

- NASA images and media usage guidance: https://www.nasa.gov/nasa-brand-center/images-and-media/
- JPL image usage guidance: https://www.jpl.nasa.gov/jpl-image-use-policy/

NASA imagery is generally available for informational use under that guidance;
third-party materials have their own restrictions. These NASA sources are credited
separately from JWM's software license. No NASA logo is included. NASA has not
reviewed, endorsed, or sponsored JWM or these independently rendered visualizations.

The repository bundles these images as data files. Source installs copy them with
this credit to /usr/local/share/jwm/astronomy/. Release archives keep the images and credit
inside each version's share/jwm/astronomy/ so rollback restores matching assets.
JWM never downloads these files at runtime and does not embed them in the binary.


## Observed deep-sky fields

`deep-sky-atlas.jpg` is a 4096 × 3072 RGB atlas with twelve independently framed
observed fields. Each image keeps its aspect ratio, has a padded cell and an
attached credit line. The display positions, image north angles, angular extents,
approximate distances, download URLs and original-byte SHA-256 values are recorded
in [deep-sky-catalog.json](deep-sky-catalog.json). This catalogue uses image-field
centres, which can differ from whole-object catalogue centres. Downloaded source
JPEGs are resized with Lanczos and packed without changing their image geometry.

ESA/Hubble images are [CC BY 4.0](https://esahubble.org/copyright/); the ESO field
uses [ESO's attribution terms](https://www.eso.org/public/outreach/copyright/).
The full image credits follow, separately from JWM's software license:

- [Orion Nebula / M42](https://esahubble.org/images/heic0601a/): NASA , ESA , M. Robberto ( Space Telescope Science Institute / ESA ) and the Hubble Space Telescope Orion Treasury Project Team
- [Lagoon Nebula / M8](https://esahubble.org/images/heic1808a/): NASA, ESA, STScI
- [Carina Nebula / NGC 3372](https://esahubble.org/images/heic0707a/): NASA , ESA , N. Smith (University of California, Berkeley), and The Hubble Heritage Team (STScI/AURA)
- [Eagle Nebula / M16](https://esahubble.org/images/heic1501a/): NASA , ESA/Hubble and the Hubble Heritage Team
- [Andromeda Galaxy / M31](https://esahubble.org/images/heic1502a/): NASA , ESA , J. Dalcanton (University of Washington, USA), B. F. Williams (University of Washington, USA), L. C. Johnson (University of Washington, USA), the PHAT team, and R. Gendler.
- [Triangulum Galaxy / M33](https://esahubble.org/images/heic1901a/): NASA, ESA, and M. Durbin, J. Dalcanton, and B. F. Williams (University of Washington)
- [Rosette Nebula / NGC 2237](https://www.eso.org/public/images/potw1847a/): ESO
- [Veil Nebula / NGC 6960](https://esahubble.org/images/heic1520a/): NASA, ESA, Hubble Heritage Team
- [Crab Nebula / M1](https://esahubble.org/images/heic0515a/): NASA , ESA and Allison Loll/Jeff Hester (Arizona State University). Acknowledgement: Davide De Martin ( ESA / Hubble )
- [Helix Nebula / NGC 7293](https://esahubble.org/images/heic0307a/): NASA , NOAO, ESA , the Hubble Helix Nebula Team, M. Meixner ( STScI ), and T.A. Rector (NRAO).
- [Horsehead Nebula / Barnard 33](https://esahubble.org/images/heic1307a/): NASA, ESA, and the Hubble Heritage Team ( AURA / STScI )
- [Bubble Nebula / NGC 7635](https://esahubble.org/images/heic1608a/): NASA, ESA, Hubble Heritage Team

Rebuild from separately downloaded `<id>.jpg` source files:

```sh
python3 scripts/prepare-astronomy-nebulae.py --source-dir /path/to/source-jpegs
python3 scripts/prepare-astronomy-nebulae.py --check
```

The script verifies every source checksum and generates the atlas, Rust physical
geometry and GLSL geometry from the same catalogue. The renderer decodes one
bounded atlas on its shared wallpaper worker and uploads one optional texture,
shared by all monitors. Camera/lens changes do not decode images again. Missing
or failed optional imagery retains the sky and locators; it does not borrow
another target's photograph. Distances represent approximate source estimates;
the planes do not infer the depth or internal structure of the photographed gas.
Andromeda uses [NASA's 2.5-million-ly reference](https://science.nasa.gov/mission/hubble/science/explore-the-night-sky/hubble-messier-catalog/messier-31/).
Rosette uses the [ESO article estimate of 4,700 ly](https://www.eso.org/public/images/b12/).
Helix uses 650 ly from its source article text, whose object-metadata table has a
conflicting value. All derivation/source records were checked on 2026-10-21.

## Constellation labels

The 88 constellation names, anchor points and initial framing in
`sky_catalog.rs` are adapted from Olaf Frohn's
[D3-Celestial data](https://github.com/ofrohn/d3-celestial/blob/master/data/constellations.json)
(SHA256 `ab4ae692027cbc042c0d6791a84456a65eb7c55656107fd00c58ff6e55d4d8b2`).
These equatorial coordinates place the text on the sky. They do not trace
IAU boundaries. The two parts of Serpens have separate labels. The lines
come from the NASA atlas described above. The following notice applies
to the D3-Celestial data.

```text
Copyright (c) 2015, Olaf Frohn
All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```
