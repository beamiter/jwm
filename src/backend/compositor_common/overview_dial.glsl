// The fan's interpolated coordinates are in units of its circumradius.
// Inscribe the dial in the polygon so a triangle and a hexagon both have
// uninterrupted tracks. Everything is etched in local space and rotates with
// the windows, without a second animation clock or extra geometry.
uniform float u_sides;

vec3 overview_dial(vec2 local, vec3 accent) {
    const float tau = 6.28318530718;
    vec2 p = local / cos(0.5 * tau / max(3.0, u_sides));
    float r = length(p);
    vec2 dir = p / max(r, 0.0001);
    float angle = atan(dir.y, dir.x + 1e-6);
    float aa = clamp(fwidth(r), 0.001, 0.16);
    float angular_aa = length(fwidth(dir));

    // Fade engraved details at grazing incidence before they alias.
    float detail = 1.0 - smoothstep(0.05, 0.15, aa);
    vec3 distance_to_track = abs(vec3(r) - vec3(0.26, 0.57, 0.82));
    vec3 track = 1.0 - smoothstep(vec3(0.0), vec3(0.005 + aa), distance_to_track);
    float arc = 1.0 - smoothstep(0.78, 0.92, cos(3.0 * angle + 0.7));
    float rails = 0.19 * track.x + 0.14 * track.y + 0.55 * track.z * arc;

    // Short marks subdivide each of the twelve major stops. Use the
    // derivative of the direction to avoid a seam at the atan branch cut.
    vec2 tick_dist = abs(fract(angle / tau * vec2(12.0, 48.0) + 0.5) - 0.5)
                   * (tau / vec2(12.0, 48.0));
    vec2 ticks = 1.0 - smoothstep(vec2(0.0), vec2(0.006 + angular_aa), tick_dist);
    ticks.y *= 1.0 - smoothstep(0.035, 0.075, angular_aa);
    float marks = 0.40 * ticks.x * (1.0 - smoothstep(0.039, 0.039 + aa, abs(r - 0.69)))
                + 0.16 * ticks.y * (1.0 - smoothstep(0.014, 0.014 + aa, abs(r - 0.715)));

    vec3 light = mix(vec3(0.66, 0.45, 1.0), vec3(0.35, 0.95, 1.0), 0.5 + 0.5 * dir.x);
    vec3 tint = mix(accent, light, 0.61);
    float sheen = pow(abs(dot(dir, vec2(0.8, 0.6))), 6.0);
    vec3 etching = tint * ((rails + marks) * detail + 0.085 * sheen * (1.0 - smoothstep(0.5, 0.9, r)));
    float core = 1.0 - smoothstep(0.04, 0.07 + aa, r);
    return etching + tint * (0.38 / (1.0 + 86.0 * r * r)) + vec3(0.42) * core;
}
