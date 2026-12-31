pub const VERTEX_SHADER: &str = r#"#version 330 core

uniform vec4 u_rect;       // x, y, w, h in pixels
uniform mat4 u_projection; // orthographic projection

out vec2 v_uv;

void main() {
    // Generate a fullscreen quad from gl_VertexID (0..3)
    vec2 pos = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    v_uv = pos; // GLX textures are Y-inverted (top-left origin matches screen coords)
    vec2 pixel = u_rect.xy + pos * u_rect.zw;
    gl_Position = u_projection * vec4(pixel, 0.0, 1.0);
}
"#;

// Sampled modal surfaces need the desktop filters after postprocessing.
// GL starts the foreground mask at false. All outputs are premultiplied.
macro_rules! panel_fragment {
    ($body:expr) => {
        panel_fragment!("", "", $body)
    };
    (projected, $body:expr) => {
        panel_fragment!(
            "uniform vec3 u_panel_projection;\n",
            r#"    if (u_panel_projection.x > 0.0) {
        float d = u_panel_projection.x == 3.0 ? c.g - c.b : c.r - c.g;
        c.gb = clamp(c.gb + d * u_panel_projection.yz, vec2(0.0), vec2(c.a));
    }
"#,
            $body
        )
    };
    ($uniform:literal, $projection:literal, $body:expr) => {
        concat!(
            r#"#version 330 core
uniform bvec2 u_panel_filters; // invert, grayscale
"#,
            $uniform,
            r#"
vec4 panel_color(vec4 c) {
"#,
            $projection,
            r#"    if (u_panel_filters.x) {
        c.rgb = vec3(c.a) - c.rgb;
    }
    if (u_panel_filters.y) {
        c.rgb = vec3(dot(c.rgb, vec3(0.2126, 0.7152, 0.0722)));
    }
    return c;
}
"#,
            $body
        )
    };
}

// Use the same rounded, cropped sample in the modal preview and the
// desktop. Keep the ordinary full-screen window shader byte-for-byte free
// of per-fragment accessibility checks.
macro_rules! window_fragment {
    ($output:literal) => {
        concat!(
            r#"
uniform sampler2D u_texture;
uniform float u_opacity; // 1.0 for RGB windows (force opaque), negative to use texture alpha
uniform float u_radius;  // corner radius in pixels (0 = sharp)
uniform vec2  u_size;    // window size in pixels (w, h)
uniform float u_dim;     // dim multiplier (1.0 = no dim, <1.0 = darken)
uniform float u_desat;   // desaturation toward luminance (0 = off, 1 = grayscale)
uniform vec4  u_uv_rect; // x, y, w, h in UV space
uniform float u_ripple_progress;  // 0.0 = start, 1.0 = done, <0 = inactive
uniform float u_ripple_amplitude; // UV distortion strength (0 = no ripple)
in vec2 v_uv;
out vec4 frag_color;

float rounded_rect_sdf(vec2 p, vec2 half_size, float r) {
    vec2 d = abs(p) - half_size + vec2(r);
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;
}

void main() {
    vec2 uv = u_uv_rect.xy + v_uv * u_uv_rect.zw;

    // Window-open ripple: radial UV distortion expanding from center
    if (u_ripple_amplitude > 0.0) {
        float t = clamp(u_ripple_progress, 0.0, 1.0);
        vec2 local = v_uv - vec2(0.5);
        vec2 pixel_delta = local * max(u_size, vec2(1.0));
        float extent = max(max(u_size.x, u_size.y), 1.0);
        float pixel_dist = length(pixel_delta);
        float dist = pixel_dist / extent;
        float wave_front = t * 0.72;
        float distance_to_wave = abs(dist - wave_front);
        float wave_envelope = 1.0 - smoothstep(0.0, 0.16, distance_to_wave);
        float time_envelope = sin(t * 3.14159265);
        float ring = sin((dist - wave_front) * 55.0)
                   * u_ripple_amplitude
                   * wave_envelope
                   * time_envelope;
        vec2 pixel_dir = pixel_dist > 0.001 ? pixel_delta / pixel_dist : vec2(0.0);
        vec2 uv_dir = pixel_dir * extent / max(u_size, vec2(1.0));
        uv += uv_dir * ring * u_uv_rect.zw;
        vec2 uv0 = u_uv_rect.xy;
        vec2 uv1 = uv0 + u_uv_rect.zw;
        uv = clamp(uv, min(uv0, uv1), max(uv0, uv1));
    }

    vec4 texel = texture(u_texture, uv);
    float layer_opacity = clamp(abs(u_opacity), 0.0, 1.0);
    float a = (u_opacity >= 0.0 ? 1.0 : texel.a) * layer_opacity;
    texel.rgb *= layer_opacity;

    // Rounded corners – must mask both alpha AND rgb for premultiplied-alpha
    // blending (GL_ONE, GL_ONE_MINUS_SRC_ALPHA), otherwise rgb bleeds through
    // at corners where alpha is zero.
    if (u_radius > 0.0) {
        vec2 pixel_pos = v_uv * u_size;
        vec2 center = u_size * 0.5;
        float dist = rounded_rect_sdf(pixel_pos - center, center, u_radius);
        // Screen-space AA width: u_size is the logical window size, so when
        // the quad is drawn scaled (expose/overview thumbnails, PiP,
        // open/close animations) a fixed ±1 local-pixel band lands narrower
        // or wider than one screen pixel. fwidth keeps the band exactly one
        // screen pixel at any scale.
        float aa_w = max(fwidth(dist), 0.5);
        float aa = 1.0 - smoothstep(-aa_w, aa_w, dist);
        a *= aa;
        texel.rgb *= aa;
    }

    // Inactive desaturation toward luminance. A linear per-channel mix, so
    // it commutes with the premultiplied alpha already folded into rgb.
    if (u_desat > 0.0) {
        float luma = dot(texel.rgb, vec3(0.2126, 0.7152, 0.0722));
        texel.rgb = mix(texel.rgb, vec3(luma), clamp(u_desat, 0.0, 1.0));
    }

    // The compositor uses premultiplied-alpha blending. Layer opacity must
    // therefore scale RGB and alpha together for both opaque and RGBA clients.
"#,
            $output,
            "\n}\n"
        )
    };
}

pub const FRAGMENT_SHADER: &str = concat!(
    "#version 330 core\n",
    window_fragment!("    frag_color = vec4(texel.rgb * u_dim, a);")
);

pub const FILTERED_PREVIEW_FRAGMENT_SHADER: &str = panel_fragment!(
    projected,
    window_fragment!("    frag_color = panel_color(vec4(texel.rgb * u_dim, a));")
);

/// Shadow quad: draws a soft rectangular shadow using SDF + gaussian falloff.
pub const SHADOW_VERTEX_SHADER: &str = concat!(
    "#version 330 core\n#define CLIENT_SHADOW\n",
    include_str!("../../../compositor_common/client_edges.vert")
);

pub const SHADOW_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform vec4  u_shadow_color;  // shadow RGBA
uniform vec2  u_size;          // window size in pixels
uniform float u_radius;        // corner radius (matches window)
uniform float u_spread;        // shadow blur spread in pixels
in vec2 v_uv;
out vec4 frag_color;

float rounded_rect_sdf(vec2 p, vec2 half_size, float r) {
    vec2 d = abs(p) - half_size + vec2(r);
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;
}

void main() {
    // The shadow quad is expanded by u_spread on each side, so the UV
    // range [0,1] maps to the expanded rect. Convert to pixel coords.
    vec2 expanded = u_size + 2.0 * u_spread;
    vec2 pixel_pos = v_uv * expanded;
    vec2 center = expanded * 0.5;
    // SDF relative to the inner (window) rect
    float dist = rounded_rect_sdf(pixel_pos - center, u_size * 0.5, u_radius);
    // Gaussian penumbra: model the rect edge blurred with sigma = spread / 3,
    // approximating the normal CDF with a logistic curve. Coverage is ~1 well
    // inside the rect, 0.5 at the rect edge, and decays smoothly outward —
    // a diffuse pool instead of a dark outline hugging the window.
    float sigma = max(u_spread, 1.0) / 3.0;
    float alpha = 1.0 / (1.0 + exp(1.702 * dist / sigma));
    // The quad clips at dist == u_spread; force an exact zero before the edge
    // so the cutoff can never show as a seam.
    alpha *= 1.0 - smoothstep(0.85, 1.0, dist / max(u_spread, 1.0));
    float final_alpha = u_shadow_color.a * alpha;
    frag_color = vec4(u_shadow_color.rgb * final_alpha, final_alpha);
}
"#;

// ---------------------------------------------------------------------------
// Dual Kawase blur shaders
// ---------------------------------------------------------------------------

/// Kawase downsample shader: samples 4 diagonal neighbours + center with offsets.
pub const BLUR_DOWN_VERTEX: &str = r#"#version 330 core

uniform vec4 u_rect; // x, y, w, h in pixels (fullscreen quad for blur pass)
uniform mat4 u_projection;
out vec2 v_uv;

void main() {
    vec2 pos = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    v_uv = pos;
    vec2 pixel = u_rect.xy + pos * u_rect.zw;
    gl_Position = u_projection * vec4(pixel, 0.0, 1.0);
}
"#;

pub const BLUR_DOWN_FRAGMENT: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform vec2 u_halfpixel; // 0.5 / texture_size
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec4 sum = texture(u_texture, v_uv) * 4.0;
    sum += texture(u_texture, v_uv - u_halfpixel);
    sum += texture(u_texture, v_uv + u_halfpixel);
    sum += texture(u_texture, v_uv + vec2(u_halfpixel.x, -u_halfpixel.y));
    sum += texture(u_texture, v_uv - vec2(u_halfpixel.x, -u_halfpixel.y));
    frag_color = sum / 8.0;
}
"#;

