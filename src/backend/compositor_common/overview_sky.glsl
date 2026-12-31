// The overview's procedural lighting is authored in sRGB. Both compositors
// consume the same straight color, before target conversion and premultiplying.
uniform float u_spin;

// Reconstruct the floor from the vanishing line and the projected prism axis.
// Depth is relative to the distance to that axis; circles stay attached to the
// mirror when the camera tips. The focal length matches PrismCamera's 45° FOV.
vec3 orbit_light(vec2 screen, float aspect, float horizon, float spin, vec3 ice) {
    const float focal = 1.20710678;
    float depth = (u_ground.y - horizon) / max(v_uv.y - horizon, 0.025);
    float slope = (0.5 - horizon) / focal;
    vec2 floor_pos = vec2(screen.x * depth / focal,
                          (1.0 - depth) * sqrt(1.0 + slope * slope));
    float radius = min(0.26 * aspect, 0.80) * (1.0 + 0.045 * spin);
    float distance_to_axis = length(floor_pos);
    float r = distance_to_axis / max(radius, 0.001);
    float aa = clamp(fwidth(r), 0.001, 0.07);
    // Fog is exactly zero above the horizon. Keep derivatives outside
    // divergent control flow, then skip the rails, glint and halo there.
    if (v_uv.y <= horizon) {
        return vec3(0.0);
    }
    vec2 dir = floor_pos / max(distance_to_axis, 1e-5);
    vec2 axis = vec2(cos(u_angle), -sin(u_angle));
    float sweep = dot(dir, axis);
    float glint = pow(abs(sweep), 18.0);

    // A continuous inner rail, a broken outer arc and a fine parallel line.
    // Filter in screen pixels, including at the far side of the orbit.
    vec3 d = abs(vec3(r) - vec3(1.0, 1.036, 1.19));
    vec3 lines = 1.0 - smoothstep(vec3(0.0), vec3(aa * 1.35), d);
    float core = lines.x * (0.24 + 0.42 * glint) + lines.y * 0.10
               + lines.z * (0.06 + 0.28 * smoothstep(0.35, 0.92, -sweep));
    float halo = (0.05 + 0.26 * glint) / (1.0 + 780.0 * d.x * d.x);
    float fog = smoothstep(horizon, horizon + 0.22, v_uv.y);
    vec3 violet = vec3(0.55, 0.34, 1.0);
    vec3 tint = mix(violet, ice, 0.5 + 0.5 * sweep);
    return (tint * (core + halo) + vec3(0.36 * glint * lines.x))
         * fog * (0.85 + 0.65 * spin);
}

vec4 overview_sky() {
    float aspect = max(u_rect.z, 1.0) / max(u_rect.w, 1.0);
    vec2 screen = (v_uv - 0.5) * vec2(aspect, 1.0);
    float horizon = clamp(u_ground.x, 0.02, 0.98);
    float spin = clamp(u_spin, 0.0, 1.0);
    vec3 ice = mix(vec3(0.20, 0.91, 1.0), u_accent, 0.42);
    vec3 iris = mix(vec3(0.57, 0.27, 1.0), u_accent, 0.18);
    vec3 color = vec3(0.019, 0.028, 0.070);

    // Two folds of an aurora at different distances. The thin leading edge
    // and soft upward falloff move with the turn, never with an idle clock.
    float sky = 1.0 - smoothstep(horizon + 0.01, horizon + 0.26, v_uv.y);
    if (sky > 0.0) {
        float x = screen.x;
        float arc = horizon + 0.005 + 0.064 * sin(3.6 * x + u_angle)
                  + 0.021 * sin(8.0 * x - u_angle);
        float near = v_uv.y - arc;
        float far = v_uv.y - (horizon - 0.046 + 0.064 * cos(4.8 * x - u_angle));
        float veil = exp(-abs(near) * (near < 0.0 ? 12.0 : 36.0));
        float ribbon = exp(-abs(far) * (far < 0.0 ? 21.0 : 60.0));
        float fold = 0.5 + 0.5 * sin(5.0 * x + 0.65 * sin(u_angle));
        vec3 aurora = mix(ice, iris, fold) * (0.21 * veil + 0.11 * veil * veil * veil)
                    + mix(iris, ice, fold) * (0.16 * ribbon);
        float pan = u_angle * 0.12;
        vec2 p = vec2(x, v_uv.y);
        float stars = star_layer(p + vec2(pan, 0.0), 30.0, 0.0)
                    + star_layer(p + vec2(pan * 1.7, 0.0), 58.0, 11.0) * 0.55;
        color += sky * (aurora * (0.91 + spin * 0.33) + vec3(0.70, 0.85, 1.0) * stars);
    }
    float band = (v_uv.y - horizon) * 7.0;
    color += mix(iris, ice, 0.5) * (0.13 * exp(-band * band));
    vec2 pool = vec2(screen.x, (v_uv.y - u_ground.y) * 2.7);
    color += mix(ice, u_accent, 0.55) * exp(-dot(pool, pool) * 2.2) * (0.21 + 0.11 * spin);
    color += orbit_light(screen, aspect, horizon, spin, ice);
    float corners = smoothstep(0.30, 0.72, length(v_uv - 0.5));
    color *= 1.0 - 0.50 * corners;
    // Once open, cover the entire output including bars behind the sky.
    return vec4(clamp(color, 0.0, 1.0), clamp(u_opacity, 0.0, 1.0));
}
