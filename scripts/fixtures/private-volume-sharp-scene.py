#!/usr/bin/env python3
"""Build a private sharp-thumb pair without touching a production checkout."""
from pathlib import Path
import sys

root, arm = Path(sys.argv[1]), sys.argv[2]
assert root.name in ("sharp-zero", "sharp-bent") and root.name == arm
base = {
    "src/backend/wayland_udev/compositor/render.rs": "97655a79217459bc0b975a96e7eab1046b39bfd5",
    "src/backend/wayland_udev/compositor/shaders.rs": "9fa341a128ee7f9b06edb7912a2bb48e6f16635f"
}
substitutions = [
    [
        "src/backend/wayland_udev/compositor/render.rs",
        "                    gw,\n                    gh,\n                    gh * 0.5,\n                    ui.chip,\n                    content_a,",
        "                    gw,\n                    gh,\n                    gh * 0.5,\n                    thumb_surface,\n                    content_a,"
    ],
    [
        "src/backend/wayland_udev/compositor/render.rs",
        "rail.as_ref().map(|(geom, _)| geom.ink_cutout)",
        "rail.as_ref().map(|(geom, _, _)| geom.ink_cutout)"
    ],
    [
        "src/backend/wayland_udev/compositor/render.rs",
        "let controls = [overlay.brightness_rail, overlay.volume_rail].map(|rail| {",
        "let controls = [(overlay.brightness_rail, false), (overlay.volume_rail, true)].map(|(rail, volume)| {"
    ],
    [
        "src/backend/wayland_udev/compositor/render.rs",
        "                let lens = ui.control_lens(geom.thumb[2], pressure)?;\n                Some((geom, lens))\n            });\n            for (geom, lens) in controls.iter().flatten() {",
        "                let mut lens = ui.control_lens(geom.thumb[2], pressure)?;\n                let sharp = volume && self.scene_texture != 0;\n                if sharp {\n                    // Negative refraction selects the raw scene's upright\n                    // orientation in this private diagnostic shader only.\n                    let bend = __BEND__;\n                    lens.glass.as_mut()?.refraction = -bend;\n                }\n                Some((geom, lens, sharp))\n            });\n            for (geom, lens, sharp) in controls.iter().flatten() {"
    ],
    [
        "src/backend/wayland_udev/compositor/render.rs",
        "                let [gx, gy, gw, gh] = geom.thumb;\n                self.ui_fill_surface(",
        "                let [gx, gy, gw, gh] = geom.thumb;\n                // This very panel forced a capture of the dimmed scene.\n                // Its raw scene copy is alive here; do not capture or blur again.\n                let blurred = self.glass_backdrop;\n                if *sharp {\n                    self.glass_backdrop = Some(self.scene_texture);\n                }\n                let mut thumb_surface = ui.chip;\n                if *sharp && !scene_linear && ui_theme::theme() == ui_theme::UiTheme::GlassDark {\n                    // Trial only: leave the broad card and label veil unchanged.\n                    thumb_surface[3] = thumb_surface[3].min(0.80);\n                    static REPORTED_DARK_TRIAL: std::sync::atomic::AtomicBool =\n                        std::sync::atomic::AtomicBool::new(false);\n                    if !REPORTED_DARK_TRIAL.swap(true, std::sync::atomic::Ordering::Relaxed) {\n                        log::info!(\"NATIVE_DARK_THUMB_TRIAL: bounded opacity applied\");\n                    }\n                    if crate::config::CONFIG.load().ui_density() < 0.9 {\n                        static REPORTED_COMPACT_GEOM: std::sync::atomic::AtomicBool =\n                            std::sync::atomic::AtomicBool::new(false);\n                        if !REPORTED_COMPACT_GEOM.swap(true, std::sync::atomic::Ordering::Relaxed) {\n                            log::info!(\"NATIVE_DARK_VOLUME_GEOM thumb={:?} track={:?}\", geom.thumb, geom.track);\n                        }\n                    }\n                }\n                self.ui_fill_surface("
    ],
    [
        "src/backend/wayland_udev/compositor/render.rs",
        "                );\n            }\n\n            // Text sections.\n            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, \"u_rect\");",
        "                );\n                self.glass_backdrop = blurred;\n            }\n\n            // Text sections.\n            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, \"u_rect\");"
    ],
    [
        "src/backend/wayland_udev/compositor/shaders.rs",
        "    vec2 sample_px = gl_FragCoord.xy\n                   + normal * (lens * u_refraction\n                               + thickness * u_refraction * 0.28);",
        "    bool sharp_scene = u_refraction < 0.0;\n    float bend = abs(u_refraction);\n    vec2 sample_px = gl_FragCoord.xy\n                   + normal * (lens * bend + thickness * bend * 0.28);"
    ],
    [
        "src/backend/wayland_udev/compositor/shaders.rs",
        "    vec2 backdrop_uv = vec2(sample_px.x, u_screen_size.y - sample_px.y) * inv_screen;",
        "    vec2 backdrop_uv = vec2(sample_px.x, sharp_scene ? sample_px.y\n                                                     : u_screen_size.y - sample_px.y) * inv_screen;"
    ]
]
bend = "0.000001" if arm == "sharp-zero" else "(lens.glass.as_ref()?.refraction * 3.0).min(geom.thumb[2] * 0.5)"
for name in base:
    file = root / name
    content = file.read_text()
    for path, old, new in substitutions:
        if name != path:
            continue
        assert content.count(old) == 1, (path, old)
        content = content.replace(old, new.replace("__BEND__", bend))
    file.write_text(content)