/// Kawase upsample shader: blends 8 neighbours to reconstruct blurred image.
pub const BLUR_UP_FRAGMENT: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform vec2 u_halfpixel;
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec4 sum = texture(u_texture, v_uv + vec2(-u_halfpixel.x * 2.0, 0.0));
    sum += texture(u_texture, v_uv + vec2(-u_halfpixel.x, u_halfpixel.y)) * 2.0;
    sum += texture(u_texture, v_uv + vec2(0.0, u_halfpixel.y * 2.0));
    sum += texture(u_texture, v_uv + vec2(u_halfpixel.x, u_halfpixel.y)) * 2.0;
    sum += texture(u_texture, v_uv + vec2(u_halfpixel.x * 2.0, 0.0));
    sum += texture(u_texture, v_uv + vec2(u_halfpixel.x, -u_halfpixel.y)) * 2.0;
    sum += texture(u_texture, v_uv + vec2(0.0, -u_halfpixel.y * 2.0));
    sum += texture(u_texture, v_uv + vec2(-u_halfpixel.x, -u_halfpixel.y)) * 2.0;
    frag_color = sum / 12.0;
}
"#;

// ---------------------------------------------------------------------------
// Box Blur shader (fast fallback for low-end hardware)
// ---------------------------------------------------------------------------

/// Box blur fragment shader: 3x3 uniform kernel, single pass
/// Much faster than Kawase but lower quality. Used when BlurQuality::Minimal.
pub const BOX_BLUR_FRAGMENT: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform vec2 u_halfpixel; // 0.5 / texture_size (reuse same uniform as Kawase)
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec4 sum = vec4(0.0);
    // 3x3 box kernel with equal weights
    for (int y = -1; y <= 1; y++) {
        for (int x = -1; x <= 1; x++) {
            sum += texture(u_texture, v_uv + vec2(x, y) * u_halfpixel);
        }
    }
    frag_color = sum / 9.0;
}
"#;

// ---------------------------------------------------------------------------
// Feature 1: Window border / outline shader
// ---------------------------------------------------------------------------

pub const BORDER_VERTEX_SHADER: &str = concat!(
    "#version 330 core\n",
    include_str!("../../../compositor_common/client_edges.vert")
);

pub const BORDER_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform vec4  u_border_color;  // border/glow RGBA
uniform vec2  u_size;          // outline quad size, or inner window size in glow mode
uniform float u_radius;        // corner radius (0 = sharp)
uniform float u_radius_top;    // radius of the top two corners
uniform float u_border_width;  // >=0: border width, <0: directional glow radius
uniform bool  u_solid_fill;    // capture scrim tiles: no AA at internal seams
in vec2 v_uv;
out vec4 frag_color;

// The top two corners carry their own radius so a panel can sit flush against
// the bar it drops out of: square where the two shapes meet, rounded below.
// Inside the rect the chosen radius cancels out of the expression — it reduces
// to max(|p.x| - half.x, |p.y| - half.y) — so the halves meet with no seam
// however far apart the two radii are.
float rounded_rect_sdf(vec2 p, vec2 half_size, float r_bottom, float r_top) {
    float r = p.y < 0.0 ? r_top : r_bottom;
    vec2 d = abs(p) - half_size + vec2(r);
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;
}

void main() {
    // Adjacent translucent scrim tiles must keep full coverage at their
    // shared edges. Rasterization already gives those edges one owner;
    // applying the border SDF's AA here would expose bright desktop seams.
    // Uniforms initialize to false, preserving every ordinary border draw.
    if (u_solid_fill) {
        frag_color = vec4(u_border_color.rgb * u_border_color.a, u_border_color.a);
        return;
    }

    if (u_border_width < 0.0) {
        float spread = max(-u_border_width, 0.001);
        vec2 expanded = u_size + vec2(2.0 * spread);
        vec2 pixel_pos = v_uv * expanded;
        vec2 center = expanded * 0.5;
        float dist = rounded_rect_sdf(pixel_pos - center, u_size * 0.5, u_radius, u_radius_top);
        float aa = max(fwidth(dist), 0.75);
        float outside = max(dist, 0.0);
        float normalized = outside / spread;
        float outside_mask = smoothstep(-aa, aa, dist);

        // Soft outer halo, explicitly faded to zero at the expanded quad edge.
        float halo = exp2(-4.0 * normalized * normalized) * outside_mask;
        halo *= 1.0 - smoothstep(0.72, 1.0, normalized);

        // A narrow luminous core leaves a crisp edge even when ordinary borders
        // are disabled. The later client draw covers its inner half.
        float core = 1.0 - smoothstep(0.0, aa * 1.75, abs(dist));
        core *= outside_mask;

        // Directional energy and two asymmetric hotspots reproduce the brighter
        // top/right and subtler lower-left neon treatment without a blur FBO.
        float directional = 0.42 + 0.36 * v_uv.x + 0.22 * (1.0 - v_uv.y);
        vec2 top_right_delta =
            (v_uv - vec2(0.82, 0.08)) / vec2(0.24, 0.18);
        vec2 lower_left_delta =
            (v_uv - vec2(0.08, 0.82)) / vec2(0.30, 0.26);
        float top_right = exp(-dot(top_right_delta, top_right_delta));
        float lower_left = exp(-dot(lower_left_delta, lower_left_delta));
        float energy = clamp(
            directional + 0.68 * top_right + 0.24 * lower_left,
            0.25,
            1.65
        );

        float glow_mask = max(halo, core * 0.85);
        float a = clamp(u_border_color.a * glow_mask * energy, 0.0, 1.0);
        frag_color = vec4(u_border_color.rgb * a, a);
        return;
    }

    vec2 pixel_pos = v_uv * u_size;
    vec2 center = u_size * 0.5;
    float dist = rounded_rect_sdf(pixel_pos - center, center, u_radius, u_radius_top);
    // The border is visible between -u_border_width and 0
    float outer = 1.0 - smoothstep(-1.0, 1.0, dist);
    float inner = 1.0 - smoothstep(-1.0, 1.0, dist + u_border_width);
    float border_mask = outer - inner;
    float a = u_border_color.a * border_mask;
    frag_color = vec4(u_border_color.rgb * a, a);  // premultiplied alpha
}
"#;

/// Two-color linear-gradient border ring for the focused window.
///
/// Same SDF ring mask as `BORDER_FRAGMENT_SHADER`'s positive-width branch,
/// but the color interpolates between `u_color_a` and `u_color_b` along
/// `u_gradient_angle` (radians; 0 = left→right, π/2 = top→bottom). Kept as a
/// dedicated program so the many other users of the plain border shader never
/// inherit stale gradient state.
pub const GRADIENT_BORDER_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform vec4  u_color_a;        // gradient start RGBA
uniform vec4  u_color_b;        // gradient end RGBA
uniform float u_gradient_angle; // radians
uniform vec2  u_size;           // outline quad size
uniform float u_radius;         // outer corner radius (0 = sharp)
uniform float u_radius_top;     // radius of the top two corners
uniform float u_border_width;   // ring thickness in pixels
in vec2 v_uv;
out vec4 frag_color;

// Split like the plain border program's, so a ring around a docked panel
// follows the card's square top corners instead of curving away from them.
float rounded_rect_sdf(vec2 p, vec2 half_size, float r_bottom, float r_top) {
    float r = p.y < 0.0 ? r_top : r_bottom;
    vec2 d = abs(p) - half_size + vec2(r);
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;
}

void main() {
    vec2 pixel_pos = v_uv * u_size;
    vec2 center = u_size * 0.5;
    float dist = rounded_rect_sdf(pixel_pos - center, center, u_radius, u_radius_top);
    float outer = 1.0 - smoothstep(-1.0, 1.0, dist);
    float inner = 1.0 - smoothstep(-1.0, 1.0, dist + u_border_width);
    float border_mask = outer - inner;

    // Project onto the gradient direction; the |dx|+|dy| norm maps the quad's
    // extreme corners to exactly t = 0 and t = 1 for every angle.
    vec2 dir = vec2(cos(u_gradient_angle), sin(u_gradient_angle));
    float t = 0.5 + dot(v_uv - vec2(0.5), dir) / (abs(dir.x) + abs(dir.y));
    vec4 col = mix(u_color_a, u_color_b, clamp(t, 0.0, 1.0));

    float a = col.a * border_mask;
    frag_color = vec4(col.rgb * a, a); // premultiplied alpha
}
"#;

