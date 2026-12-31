// A highlight running along a polished edge. Keep its width at least one
// pixel when a face is turning away. All colors here are in the target domain.
vec3 overview_trim(vec3 accent, float axis, float dist, float pixel) {
    vec3 tint = mix(accent, vec3(1.0), 0.18);
    float light = 1.0 / (1.0 + 12.0 * axis * axis);
    float edge = 1.0 - smoothstep(0.0, max(0.010, pixel * 1.6), dist);
    float glow = 1.0 - smoothstep(0.0, 0.085, dist);
    return tint * (0.14 * glow * glow + 0.45 * edge)
         + vec3(1.0) * light * (0.40 * edge + 0.08 * glow);
}
