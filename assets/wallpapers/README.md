# JWM wallpapers

| File | Title | Format |
| --- | --- | --- |
| [08-cloud-sea.png](08-cloud-sea.png) | 云海松晖 | Static PNG, 1672 × 941 |
| [gemini_alpine_lake_24h.heic](gemini_alpine_lake_24h.heic) | 冰湖昼夜 | Dynamic HEIC, 24 hourly frames at 2720 × 1530 |

The [manifest](manifest.json) records dimensions, sizes and SHA-256 hashes.
[The generation prompt](prompts.json) describes the PNG. The HEIC is the
original user-provided bundle with its embedded Apple `h24` schedule.

Run `bash scripts/install-wallpapers.sh` from the project root to install both
wallpapers in `~/.config/jwm/wallpapers/` or the absolute
`$XDG_CONFIG_HOME/jwm/wallpapers/` directory. The installer preserves personal
files and existing selections. Open **Alt+Ctrl+W** and highlight the HEIC to
[preview the day](../../docs/wallpaper.md#24-hour-dynamic-desktop).