/// Frosted-glass surface for JWM's own panels under the glass themes
/// (`appearance.ui_theme = "glass"` / `"glass-dark"` / `"aurora"`).
///
/// The quad samples `u_backdrop` — a Kawase-blurred copy of the frame captured
/// just before the overlays are drawn — in screen space, so the sheet shows the
/// desktop behind it rather than an opaque fill. Everything else here exists to
/// make that read as a *thick pane of glass* rather than a translucent
/// rectangle, which is the whole difference between Apple's material and a
/// plain backdrop blur:
///
/// * **Continuous corners.** The mask is a superellipse, not a circular
///   rounded rect, so curvature eases into the straight edges.
/// * **Edge refraction and interior thickness.** A beveled band drags the
///   backdrop outward along the surface normal, squeezing what lies beyond the
///   panel into its rim, while the body of the sheet adds the small constant
///   parallax of looking through a slab rather than a film.
/// * **Fresnel-weighted rim + inner glow.** Reflectance is reconstructed from
///   the bevel's own surface, so the hairline and the glow behind it brighten
///   where the glass is grazing and fade out over the flat face.
/// * **Real specular.** The bevel's rotating normal sweeps through the mirror
///   angle in the corner nearest the light, which is where a pane actually
///   glints, plus a broad soft lift over the face.
/// * **Chroma lift.** A blur averages color toward gray, so saturation is
///   pushed back up.
///
/// A little hash grain keeps the wide, smooth gradients from banding on 8-bit
/// outputs. Output is premultiplied, matching every other overlay program.
pub const GLASS_FRAGMENT_SHADER: &str = panel_fragment!(
    r#"

uniform sampler2D u_backdrop;      // blurred scene, full screen, GL-oriented
uniform vec2  u_screen_size;       // framebuffer size in pixels
uniform vec4  u_tint;              // veil over the backdrop: rgb + coverage
uniform vec2  u_size;              // sheet size in pixels
uniform float u_radius;            // corner radius in pixels
uniform float u_radius_top;        // radius of the top two corners
uniform float u_corner_exp;        // 2 = circular, ~4 = continuous (squircle)
uniform float u_saturation;        // chroma multiplier on the backdrop
uniform float u_luminance;         // brightness multiplier on the backdrop
uniform float u_bevel_width;       // beveled band inside the edge, pixels
uniform float u_refraction;        // how far the bevel drags the backdrop, px
uniform float u_rim_width;         // specular hairline width, pixels
uniform float u_rim_intensity;     // hairline strength
uniform vec3  u_rim_tint;          // hairline color
uniform float u_sheen;             // broad diagonal sheen across the face
uniform float u_edge_shade;        // bottom contact-shade strength
uniform float u_bar_frost;         // 1 = keep pixel-aligned bar interior fully frosted
uniform float u_grain;             // dither amplitude
uniform float u_alpha;             // fade envelope (toasts/OSD)
in vec2 v_uv;
out vec4 frag_color;

// Superellipse |x|^n + |y|^n = r^n in the corner quadrant. n == 2 reduces to
// the circular rounded rect every other program uses; higher n bulges the
// corner outward into Apple's continuous curvature, where the arc eases into
// the straight edge instead of meeting it at a visible tangent point.
//
// As in the border program the top two corners take their own radius, so a
// docked panel meets the bar with a straight edge and curves only below it.
float squircle_sdf(vec2 p, vec2 half_size, float r_bottom, float r_top, float n) {
    float r = p.y < 0.0 ? r_top : r_bottom;
    vec2 d = abs(p) - half_size + vec2(r);
    vec2 m = max(d, 0.0);
    float corner = pow(pow(m.x, n) + pow(m.y, n), 1.0 / n);
    return corner + min(max(d.x, d.y), 0.0) - r;
}

void main() {
    vec2 half_size = u_size * 0.5;
    float dist = squircle_sdf(v_uv * u_size - half_size, half_size, u_radius,
                              u_radius_top, max(u_corner_exp, 2.0));

    // Derivatives must be taken before any discard: once part of a quad is
    // killed, the neighbours' values are undefined.
    vec2 gradient = vec2(dFdx(dist), dFdy(dist));
    float gradient_len = length(gradient);
    // Outward surface normal in gl_FragCoord space (y up).
    vec2 normal = gradient_len > 1e-4 ? gradient / gradient_len : vec2(0.0);
    // Broad panels retain their deliberately soft silhouette. On a thin bar,
    // that +/-1.25-pixel ramp faded the last *interior* row (coverage 0.784 at
    // dist=-0.5), letting sharp wallpaper leak through beneath the bright rim.
    // A half-pixel half-width gives one screen pixel of AA: a pixel-aligned
    // interior row is fully frosted, while the curved silhouette stays smooth.
    // This changes coverage only; neither geometry nor the outside gap grows.
    float pixel_width = max(fwidth(dist), 0.0001);
    float aa_w = u_bar_frost > 0.5 ? pixel_width * 0.5
                                  : max(fwidth(dist) * 1.25, 0.75);

    float mask = 1.0 - smoothstep(-aa_w, aa_w, dist);
    if (mask <= 0.0) {
        discard;
    }

    // Bevel: 0 deep inside the sheet, 1 at the very edge. Squaring it keeps
    // the lensing concentrated in the last few pixels, the way the curvature
    // of a real chamfer does. `thickness` is its complement — the body of the
    // sheet, where the light path through the glass is longest.
    float bevel = smoothstep(-max(u_bevel_width, 1.0), 0.0, dist);
    float lens = bevel * bevel;
    float thickness = (1.0 - bevel) * (1.0 - bevel);

    // Refraction. The bevel walks the sample point outward along the normal so
    // content from beyond the edge is squeezed into it; the body adds a much
    // smaller constant displacement, the parallax of a slab of glass rather
    // than a film. Together they are what stops the panel reading as a decal
    // pasted onto the desktop.
    vec2 sample_px = gl_FragCoord.xy
                   + normal * (lens * u_refraction
                               + thickness * u_refraction * 0.28);
    // The Kawase chain hands its result back vertically mirrored: every
    // down/up pass renders through a Y-flipping ortho, and the chain always
    // runs an odd number of them (N down + N-1 up). Flip Y back here so the
    // sheet samples the pixels it actually covers.
    vec2 inv_screen = 1.0 / max(u_screen_size, vec2(1.0));
    vec2 backdrop_uv = vec2(sample_px.x, u_screen_size.y - sample_px.y) * inv_screen;
    // Two taps straddling that point along the normal. The backdrop is a
    // half-resolution chain, so a single refracted tap shimmers as the bent
    // sample walks across its texels; averaging the pair settles it for one
    // extra fetch.
    vec2 tap = normal * 0.6 * inv_screen;
    vec3 backdrop = 0.5 * (texture(u_backdrop, clamp(backdrop_uv + tap, 0.0, 1.0)).rgb
                         + texture(u_backdrop, clamp(backdrop_uv - tap, 0.0, 1.0)).rgb);
    // The blurred backdrop already went through the desktop filters. Undo
    // its inversion before mixing the tint and highlights. Gray is idempotent.
    if (u_panel_filters.x) {
        backdrop = vec3(1.0) - backdrop;
    }
    float luma = dot(backdrop, vec3(0.2126, 0.7152, 0.0722));
    backdrop = clamp(mix(vec3(luma), backdrop, u_saturation) * u_luminance, 0.0, 1.0);

    vec3 color = mix(backdrop, u_tint.rgb, clamp(u_tint.a, 0.0, 1.0));

    // Screen-space Fresnel. The face of the sheet looks straight back at the
    // viewer and only the bevel tilts away from it, so weighting the 2D normal
    // by the bevel reconstructs that surface in 3D — reflectance then varies
    // across the sheet instead of being one constant over the whole quad.
    vec3 N = normalize(vec3(normal * bevel, 0.85));
    float ndotv = N.z;
    float fresnel = 0.04 + 0.96 * pow(1.0 - ndotv, 3.0);
    // Schlick's term is physically small at these angles — 0.04 head-on, ~0.08
    // where the bevel is steepest — which is right for specular energy but far
    // too weak to use as a mask. Normalized against its own grazing value it
    // becomes the 0..1 edge weight the rim and the glow want.
    float fresnel_w = clamp((fresnel - 0.04) / 0.045, 0.0, 1.0);

    // Real specular rather than a flat diagonal wash: the bevel's normal
    // rotates through the mirror angle in the corner nearest the light, which
    // is exactly where a pane of glass catches a highlight. The face keeps a
    // broad, soft lift toward the same light — the diffuse half of it.
    vec2 light = normalize(vec2(-0.55, 0.83));
    float spec = pow(max(dot(normal, light), 0.0), 48.0)
               * (0.35 + 0.65 * fresnel) * bevel;
    float face = 1.0 - clamp((v_uv.x + v_uv.y) * 0.5, 0.0, 1.0);
    face *= face;
    color += vec3(u_sheen * (spec * 2.5 + face * (0.55 + 0.45 * fresnel_w)));

    // The bevel is thicker glass, so it carries a soft inner glow, strongest
    // where the surface is most grazing.
    color += u_rim_tint * (lens * u_rim_intensity * 0.30 * (0.35 + 0.65 * fresnel_w));

    // Rim hairline around the whole perimeter. Taking |dot| with the light
    // direction lights both the edge facing the light and the one facing away
    // from it — the two opposed highlights that read unmistakably as a pane.
    // The ramp is wider than the nominal width and no longer squared: a thick
    // edge's highlight decays gradually instead of ending in one hard pixel.
    float rim = smoothstep(-max(u_rim_width, 0.5) * 1.35, 0.0, dist);
    rim *= 0.35 + 0.65 * rim;
    float facing = abs(dot(normal, light));
    color += u_rim_tint * (rim * u_rim_intensity * (0.45 + 0.55 * facing)
                                                 * (0.55 + 0.45 * fresnel_w));

    // Contact shade along the bottom edge keeps the sheet seated.
    color -= vec3(u_edge_shade * bevel * v_uv.y);

    // Cheap hash dither; ±half a step is enough to break up banding.
    float noise = fract(sin(dot(gl_FragCoord.xy, vec2(12.9898, 78.233))) * 43758.5453);
    color += vec3((noise - 0.5) * u_grain);

    float a = clamp(u_alpha, 0.0, 1.0) * mask;
    frag_color = panel_color(vec4(clamp(color, 0.0, 1.0) * a, a));
}
"#
);

