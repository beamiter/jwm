// Shared by X11 GL, X11 GLES and Wayland GLES. The regular quad (0..3)
// keeps fills, previews and panel chrome unchanged. Window outlines use
// one closed triangle strip (4..13) around an unshaded center.
uniform vec4 u_rect;
uniform mat4 u_projection;
uniform float u_radius;
#ifdef CLIENT_SHADOW
uniform float u_spread;
#else
uniform float u_radius_top;
uniform float u_border_width;
#endif

out vec2 v_uv;

void main() {
    if (gl_VertexID < 4) {
        v_uv = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    } else {
        // Outer/inner pairs at TL, BL, BR, TR and TL again. Keep the
        // original quad's UVs, winding, corner coverage and derivatives.
        int corner = ((gl_VertexID - 4) >> 1) & 3;
        vec2 uv = vec2(corner >= 2 ? 1.0 : 0.0,
                       corner == 1 || corner == 2 ? 1.0 : 0.0);
        if ((gl_VertexID & 1) != 0) {
#ifdef CLIENT_SHADOW
            // ShadowCaster has verified the offset, corner and opacity bounds.
            float pad = max(0.0, u_radius) + 2.0 * u_spread + 4.0;
#else
            // In glow mode the outer quad already includes the spread.
            // Retain a generous AA band on both sides of the SDF contour.
            // If either dimension is too small, collapse the hole to zero.
            float pad = max(0.0, max(u_radius, u_radius_top)) + abs(u_border_width) + 4.0;
#endif
            vec2 inset = min(vec2(0.5), vec2(pad) / max(u_rect.zw, vec2(0.001)));
            uv = mix(inset, vec2(1.0) - inset, uv);
        }
        v_uv = uv;
    }
    vec2 pixel = u_rect.xy + v_uv * u_rect.zw;
    gl_Position = u_projection * vec4(pixel, 0.0, 1.0);
}
