// Both projections use the same body-fixed observations. The R/G channels
// store cloud density and VIIRS night intensity. The maps are historical
// composites, so neither the spectral colours nor the weather are live.
const float EARTH_CLOUD_RADIUS = 1.0022; // representative high deck, ~14 km
const float CLOUD_HEIGHT2 = EARTH_CLOUD_RADIUS * EARTH_CLOUD_RADIUS - 1.0;

// Follow the solar ray from the ground up to the spherical cloud deck.
// Differentiating the intersection keeps shadows filtered near the terminator.
// Input and output positions are unit directions in the caller's frame.
vec3 earth_shadow_lookup(vec3 n, vec3 sun, inout vec3 dx, inout vec3 dy) {
    float mu = dot(n, sun);
    float b = sqrt(mu * mu + CLOUD_HEIGHT2);
    float slope = mu / b - 1.0;
    dx = (dx + sun * (slope * dot(dx, sun))) / EARTH_CLOUD_RADIUS;
    dy = (dy + sun * (slope * dot(dy, sun))) / EARTH_CLOUD_RADIUS;
    return (n + sun * (b - mu)) / EARTH_CLOUD_RADIUS;
}

// A cloud can see the Sun below the ground horizon. Warm the last light
// on the deck and keep a little cool, diffuse fill on the night side.
vec3 earth_cloud_light(float mu) {
    float horizon = sqrt(CLOUD_HEIGHT2) / EARTH_CLOUD_RADIUS;
    float twilight = smoothstep(-horizon, 0.085, mu);
    vec3 tint = mix(vec3(1.0, 0.35, 0.115), vec3(0.92, 0.96, 1.0),
                    smoothstep(-0.02, 0.20, mu));
    return vec3(0.00065, 0.0011, 0.0020)
         + tint * (0.115 * twilight + 1.14 * max(mu, 0.0));
}

// This lookup always uses ground coordinates. A second, wider mip footprint
// gives a faint light spill without a screen-space blur or another render pass.
vec3 earth_night_emission(vec2 uv, vec2 dx, vec2 dy, float mu, float view_cos) {
    if (mu >= -0.02) return vec3(0.0);
    float night = 1.0 - smoothstep(-0.23, -0.02, mu);
    float signal = textureGrad(cloud_map, uv, dx, dy).g;
    vec2 size = vec2(textureSize(cloud_map, 0));
    float footprint = max(length(dx * size), length(dy * size));
    float spill = textureLod(cloud_map, uv, max(2.4, 1.35 + log2(max(footprint, 1.0)))).g;
    // Suppress the low JPEG pedestal. Tint is a display model, not spectral data.
    float core = signal * smoothstep(0.009, 0.047, signal);
    vec3 warm = mix(vec3(1.0, 0.44, 0.115), vec3(1.0, 0.77, 0.43), core);
    vec3 light = warm * core * 1.12 + vec3(0.42, 0.13, 0.024) * max(0.0, spill - 0.009);
    return light * night * smoothstep(0.0, 0.32, view_cos);
}

// GGX water reflection with Schlick Fresnel and Smith masking.
float earth_ocean_reflection(vec3 normal, vec3 light, vec3 view, float footprint) {
    float nl = max(dot(normal, light), 0.0), nv = max(dot(normal, view), 0.0);
    if (nl <= 0.0 || nv <= 0.0) return 0.0;
    vec3 half_sum = light + view;
    if (dot(half_sum, half_sum) < 0.000001) return 0.0;
    vec3 h = normalize(half_sum);
    float nh = clamp(dot(normal, h), 0.0, 1.0), vh = clamp(dot(view, h), 0.0, 1.0);
    // Unresolved glitter broadens as the body shrinks.
    float roughness = 0.17 + min(0.28, footprint * 0.8);
    float alpha = roughness * roughness, alpha2 = alpha * alpha;
    float denom = nh * nh * (alpha2 - 1.0) + 1.0;
    float distribution = alpha2 / (PI * denom * denom);
    float geometry_l = 2.0 * nl / (nl + sqrt(alpha2 + (1.0 - alpha2) * nl * nl));
    float geometry_v = 2.0 * nv / (nv + sqrt(alpha2 + (1.0 - alpha2) * nv * nv));
    float fresnel = 0.0204 + 0.9796 * pow(1.0 - vh, 5.0);
    return min(8.0, distribution * geometry_l * geometry_v * fresnel / (4.0 * max(nv, 0.001)));
}