// ---------------------------------------------------------------------------
// Feature 9 & 10: Post-processing shader (color temperature, invert, filters)
// ---------------------------------------------------------------------------

pub const POSTPROCESS_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform float u_color_temp;    // color temperature shift: 0.0=neutral, <0=cool, >0=warm (range ~ -1..1)
uniform float u_saturation;    // saturation multiplier: 1.0=normal, 0.0=grayscale, >1.0=vivid
uniform float u_brightness;    // brightness multiplier: 1.0=normal
uniform float u_contrast;      // contrast multiplier: 1.0=normal
uniform int   u_invert;        // 1 = invert colors, 0 = normal
uniform int   u_grayscale;     // 1 = force grayscale (accessibility), 0 = normal
in vec2 v_uv;
out vec4 frag_color;

void main() {
    // FBO textures have Y=0 at bottom, flip to match top-left-origin scene
    vec2 uv = vec2(v_uv.x, 1.0 - v_uv.y);
    vec4 c = texture(u_texture, uv);

    // Invert
    if (u_invert == 1) {
        c.rgb = 1.0 - c.rgb;
    }

    // Grayscale
    if (u_grayscale == 1) {
        float lum = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
        c.rgb = vec3(lum);
    }

    // Saturation
    float lum = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
    c.rgb = mix(vec3(lum), c.rgb, u_saturation);

    // Brightness
    c.rgb *= u_brightness;

    // Contrast
    c.rgb = (c.rgb - 0.5) * u_contrast + 0.5;

    // Color temperature (shift red/blue)
    if (u_color_temp != 0.0) {
        float t = u_color_temp;
        c.r += t * 0.1;
        c.b -= t * 0.1;
        c.rgb = clamp(c.rgb, 0.0, 1.0);
    }

    frag_color = c;
}
"#;

// ---------------------------------------------------------------------------
// Feature 11: Debug HUD shader (text rendering via simple bitmap digits)
// ---------------------------------------------------------------------------

pub const HUD_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform vec4  u_bg_color; // background color for HUD panel
uniform vec2  u_size;     // panel size in pixels
in vec2 v_uv;
out vec4 frag_color;

void main() {
    // Simple semi-transparent background panel
    float alpha = u_bg_color.a;
    // Slight rounded corners for the panel
    vec2 pixel_pos = v_uv * u_size;
    vec2 center = u_size * 0.5;
    vec2 d = abs(pixel_pos - center) - center + vec2(4.0);
    float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - 4.0;
    float mask = 1.0 - smoothstep(-1.0, 1.0, dist);
    float final_alpha = alpha * mask;
    frag_color = vec4(u_bg_color.rgb * final_alpha, final_alpha);
}
"#;

// ---------------------------------------------------------------------------
// Screenshot annotation lines
// ---------------------------------------------------------------------------

/// A line vertex shader intentionally consumes the submitted positions.
///
/// The compositor's regular/HUD vertex shader generates a quad from
/// `gl_VertexID`, which is correct for panels but makes `GL_LINES` annotation
/// geometry collapse into HUD-quad coordinates.
pub const LINE_VERTEX_SHADER: &str = r#"#version 330 core

uniform mat4 u_projection;

layout(location = 0) in vec2 a_position;

void main() {
    gl_Position = u_projection * vec4(a_position, 0.0, 1.0);
}
"#;

pub const LINE_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform vec4 u_color;

out vec4 frag_color;

void main() {
    frag_color = vec4(u_color.rgb * u_color.a, u_color.a);
}
"#;

// ---------------------------------------------------------------------------
// Feature 11b: HUD text overlay (pre-rasterized bitmap font texture)
// ---------------------------------------------------------------------------

macro_rules! hud_text_fragment {
    () => {
        r#"

uniform sampler2D u_texture;
uniform float u_opacity; // layer opacity for fading text (set 1.0 for static)
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec4 texel = texture(u_texture, v_uv);
    float a = texel.a * clamp(u_opacity, 0.0, 1.0);
    // Output premultiplied alpha for GL_ONE, GL_ONE_MINUS_SRC_ALPHA blending
    frag_color = panel_color(vec4(texel.rgb * a, a));
}
"#
    };
}

pub const HUD_TEXT_FRAGMENT_SHADER: &str = panel_fragment!(hud_text_fragment!());
pub const FILTERED_HUD_TEXT_FRAGMENT_SHADER: &str =
    panel_fragment!(projected, hud_text_fragment!());

// ---------------------------------------------------------------------------
// Tag-switch transition shader
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Portal (iris wipe) transition shader
// ---------------------------------------------------------------------------

pub const PORTAL_FRAGMENT_SHADER: &str = r#"#version 330 core
uniform sampler2D u_texture;
uniform float u_progress;    // 0.0 to 1.0
uniform float u_glow;        // glow intensity at edge
uniform vec2 u_center;       // center of portal in UV space (0.5, 0.5)
uniform vec4 u_uv_rect;
uniform vec4 u_rect;         // target rectangle in pixels
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec2 uv = u_uv_rect.xy + v_uv * u_uv_rect.zw;
    // Flip Y for FBO texture
    uv.y = u_uv_rect.y + (1.0 - v_uv.y) * u_uv_rect.w;
    vec4 texel = texture(u_texture, uv);

    // Measure in pixels, then normalize by the farthest corner. This keeps the
    // iris circular on ultrawide and portrait outputs.
    vec2 diff = v_uv - u_center;
    float max_dist = max(length(u_rect.zw) * 0.5, 1.0);
    float dist = length(diff * u_rect.zw) / max_dist;

    float radius = clamp(u_progress, 0.0, 1.0);

    // Smooth edge
    float edge_width = max(2.0 / max_dist, 0.015 + 0.02 * (1.0 - radius));
    float mask = smoothstep(radius - edge_width, radius, dist);

    // Glow ring at the edge
    float ring = (1.0 - smoothstep(radius, radius + edge_width, dist)) *
                 smoothstep(radius - edge_width * 2.0, radius - edge_width, dist);
    vec3 glow_color = vec3(0.4, 0.6, 1.0) * u_glow * ring * 2.0;

    // Old scene visible where mask > 0
    frag_color = vec4(texel.rgb + glow_color, texel.a * mask);
}
"#;

pub const TRANSITION_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform float u_opacity; // 1.0 = fully visible old scene, 0.0 = gone
uniform vec4 u_uv_rect;  // x, y, w, h in texture UV space
in vec2 v_uv;
out vec4 frag_color;

void main() {
    // Snapshot comes from an FBO texture, whose Y direction is opposite to
    // the GLX window textures used in the main compositor pass.
    vec2 uv = vec2(
        u_uv_rect.x + v_uv.x * u_uv_rect.z,
        u_uv_rect.y + (1.0 - v_uv.y) * u_uv_rect.w
    );
    vec4 texel = texture(u_texture, uv);
    frag_color = vec4(texel.rgb, texel.a * u_opacity);
}
"#;

// ---------------------------------------------------------------------------
// Screen edge glow shader
// ---------------------------------------------------------------------------

pub const EDGE_GLOW_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform vec4  u_glow_color;     // glow RGBA
uniform float u_glow_width;     // glow width in pixels
uniform vec2  u_mouse;          // mouse position in pixels
uniform vec2  u_screen_size;    // screen dimensions
uniform float u_time;           // reserved
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec2 pixel = v_uv * u_screen_size;

    float dist_left   = pixel.x;
    float dist_right  = u_screen_size.x - pixel.x;
    float dist_top    = pixel.y;
    float dist_bottom = u_screen_size.y - pixel.y;

    float mouse_dist_left   = u_mouse.x;
    float mouse_dist_right  = u_screen_size.x - u_mouse.x;
    float mouse_dist_top    = u_mouse.y;
    float mouse_dist_bottom = u_screen_size.y - u_mouse.y;
    float mouse_min = min(min(mouse_dist_left, mouse_dist_right), min(mouse_dist_top, mouse_dist_bottom));

    // Only glow on the edge closest to the mouse
    float edge_dist = u_glow_width;
    if (mouse_min < u_glow_width) {
        if (mouse_min == mouse_dist_left)        edge_dist = dist_left;
        else if (mouse_min == mouse_dist_right)   edge_dist = dist_right;
        else if (mouse_min == mouse_dist_top)     edge_dist = dist_top;
        else                                      edge_dist = dist_bottom;
    }

    float alpha = 1.0 - smoothstep(0.0, u_glow_width, edge_dist);
    alpha *= alpha;

    float mouse_factor = 1.0 - smoothstep(0.0, u_glow_width, mouse_min);
    alpha *= mouse_factor;

    float final_a = u_glow_color.a * alpha;
    frag_color = vec4(u_glow_color.rgb * final_a, final_a);
}
"#;

