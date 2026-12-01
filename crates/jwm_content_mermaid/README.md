# Notes Mermaid worker

Pinned Mermaid Rust 0.3.1 and text-capable resvg render actual native-endian
premultiplied Cairo ARGB32. The Notes binary handles `--jwm-mermaid-worker`
before opening application/UI resources. Requests pass only text and physical
width over private pipes, never a note path. `/proc/self/exe` pins the process's
loaded executable even when its pathname has been replaced.

One worker slot is shared across the process. A cancelled, obsolete or expired
request is killed/reaped before its slot is released. The preview owns only its
current request receiver; old epoch results cannot populate a replacement
revision/width/scale cache. Source fallback remains visible until success.

Limits: 64 KiB input, five evaluated diagram families (flowchart, sequence,
class, ER, state), 256 nodes /512 edges, 2 MiB SVG, maximum 2048 physical width,
4096 height and 4M pixels. Interactive links/configuration/HTML-image SVG are
rejected. Worker address space is 512 MiB; CPU limit 2 seconds; no core/file
output; parent wall budget 3 seconds including slot wait. Both SVG image href
resolvers deny arbitrary strings and data URIs. Linux seccomp denies further
file opens, sockets, executable replacement and process/thread creation after
regular system fonts have been copied into bounded owned memory. This is a
focused denial policy, not a complete syscall allowlist or full Mermaid parity.

Installed regular DejaVu Sans/Serif and Noto Sans CJK SC are host font assets,
not bundled fonts. Rendering gracefully falls back to source when font/resource
preparation fails. Newly linked crate notices are preserved in
`licenses/notes-mermaid-LICENSES.txt` and the optional suite archive/installation.

Native regression routes: `scripts/test-native-apps.py --mermaid-only` and
`scripts/test-native-apps-wayland.py --mermaid-only --scale {1,2}`. They render
normal Notes previews, inspect actual pixels, navigate mixed text/diagram
scrolling and verify revision/cache/reset/source guards. The X11 route also
replaces only its owned executable fixture, then stops an owned renderer and
proves a normal source edit kills/reaps it without stale pixels or UI blocking.
