# Native Picture gray ICC acceptance

This adds an isolated X11 Picture test for the decoder change
`cacc99e5166e43df3815777c18ddbfa2a692926e`. The exact pre-optimization
reference is `4f0aa955865f1c900cbb8ccf8a9cd47a9ef6460e`, built separately
from the exact current Picture release binary with the same Rust 1.92
CI toolchain. The reference helper decodes only the private synthetic
PNG fixtures into dimensioned straight RGBA and is never installed.

The test uses a genuine LittleCMS D50 linear grayscale ICC profile.
It checks 4K L and LA actual visible X11 center pixels and reopens each
same-name replacement with a different known sRGB color. The independent
midtones (64→137, 128→188) are far from unconverted input. Disk caching
is disabled; the actual owner PID is checked before/after paint.
A separate LA source exercises the existing rotate/mirror/crop/export,
source digest and overwrite/stale-selection rejection sequence. Crop
extent, RGB and alpha must be byte-exact against the pre-optimization
decoder, not a tolerance over the exported data. The original ordinary
RGBA crop remains byte-exact and retains all its original assertions.

An offscreen check found a meaningful oracle distinction: LittleCMS
2.19 produced gray levels 6,12,19,25,31,37,43 for input 1..7 while the
sRGB curve and actual moxcms-produced levels were 13,22,28,34,38,42,46.
The native crop therefore uses the exact pinned reference decoder,
not LittleCMS as a universal byte oracle. Independent formula checks
still cover all 256 ramp levels against the reference; midtone and
alpha checks remain independent. Gray border detection requires a
complete rectangle, rejecting an incomplete or ambiguous rectangle
even if unrelated gray UI pixels exist.

## Actual local preflight (not GUI)

Official Rust 1.101.0, clean separate locked Release decoder builds
with the same reference helper: old binary SHA-256
`a237d40ba1b9cbf91067dc472e058c485f8bb84d9a5b7680708b811ac6b34ed3`;
new `d69df26e1388f0ce14c31a9158d85ba47450d54b64dcb6b166e93e55a7888032`.
An earlier shared-target build made identical binaries and is not used
as evidence. Both clean binaries yielded the exact same bytes for the
full ramp, crop-sized fixture and all four 4K fixtures:

| fixture | RGBA bytes | matching SHA-256 |
|---|---:|---|
| LA 256-level ramp | 1024 | af8592a239d962e1aa476a680b9b67c7aa93d3840f130c577bfde4d34b659d5a |
| LA 160x120 | 76800 | 023d369ec74ba1855e38faae6dc43e3d110a8e5adfc3c18c476e55ddd3ec2087 |
| L 4K 64 | 33177600 | d234f6cfe561ba3f445afec7e759610b8eb03727564df89b2a22096e786845b9 |
| L 4K 128 | 33177600 | fc417c45cb507907687782cca8e50defc5cc04e9a9ad8588b6d8e0e9a9b752c6 |
| LA 4K 64 | 33177600 | 25b74622b6c75c64a539c42793b97b6d334b998e506bc01a4c28177bbc775a6a |
| LA 4K 128 | 33177600 | 84b99f45c20acb71eebf9de5c187893d0f78564e63b8269261ae08dff79d9c48 |

Four Python fixture/oracle tests passed with the real baseline binary:
encoded Gray/LA, replacement, independent formula/alpha, rectangle
negative controls, exact crop color/alpha rejection. These are local
decoder/fixture results, not actual X11 rendering. The dedicated
workflow builds and executes actual native Picture in an isolated Xvfb
session; Wayland, physical display and native process memory
measurement remain separate.