// ---------------------------------------------------------------------------
// Advanced post-process shader (magnifier/accessibility/HDR)
// ---------------------------------------------------------------------------

pub const ADVANCED_POSTPROCESS_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform float u_color_temp;
uniform float u_saturation;
uniform float u_brightness;
uniform float u_contrast;
uniform int   u_invert;
uniform int   u_grayscale;
// Magnifier uniforms
uniform int   u_magnifier_enabled;
uniform vec2  u_magnifier_center;  // normalized [0,1] screen coords
uniform float u_magnifier_radius;  // radius in physical pixels
uniform float u_magnifier_zoom;    // zoom factor (e.g. 2.0)
uniform vec4  u_rect;              // fullscreen target; zw = pixel dimensions
// Colorblind correction uniform
uniform int   u_colorblind_mode;   // 0=none, 1=deuteranopia, 2=protanopia, 3=tritanopia
// HDR tone mapping uniforms
uniform int   u_hdr_enabled;           // 0=off, 1=on
uniform float u_hdr_peak_nits;         // Target display peak luminance (400-1000 nits)
uniform int   u_tone_mapping_method;   // 0=none, 1=Reinhard, 2=ACES
uniform int   u_eotf_mode;            // 0=sRGB gamma, 1=PQ (ST2084), 2=HLG
uniform int   u_output_colorspace;    // 0=BT.709/sRGB, 1=BT.2020
in vec2 v_uv;
out vec4 frag_color;

void main() {
    // FBO textures have Y=0 at bottom, but scene was rendered with top-left-origin
    // projection, so flip V to correct the vertical orientation.
    vec2 uv = vec2(v_uv.x, 1.0 - v_uv.y);
    vec2 sample_uv = uv;

    // Magnifier effect
    if (u_magnifier_enabled == 1) {
        vec2 diff = uv - u_magnifier_center;
        float dist = length(diff * u_rect.zw);
        if (dist < u_magnifier_radius) {
            // Zoom into the area around the center
            sample_uv = u_magnifier_center + diff / u_magnifier_zoom;
        }
    }

    vec4 c = texture(u_texture, sample_uv);

    // Colorblind correction (Daltonization) — applied before other color adjustments
    if (u_colorblind_mode > 0) {
        // Convert to LMS (Hunt-Pointer-Estevez matrix)
        mat3 rgb_to_lms = mat3(
            0.31399022, 0.15537241, 0.01775239,
            0.63951294, 0.75789446, 0.10944209,
            0.04649755, 0.08670142, 0.87256922
        );
        mat3 lms_to_rgb = mat3(
            5.47221206, -1.1252419, 0.02980165,
            -4.6419601, 2.29317094, -0.19318073,
            0.16963708, -0.1678952, 1.16364789
        );

        vec3 lms = rgb_to_lms * c.rgb;
        vec3 sim_lms = lms;

        // Project in this matrix's own LMS coordinates. For L and M,
        // n = cross(LMS(white), LMS(blue)); for S use LMS(red) in
        // place of blue. Solving dot(n, projected) = 0 for the missing
        // channel preserves the neutral axis, including middle gray.
        if (u_colorblind_mode == 1) { // Deuteranopia
            sim_lms.y = 0.95130920 * lms.x + 0.04866992 * lms.z;
        } else if (u_colorblind_mode == 2) { // Protanopia
            sim_lms.x = 1.05118294 * lms.y - 0.05116099 * lms.z;
        } else if (u_colorblind_mode == 3) { // Tritanopia
            sim_lms.z = -0.86744736 * lms.x + 1.86727089 * lms.y;
        }

        vec3 sim_rgb = lms_to_rgb * sim_lms;
        vec3 error = c.rgb - sim_rgb;

        // Redistribute error to remaining channels
        c.r += error.r * 0.0;
        c.g += error.r * 0.7 + error.g * 1.0;
        c.b += error.r * 0.7 + error.b * 1.0;
        c.rgb = clamp(c.rgb, 0.0, 1.0);
    }

    // Invert
    if (u_invert == 1) {
        c.rgb = 1.0 - c.rgb;
    }

    // Grayscale
    if (u_grayscale == 1) {
        float lum = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
        c.rgb = vec3(lum);
    }

    // Saturation
    float lum = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
    c.rgb = mix(vec3(lum), c.rgb, u_saturation);

    // Brightness
    c.rgb *= u_brightness;

    // Contrast
    c.rgb = (c.rgb - 0.5) * u_contrast + 0.5;

    // Color temperature (shift red/blue)
    if (u_color_temp != 0.0) {
        float t = u_color_temp;
        c.r += t * 0.1;
        c.b -= t * 0.1;
        c.rgb = clamp(c.rgb, 0.0, 1.0);
    }

    // HDR pipeline: linearize → nits → tone map → gamut → encode EOTF
    if (u_hdr_enabled == 1) {
        // Reference luminance of SDR white. Step 2 scales the source content
        // by it, so the SDR encode in step 5 has to divide by the same value:
        // dividing by the display peak instead left the whole screen at
        // (SDR_WHITE_NITS / peak) ^ (1/2.2) of its brightness — with the
        // default 400-nit peak, simply enabling HDR on an SDR display dimmed
        // everything, wallpaper included, to under half, with no way to
        // brighten it back short of turning HDR off.
        const float SDR_WHITE_NITS = 80.0;

        // Step 1: Linearize from sRGB gamma (SDR source content)
        c.rgb = pow(c.rgb, vec3(2.2));

        // Step 2: Scale to absolute nits
        c.rgb *= SDR_WHITE_NITS;

        // Step 3: Tone mapping to display peak luminance
        if (u_tone_mapping_method == 1) {
            // Reinhard per-channel, normalized to peak nits
            c.rgb = c.rgb * (1.0 + c.rgb / (u_hdr_peak_nits * u_hdr_peak_nits))
                  / (1.0 + c.rgb / u_hdr_peak_nits);
        } else if (u_tone_mapping_method == 2) {
            // ACES filmic (Narkowicz 2015), input/output in [0,1] range
            vec3 x = c.rgb / u_hdr_peak_nits;
            const float a = 2.51;
            const float b = 0.03;
            const float cc = 2.43;
            const float d = 0.59;
            const float e = 0.14;
            c.rgb = clamp((x * (a * x + b)) / (x * (cc * x + d) + e), 0.0, 1.0) * u_hdr_peak_nits;
        }
        // else: method 0 = no tone mapping, pass through

        // Step 4: BT.2020 gamut conversion (from BT.709 linear)
        if (u_output_colorspace == 1) {
            const mat3 bt709_to_bt2020 = mat3(
                0.6274, 0.0691, 0.0164,
                0.3293, 0.9195, 0.0880,
                0.0433, 0.0113, 0.8956
            );
            c.rgb = bt709_to_bt2020 * c.rgb;
        }

        // Step 5: Encode with output EOTF
        if (u_eotf_mode == 1) {
            // PQ (ST2084) OETF: linear nits → PQ [0,1]
            const float m1 = 0.1593017578125;
            const float m2 = 78.84375;
            const float c1 = 0.8359375;
            const float c2 = 18.8515625;
            const float c3 = 18.6875;
            vec3 Y = clamp(c.rgb / 10000.0, 0.0, 1.0);
            vec3 Ym1 = pow(Y, vec3(m1));
            c.rgb = pow((c1 + c2 * Ym1) / (1.0 + c3 * Ym1), vec3(m2));
        } else if (u_eotf_mode == 2) {
            // HLG OETF (BT.2100)
            vec3 nrm = c.rgb / 1000.0; // normalize to [0,1] for 1000-nit reference
            vec3 lo = sqrt(3.0 * nrm);
            const float a = 0.17883277;
            const float b_hlg = 0.28466892;
            const float c_hlg = 0.55991073;
            vec3 hi = a * log(12.0 * nrm - b_hlg) + c_hlg;
            c.rgb = mix(lo, hi, step(vec3(1.0/12.0), nrm));
        } else {
            // sRGB gamma encode (SDR display, reduced banding from 10-bit
            // internal). Undoes step 2 exactly, so an HDR pass with no tone
            // curve is an identity rather than a dimmer.
            c.rgb = clamp(c.rgb / SDR_WHITE_NITS, 0.0, 1.0);
            c.rgb = pow(c.rgb, vec3(1.0 / 2.2));
        }
    }

    // Magnifier border ring
    if (u_magnifier_enabled == 1) {
        vec2 diff = uv - u_magnifier_center;
        float dist = length(diff * u_rect.zw);
        float ring = abs(dist - u_magnifier_radius);
        float ring_width = 2.0;
        float ring_alpha = 1.0 - smoothstep(0.0, ring_width, ring);
        c.rgb = mix(c.rgb, vec3(0.8, 0.8, 0.8), ring_alpha * 0.8);
    }

    frag_color = c;
}
"#;

// ---------------------------------------------------------------------------
// Window 3D tilt vertex shader
// ---------------------------------------------------------------------------

