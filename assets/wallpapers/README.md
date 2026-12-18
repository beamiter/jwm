# JWM wallpapers

| File | Title | Format |
| --- | --- | --- |
| [cloud-sea.png](cloud-sea.png) | 云海松晖 | Static PNG, 1672 × 941 |
| [cloud_sea_24h.heic](cloud_sea_24h.heic) | 云海昼夜 | Dynamic HEIC, 24 hourly frames at 1344 × 756 |
| [gemini_alpine_lake_24h.heic](gemini_alpine_lake_24h.heic) | 冰湖昼夜 | Dynamic HEIC, 24 hourly frames at 2720 × 1530 |

The [manifest](manifest.json) records dimensions, sizes and SHA-256 hashes.
[The generation prompt](prompts.json) describes the PNG. Both HEIC files
contain Apple `h24` schedules. JWM packed the cloud scene from 24 hourly JPEGs.
The lake is the original user-provided bundle.

Run `bash scripts/install-wallpapers.sh` from the project root to install all three
wallpapers in `~/.config/jwm/wallpapers/` or the absolute
`$XDG_CONFIG_HOME/jwm/wallpapers/` directory. The installer preserves personal
files and existing selections. Open **Alt+Ctrl+W** and highlight either HEIC to
[preview the day](../../docs/wallpaper.md#24-hour-dynamic-desktop).