pub const TILT_VERTEX_SHADER: &str = r#"#version 330 core

uniform vec4  u_rect;        // x, y, w, h in pixels
uniform mat4  u_projection;  // orthographic projection
uniform vec2  u_tilt;        // tilt angles (x, y) in radians
uniform float u_perspective; // viewer distance in pixels
uniform int   u_grid_size;   // grid subdivisions (e.g. 8)

out vec2 v_uv;
out vec3 v_normal;   // surface normal after rotation

void main() {
    int grid = u_grid_size;
    int quad_id = gl_VertexID / 6;
    int vert_in_quad = gl_VertexID % 6;
    int col = quad_id % grid;
    int row = quad_id / grid;

    // Two triangles per quad: (0,1,2) and (2,1,3) = 6 vertices
    int dx, dy;
    if (vert_in_quad == 0)      { dx = 0; dy = 0; }
    else if (vert_in_quad == 1) { dx = 1; dy = 0; }
    else if (vert_in_quad == 2) { dx = 0; dy = 1; }
    else if (vert_in_quad == 3) { dx = 0; dy = 1; }
    else if (vert_in_quad == 4) { dx = 1; dy = 0; }
    else                        { dx = 1; dy = 1; }

    float fx = float(col + dx) / float(grid);
    float fy = float(row + dy) / float(grid);
    v_uv = vec2(fx, fy);

    // Center-relative position in pixels
    vec2 pixel = u_rect.xy + vec2(fx, fy) * u_rect.zw;
    vec2 center = u_rect.xy + u_rect.zw * 0.5;
    vec2 rel = pixel - center;

    // 3D rotation: Rx(tilt.x) * Ry(tilt.y)
    float sx = sin(u_tilt.x), cx = cos(u_tilt.x);
    float sy = sin(u_tilt.y), cy = cos(u_tilt.y);

    vec3 p = vec3(rel, 0.0);
    // Rotate around X axis (tilt from mouse Y)
    p = vec3(p.x,
             p.y * cx - p.z * sx,
             p.y * sx + p.z * cx);
    // Rotate around Y axis (tilt from mouse X)
    p = vec3(p.x * cy - p.z * sy,
             p.y,
             p.x * sy + p.z * cy);

    // Perspective projection
    float d = u_perspective;
    float scale = clamp(
        d / max(d - p.z, max(d * 0.1, 1.0)),
        0.4,
        2.5
    );
    vec2 projected = center + p.xy * scale;

    // Rotated normal (original face normal is [0,0,1])
    v_normal = vec3(-sy * cx, -sx, cx * cy);

    gl_Position = u_projection * vec4(projected, 0.0, 1.0);
}
"#;

pub const TILT_FRAGMENT_SHADER: &str = r#"#version 330 core

uniform sampler2D u_texture;
uniform float u_opacity;
uniform float u_radius;
uniform vec2  u_size;
uniform float u_dim;
uniform vec4  u_uv_rect;
uniform vec2  u_light_dir; // light direction in screen space (normalized 2D)

in vec2 v_uv;
in vec3 v_normal;
out vec4 frag_color;

float rounded_rect_sdf(vec2 p, vec2 half_size, float r) {
    vec2 d = abs(p) - half_size + vec2(r);
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;
}

void main() {
    vec2 uv = u_uv_rect.xy + v_uv * u_uv_rect.zw;
    vec4 texel = texture(u_texture, uv);
    float layer_opacity = clamp(abs(u_opacity), 0.0, 1.0);
    float a = (u_opacity >= 0.0 ? 1.0 : texel.a) * layer_opacity;
    texel.rgb *= layer_opacity;

    // Rounded corners
    if (u_radius > 0.0) {
        vec2 pixel_pos = v_uv * u_size;
        vec2 center = u_size * 0.5;
        float dist = rounded_rect_sdf(pixel_pos - center, center, u_radius);
        float aa = 1.0 - smoothstep(-1.0, 1.0, dist);
        a *= aa;
        texel.rgb *= aa;
    }

    // Specular highlight (Blinn-Phong)
    vec3 N = normalize(v_normal);
    vec3 L = normalize(vec3(u_light_dir, 0.5));
    vec3 V = vec3(0.0, 0.0, 1.0);
    vec3 H = normalize(L + V);
    float spec = pow(max(dot(N, H), 0.0), 48.0) * 0.15;

    // Edge darkening: fragments angled away from viewer get slightly darker
    float facing = max(dot(N, V), 0.0);
    float edge_darken = mix(0.82, 1.0, facing);

    vec3 color = texel.rgb * u_dim * edge_darken + vec3(spec * a);
    frag_color = vec4(color, a);
}
"#;

// ---------------------------------------------------------------------------
// Wobbly windows vertex shader (NxN grid with corner offsets)
// ---------------------------------------------------------------------------

pub const WOBBLY_VERTEX_SHADER: &str = r#"#version 330 core

uniform vec4 u_rect;               // x, y, w, h in pixels
uniform mat4 u_projection;
uniform vec2 u_grid_offsets[225];  // up to 15x15 grid node offsets
uniform int  u_grid_n;             // nodes per axis (grid_size + 1)

out vec2 v_uv;

void main() {
    int grid = u_grid_n - 1;      // quads per axis
    int quad_id = gl_VertexID / 6;
    int vert_in_quad = gl_VertexID % 6;

    int col = quad_id % grid;
    int row = quad_id / grid;

    // Two triangles per quad: (0,1,2) and (2,1,3)
    int dx, dy;
    if (vert_in_quad == 0)      { dx = 0; dy = 0; }
    else if (vert_in_quad == 1) { dx = 1; dy = 0; }
    else if (vert_in_quad == 2) { dx = 0; dy = 1; }
    else if (vert_in_quad == 3) { dx = 0; dy = 1; }
    else if (vert_in_quad == 4) { dx = 1; dy = 0; }
    else                        { dx = 1; dy = 1; }

    int node_col = col + dx;
    int node_row = row + dy;

    float fx = float(node_col) / float(grid);
    float fy = float(node_row) / float(grid);
    v_uv = vec2(fx, fy);

    // Direct grid node lookup — no bilinear interpolation needed
    vec2 offset = u_grid_offsets[node_row * u_grid_n + node_col];

    vec2 pixel = u_rect.xy + vec2(fx, fy) * u_rect.zw + offset;
    gl_Position = u_projection * vec4(pixel, 0.0, 1.0);
}
"#;

// ---------------------------------------------------------------------------
// Particle effect shaders
// ---------------------------------------------------------------------------

pub const PARTICLE_VERTEX_SHADER: &str = r#"#version 330 core

layout(location = 0) in vec2 a_position;
layout(location = 1) in vec4 a_color;
layout(location = 2) in float a_life; // 0.0 = dead, 1.0 = full life

uniform mat4 u_projection;
uniform float u_point_size;

out vec4 v_color;
out float v_life;

void main() {
    v_color = a_color;
    v_life = a_life;
    gl_Position = u_projection * vec4(a_position, 0.0, 1.0);
    gl_PointSize = u_point_size * a_life;
}
"#;

pub const PARTICLE_FRAGMENT_SHADER: &str = r#"#version 330 core

in vec4 v_color;
in float v_life;
out vec4 frag_color;

void main() {
    // Circular point
    vec2 coord = gl_PointCoord - vec2(0.5);
    float dist = length(coord);
    if (dist > 0.5) discard;

    float alpha = v_color.a * v_life * (1.0 - smoothstep(0.3, 0.5, dist));
    frag_color = vec4(v_color.rgb * alpha, alpha);
}
"#;

// ---------------------------------------------------------------------------
// Overview skydome: the backdrop the prism spins inside of
// ---------------------------------------------------------------------------

/// Compiz-style skydome. The sky pans horizontally with the prism so the
/// rotation reads as the *world* turning, and a matching floor half carries the
/// light pool that the mirrored prism is reflected into.
pub const OVERVIEW_BG_FRAGMENT_SHADER: &str = concat!(
    r#"#version 330 core

uniform float u_opacity;
uniform bool u_overview; // false for a workspace transition
uniform float u_angle;  // prism rotation in radians (drives the sky parallax)
uniform float u_time;   // seconds since compositor start
uniform vec2  u_ground; // x = horizon line, y = where the prism meets the floor
uniform vec3  u_accent; // accent color shared with the prism edges
uniform vec4  u_rect;   // monitor rect in pixels (shared with the vertex stage)
in vec2 v_uv;
out vec4 frag_color;

float hash21(vec2 p) {
    p = fract(p * vec2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return fract(p.x * p.y);
}

/// One parallax layer of stars: a jittered point per cell, softly twinkling.
float star_layer(vec2 uv, float density, float seed) {
    vec2 grid = uv * density;
    vec2 cell = floor(grid);
    vec2 local = fract(grid);
    float pick = hash21(cell + seed);
    if (pick < 0.90) {
        return 0.0;
    }
    vec2 center = vec2(hash21(cell + seed + 3.1), hash21(cell + seed + 7.7));
    float dist = length(local - center);
    float twinkle = 0.65 + 0.35 * sin(u_time * 2.0 + pick * 40.0);
    return (1.0 - smoothstep(0.0, 0.07, dist)) * twinkle;
}

"#,
    include_str!("../../../compositor_common/overview_sky.glsl"),
    r#"
void main() {
    if (u_overview) {
        vec4 sky = overview_sky();
        frag_color = vec4(sky.rgb * sky.a, sky.a);
        return;
    }

    float aspect = max(u_rect.z, 1.0) / max(u_rect.w, 1.0);
    vec2 centered = (v_uv - vec2(0.5)) * vec2(aspect, 1.0);
    float horizon = clamp(u_ground.x, 0.02, 0.98);

    // Height above / depth below the horizon, both normalized to their half.
    float above = clamp((horizon - v_uv.y) / max(horizon, 0.001), 0.0, 1.0);
    float below = clamp((v_uv.y - horizon) / max(1.0 - horizon, 0.001), 0.0, 1.0);

    vec3 zenith = vec3(0.026, 0.036, 0.068);
    vec3 haze = vec3(0.062, 0.086, 0.140);
    vec3 color = mix(haze, zenith, pow(above, 0.7));

    // Two star layers at different parallax speeds sell the depth.
    float pan = u_angle * 0.16;
    float stars = star_layer(vec2(v_uv.x * aspect + pan, v_uv.y), 26.0, 0.0)
                + star_layer(vec2(v_uv.x * aspect + pan * 1.9, v_uv.y), 46.0, 11.0) * 0.55;
    color += vec3(0.82, 0.88, 1.0) * stars * above * 0.85;

    // Floor half: darker, and lit by the pool the prism stands in. The pool is
    // an ellipse flattened by the viewing angle, centered where the prism meets
    // the floor.
    vec3 floor_color = mix(vec3(0.040, 0.050, 0.074), vec3(0.008, 0.011, 0.018),
                           pow(below, 0.55));
    vec2 pool_delta = vec2(centered.x, (v_uv.y - u_ground.y) * 2.4);
    float pool = exp(-dot(pool_delta, pool_delta) * 2.6);
    floor_color += u_accent * pool * 0.26;
    // Wide, soft ground fog so the horizon does not read as a wall.
    color = mix(color, floor_color, smoothstep(horizon - 0.06, horizon + 0.10, v_uv.y));

    // Glow band straddling the horizon, applied last so it survives the mix.
    float band = exp(-pow((v_uv.y - horizon) * 9.0, 2.0));
    color += u_accent * band * 0.22;

    float vignette = smoothstep(0.92, 0.24, length(centered));
    color *= mix(0.52, 1.0, vignette);

    // Nearly opaque: the skydome is the lighting environment the prism lives
    // in, so the wallpaper may only glow faintly through the corners.
    float alpha = (0.90 + (1.0 - vignette) * 0.08) * u_opacity;
    frag_color = vec4(color * alpha, alpha);
}
"#
);

// ---------------------------------------------------------------------------
// Overview prism: lit faces + polygon caps (Compiz cube / cubereflex look)
// ---------------------------------------------------------------------------

/// Face of the overview prism. `u_model` is handed over separately from the MVP
/// so the fragment stage can do real world-space lighting (a per-face constant
/// brightness cannot produce a highlight that sweeps across the surface).
pub const OVERVIEW_FACE_VERTEX_SHADER: &str = r#"#version 330 core

uniform mat4 u_mvp;
uniform mat4 u_model;
uniform float u_aspect; // face half-width; half-height is always 1.0

out vec2 v_uv;
out vec3 v_world;
out vec3 v_normal;

void main() {
    vec2 pos = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    v_uv = pos;
    vec3 vert = vec3((pos.x * 2.0 - 1.0) * u_aspect, pos.y * 2.0 - 1.0, 0.0);
    v_world = (u_model * vec4(vert, 1.0)).xyz;
    v_normal = normalize(mat3(u_model) * vec3(0.0, 0.0, 1.0));
    gl_Position = u_mvp * vec4(vert, 1.0);
}
"#;

pub const OVERVIEW_FACE_FRAGMENT_SHADER: &str = concat!(
    r#"#version 330 core

uniform sampler2D u_texture;
uniform vec4 u_uv_rect;
uniform vec3 u_camera;     // camera position in world space
uniform vec4 u_accent;     // rgb accent, a = selection strength (0..1)
uniform float u_aspect;
uniform float u_brightness;
uniform float u_alpha;     // face opacity (drops while the prism spins)
uniform float u_desat;     // 0 = full color, 1 = grayscale
uniform float u_reflect;   // 1 = mirrored copy below the floor plane
uniform float u_glass;     // 1 = empty slot, drawn as a tinted glass panel
uniform float u_edge;      // 0 = square, flush card; 1 = full rounded bevel
uniform float u_time;

in vec2 v_uv;
in vec3 v_world;
in vec3 v_normal;
out vec4 frag_color;

const float CORNER_RADIUS = 0.06; // in face-local units (half-height = 1.0)

float rounded_box(vec2 p, vec2 half_size, float radius) {
    vec2 d = abs(p) - half_size + vec2(radius);
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - radius;
}

"#,
    include_str!("../../../compositor_common/overview_trim.glsl"),
    r#"
void main() {
    vec2 uv = v_uv;
    // Reflections ripple gently, as if the floor were not perfectly still.
    if (u_reflect > 0.5) {
        uv.x += sin(v_uv.y * 24.0 - u_time * 1.5) * 0.004 * (1.0 - v_uv.y);
    }
    uv = clamp(uv, vec2(0.0), vec2(1.0));
    vec4 texel = texture(u_texture, u_uv_rect.xy + uv * u_uv_rect.zw);

    // Window textures are premultiplied; composite them over an opaque card so
    // translucent clients still read as a solid face of a solid object.
    vec3 backing = vec3(0.055, 0.065, 0.085);
    vec3 base = texel.rgb + backing * (1.0 - clamp(texel.a, 0.0, 1.0));
    // Empty prism slots become tinted glass instead of a hole in the cube.
    vec3 glass = mix(vec3(0.10, 0.13, 0.19), vec3(0.04, 0.05, 0.08), v_uv.y)
               + u_accent.rgb * 0.10;
    base = mix(base, glass, u_glass);

    vec3 normal = normalize(v_normal);
    vec3 view = normalize(u_camera - v_world);
    // Back faces are seen from behind while the prism is see-through; flipping
    // the normal keeps their shading plausible instead of pitch black.
    normal *= sign(dot(normal, view) + 1e-4);

    vec3 light = normalize(vec3(-0.35, 0.85, 0.55));
    float diffuse = 0.78 + 0.22 * clamp(dot(normal, light), 0.0, 1.0);
    vec3 half_vec = normalize(light + view);
    float specular = pow(clamp(dot(normal, half_vec), 0.0, 1.0), 40.0) * 0.55;
    float fresnel = pow(1.0 - clamp(dot(normal, view), 0.0, 1.0), 3.5);

    vec3 color = base * u_brightness * diffuse;
    float luma = dot(color, vec3(0.2126, 0.7152, 0.0722));
    color = mix(color, vec3(luma), clamp(u_desat, 0.0, 1.0));
    color += vec3(1.0) * specular * (1.0 - u_desat * 0.5) * (1.0 - u_glass * 0.4);
    // Grazing faces catch the environment. Keep it mostly white: a pure accent
    // rim turns the whole silhouette blue when several faces are edge-on.
    color += mix(u_accent.rgb, vec3(1.0), 0.4) * fresnel * 0.17;

    // Rounded corners plus a beveled rim, so adjacent faces meet in a lit edge.
    // Both fade out with u_edge: a transition that ends square to the camera
    // has to hand back a workspace with its corners intact.
    float edge = clamp(u_edge, 0.0, 1.0);
    vec2 half_size = vec2(u_aspect, 1.0);
    vec2 local = (v_uv * 2.0 - 1.0) * half_size;
    float dist = rounded_box(local, half_size, CORNER_RADIUS * edge);
    float aa = max(fwidth(dist), 1.0e-4);
    float mask = 1.0 - smoothstep(-aa, aa, dist);
    // Narrow lit edge, plus a wider inner falloff that reads as the selection
    // marker on the face the camera is pointed at.
    float bevel = 1.0 - smoothstep(0.0, 0.014, -dist);
    float halo = 1.0 - smoothstep(0.0, 0.10, -dist);
    color += (u_accent.rgb * 0.45 + vec3(0.16)) * bevel * (0.35 + 0.65 * u_accent.a) * edge;
    color += u_accent.rgb * halo * u_accent.a * 0.20 * edge;
    // Workspace cards always pass a zero selection strength.
    if (u_accent.a > 0.0) {
        float axis = v_uv.x * 2.0 - 1.0 + normal.x * 1.5 + view.x;
        color += overview_trim(u_accent.rgb, axis, -dist, aa) * u_accent.a * edge;
        color = clamp(color, 0.0, 1.0);
    }

    float alpha = clamp(u_alpha, 0.0, 1.0) * mask;
    if (u_reflect > 0.5) {
        // v_uv.y == 0 is the edge touching the floor plane after mirroring;
        // the fade has to reach zero before the bottom of the monitor.
        alpha *= pow(clamp(1.0 - v_uv.y, 0.0, 1.0), 2.2) * 0.62;
        color = mix(color, vec3(0.05, 0.06, 0.09), 0.20) * 0.92;
    }
    frag_color = vec4(color * alpha, alpha);
}
"#
);

/// Top/bottom cap of the prism, drawn attributeless as a triangle fan. Vertex 0
/// is the center; the rim vertices are offset by half a step so the polygon
/// edges line up exactly with the face seams.
pub const OVERVIEW_CAP_VERTEX_SHADER: &str = r#"#version 330 core

uniform mat4 u_mvp;
uniform float u_radius; // circumradius of the polygon
uniform float u_y;      // cap height in model space (+1 top, -1 bottom)
uniform float u_sides;  // number of prism sides

out vec2 v_local; // unit-circle position, for the angular sheen
out float v_edge; // 0 at the center, 1 on the polygon boundary

void main() {
    float sides = max(u_sides, 3.0);
    vec2 offset = vec2(0.0);
    v_edge = 0.0;
    if (gl_VertexID > 0) {
        float step_angle = 6.28318530718 / sides;
        float angle = (float(gl_VertexID - 1) + 0.5) * step_angle;
        offset = vec2(sin(angle), cos(angle));
        v_edge = 1.0;
    }
    v_local = offset;
    gl_Position = u_mvp * vec4(offset.x * u_radius, u_y, offset.y * u_radius, 1.0);
}
"#;

pub const OVERVIEW_CAP_FRAGMENT_SHADER: &str = concat!(
    r#"#version 330 core

uniform bool u_overview;
uniform vec4 u_color;   // cap base color, a = opacity
uniform vec3 u_accent;
uniform float u_time;
uniform float u_reflect; // 1 = mirrored copy

in vec2 v_local;
in float v_edge;
out vec4 frag_color;

"#,
    include_str!("../../../compositor_common/overview_trim.glsl"),
    include_str!("../../../compositor_common/overview_dial.glsl"),
    r#"
void main() {
    float edge = clamp(v_edge, 0.0, 1.0);
    vec3 color = mix(u_color.rgb * 1.45, u_color.rgb * 0.42, smoothstep(0.0, 1.0, edge));

    // Brushed sheen slowly sweeping around the cap.
    float angle = atan(v_local.y, v_local.x);
    float sheen = 0.5 + 0.5 * sin(angle * 2.0 + u_time * 0.5);
    color += u_accent * sheen * 0.10 * (1.0 - edge * 0.6);

    // Lit rim where the cap meets the faces.
    float rim = smoothstep(0.80, 1.0, edge);
    color += u_accent * rim * 0.55;
    if (u_overview) {
        color += overview_dial(v_local, u_accent);
        color += overview_trim(u_accent, v_local.x - 0.5 * v_local.y, 1.0 - edge, fwidth(edge));
        color = clamp(color, 0.0, 1.0);
    }

    color = mix(color, vec3(0.05, 0.06, 0.09), u_reflect * 0.35);
    float alpha = clamp(u_color.a, 0.0, 1.0);
    frag_color = vec4(color * alpha, alpha);
}
"#
);

// ---------------------------------------------------------------------------
// Phase 3.2: Genie/Magic Lamp minimize vertex shader
// ---------------------------------------------------------------------------

pub const GENIE_VERTEX_SHADER: &str = r#"#version 330 core
uniform vec4 u_rect;       // x, y, w, h in pixels
uniform mat4 u_projection;
uniform float u_progress;  // 0.0 = normal, 1.0 = fully minimized
uniform vec2 u_dock_pos;   // dock target position in pixels
uniform vec2 u_dock_size;  // dock target slot size in pixels
uniform int u_grid_size;   // grid subdivisions

out vec2 v_uv;

void main() {
    int grid = u_grid_size;
    int quad_id = gl_VertexID / 6;
    int vert_in_quad = gl_VertexID % 6;
    int col = quad_id % grid;
    int row = quad_id / grid;

    int dx, dy;
    if (vert_in_quad == 0)      { dx = 0; dy = 0; }
    else if (vert_in_quad == 1) { dx = 1; dy = 0; }
    else if (vert_in_quad == 2) { dx = 0; dy = 1; }
    else if (vert_in_quad == 3) { dx = 0; dy = 1; }
    else if (vert_in_quad == 4) { dx = 1; dy = 0; }
    else                        { dx = 1; dy = 1; }

    float fx = float(col + dx) / float(grid);
    float fy = float(row + dy) / float(grid);
    v_uv = vec2(fx, fy);

    // Bottom rows lead the deformation, but every row reaches the dock at
    // progress=1. The previous row-weighted formula left the top edge behind.
    float t = smoothstep(0.0, 1.0, clamp(u_progress, 0.0, 1.0));
    float window_center_y = u_rect.y + u_rect.w * 0.5;
    float leading_row = u_dock_pos.y < window_center_y ? (1.0 - fy) : fy;
    float delay = (1.0 - leading_row) * 0.22;
    float collapse = smoothstep(0.0, 1.0, clamp((t - delay) / (1.0 - delay), 0.0, 1.0));
    float center_x = u_rect.x + u_rect.z * 0.5;
    float target_x = mix(center_x, u_dock_pos.x, collapse);
    float half_w = mix(u_rect.z * 0.5, max(u_dock_size.x, 1.0) * 0.5, collapse);
    float px = target_x + (fx - 0.5) * half_w * 2.0;
    float original_y = u_rect.y + fy * u_rect.w;
    float target_y = u_dock_pos.y + (fy - 0.5) * max(u_dock_size.y, 1.0);
    float py = mix(original_y, target_y, collapse);

    gl_Position = u_projection * vec4(px, py, 0.0, 1.0);
}
"#;

// Genie uses the same fragment shader as windows (FRAGMENT_SHADER)

// ---------------------------------------------------------------------------
// P4: Temporal Blur Mix shader (for temporal blur reuse)
// ---------------------------------------------------------------------------

/// Mix current blur frame with previous blur frame for temporal stability.
/// Formula: output = (1 - u_temporal_mix) * current + u_temporal_mix * previous
pub const TEMPORAL_BLUR_MIX_VERTEX: &str = r#"#version 330 core

uniform vec4 u_rect;
uniform mat4 u_projection;
out vec2 v_uv;

void main() {
    vec2 pos = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    // Both inputs use the final blur texture orientation: visual top at v=0.
    // Rendering into a framebuffer would invert that orientation, so sample
    // with a flipped v coordinate to keep the temporal result compatible with
    // the regular window shader.
    v_uv = vec2(pos.x, 1.0 - pos.y);
    vec2 pixel = u_rect.xy + pos * u_rect.zw;
    gl_Position = u_projection * vec4(pixel, 0.0, 1.0);
}
"#;

pub const TEMPORAL_BLUR_MIX_FRAGMENT: &str = r#"#version 330 core

uniform sampler2D u_current_blur;    // Current frame blur result
uniform sampler2D u_previous_blur;   // Previous frame blur result
uniform float u_temporal_mix;        // 0.0 = all current, 1.0 = all previous (typical: 0.8)
in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec4 current = texture(u_current_blur, v_uv);
    vec4 previous = texture(u_previous_blur, v_uv);

    // Linear blend: (1-ratio)*new + ratio*previous
    // High ratio (e.g., 0.8) = 80% previous, 20% new (more stable)
    frag_color = mix(current, previous, u_temporal_mix);
}
"#;

#[cfg(test)]
mod glass_edge_coverage_tests {
    use super::GLASS_FRAGMENT_SHADER;

    fn coverage(dist: f32, pixel_width: f32, bar: bool) -> f32 {
        let pixel_width = pixel_width.max(0.0001);
        let half_width = if bar {
            pixel_width * 0.5
        } else {
            (pixel_width * 1.25).max(0.75)
        };
        let t = ((dist + half_width) / (2.0 * half_width)).clamp(0.0, 1.0);
        1.0 - t * t * (3.0 - 2.0 * t)
    }

    #[test]
    fn bar_frost_fills_the_last_interior_pixel_without_expanding_geometry() {
        for pixel_width in [0.25, 0.5, 1.0, 1.25, 1.5, 2.0, 4.0] {
            assert_eq!(coverage(-0.5 * pixel_width, pixel_width, true), 1.0);
            assert_eq!(coverage(0.5 * pixel_width, pixel_width, true), 0.0);
            assert_eq!(coverage(0.0, pixel_width, true), 0.5);
        }
        // Reproduce the old interior leak rather than merely test the new value.
        assert!((coverage(-0.5, 1.0, false) - 0.784).abs() < 1e-6);
        // Link the numeric oracle to the shader expressions actually shipped.
        assert!(GLASS_FRAGMENT_SHADER.contains("u_bar_frost > 0.5 ? pixel_width * 0.5"));
        assert!(GLASS_FRAGMENT_SHADER.contains(": max(fwidth(dist) * 1.25, 0.75)"));
        assert!(GLASS_FRAGMENT_SHADER.contains("smoothstep(-aa_w, aa_w, dist)"));
    }

    #[test]
    fn bar_frost_keeps_a_smooth_bounded_corner_transition() {
        let values: Vec<_> = (-10..=10)
            .map(|step| coverage(step as f32 / 20.0, 1.0, true))
            .collect();
        assert!(values.iter().all(|a| (0.0..=1.0).contains(a)));
        assert!(values.windows(2).all(|pair| pair[0] >= pair[1]));
        assert!(coverage(-0.25, 1.0, true) > 0.5);
        assert!(coverage(0.25, 1.0, true) < 0.5);
    }
}
