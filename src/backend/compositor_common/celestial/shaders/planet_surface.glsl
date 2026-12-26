// Bounded surface/lighting approximations shared by celestial scene shaders.
// IDs: Sun=0, Mercury=1, Venus=2, Earth=3, Mars=4, Jupiter=5,
// Saturn=6, Uranus=7, Neptune=8, Moon=9. Shapes are unit spheres.
// No generated geographic relief is used in scientific presentation. The
// neutral colors and analytic ring opacity are labelled display models.
// JWM_SOLAR_OPTICS_INCLUDE

vec3 planet_neutral_albedo(int body) {
    vec3 rgb = vec3(0.50,0.48,0.46);
    if (body == 0) rgb = vec3(1.0,0.98,0.93);
    if (body == 1) rgb = vec3(0.49,0.47,0.45);
    if (body == 2) rgb = vec3(0.86,0.82,0.71);
    if (body == 4) rgb = vec3(0.66,0.36,0.23);
    if (body == 5) rgb = vec3(0.79,0.71,0.60);
    if (body == 6) rgb = vec3(0.85,0.79,0.64);
    if (body == 7) rgb = vec3(0.64,0.82,0.84);
    if (body == 8) rgb = vec3(0.38,0.58,0.77);
    return pow(rgb,vec3(2.2));
}

// Illustrative, body-fixed weather for a globe without an observed map.
// Cartesian sampling avoids a longitude seam and pinched texture at the
// poles. Filter each octave in cells per pixel, including the sheared axis.
float planet_cloud_noise(vec3 p, float cells_per_pixel) {
    if (cells_per_pixel >= 0.95) return 0.0;
    float weight = 1.0 - smoothstep(0.25, 0.95, cells_per_pixel);
    return weight * (solar_optics_noise(p) - 0.5);
}

vec3 planet_cloud_albedo(int body, vec3 n, float footprint, vec3 neutral) {
    float resolved = 1.0 - smoothstep(0.018, 0.085, footprint);
    if (resolved <= 0.0) return neutral;

    // Bend the latitudinal jets around an elliptical eddy. Its local
    // tangent frame is confined to one hemisphere, avoiding an antipodal copy.
    float y = n.y;
    float core = 0.0, collar = 0.0;
    if (body == 5 || body == 8) {
        vec2 axis = body == 5 ? vec2(0.707107, -0.707107) : vec2(0.8, -0.6);
        vec2 scale = body == 5 ? vec2(0.225, 0.095) : vec2(0.175, 0.084);
        float east = dot(n.xz, vec2(axis.y, -axis.x));
        vec2 uv = vec2(east, y + (body == 5 ? 0.22 : -0.11 - 0.17 * east)) / scale;
        float r2 = dot(uv, uv);
        float region = smoothstep(0.5, 0.8, dot(n.xz, axis));
        float turn = 4.8 * region * exp(-0.82 * r2);
        y += scale.y * (uv.x * sin(turn) + uv.y * (cos(turn) - 1.0));
        float edge = 0.25 + 18.0 * footprint;
        core = region * (1.0 - smoothstep(0.64 - edge, 0.64 + edge, r2));
        collar = region * (1.0 - smoothstep(0.18, 0.60 + edge, abs(r2 - 1.02)));
    }
    // Venus's pale streaming clouds sweep back towards both poles.
    if (body == 2) y += 0.38 * n.x * y + 0.12 * n.z * (1.0 - y * y);
    vec3 flow = vec3(n.x, y, n.z);
    float large = planet_cloud_noise(flow * vec3(6, 12, 6), 22.0 * footprint);
    flow.y += large * (body == 2 ? 0.15 : (body == 6 ? 0.022 : 0.052));
    float curl = planet_cloud_noise(flow * vec3(17, 36, 17) + 9.3, 68.0 * footprint);
    flow.y += (body == 6 ? 0.010 : 0.024) * curl;
    float wisps = planet_cloud_noise(flow * vec3(45, 87, 45) + 5.1, 110.0 * footprint);
    flow.y += 0.007 * wisps;
    // Resolve fine turbulent filaments only in close-ups and on large panels.
    // Reflect the finest lattice off its diagonal to hide grid-aligned rows.
    vec3 fine = flow * vec3(164, 328, 164);
    fine -= dot(fine, vec3(2.0 / 3.0));
    float filaments = planet_cloud_noise(fine, 498.0 * footprint);
    float turbulence = 0.32 * large + 0.34 * curl + 0.28 * wisps + 0.15 * filaments;
    // Nonuniform jets at different latitudes, with narrower streaks
    // fading before the broad belts at glancing angles.
    float phase = flow.y * (body == 6 ? 43.0 : (body == 2 ? 14.0 : 29.0));
    float belts = sin(phase + 1.25 * sin(phase * 0.38));
    float streaks = sin(phase * 2.37 + 2.0 * large) * solar_optics_detail(footprint, 164.0);
    float jet = 0.18 * belts + 0.095 * streaks + 0.80 * turbulence;
    vec3 color;
    if (body == 2) {
        float cloud = smoothstep(-0.42, 0.42, turbulence + 0.12 * belts);
        color = mix(vec3(0.58, 0.41, 0.19), vec3(0.95, 0.87, 0.68), cloud);
    } else if (body == 5) {
        float temperate = smoothstep(0.03, 0.18, abs(flow.y));
        float ochre = smoothstep(-0.36, 0.36, jet + mix(-0.16, 0.09, temperate));
        color = mix(vec3(0.84, 0.72, 0.55), vec3(0.37, 0.18, 0.095), ochre);
        color = mix(color, vec3(0.93, 0.80, 0.59), 0.62 * collar);
        color = mix(color, vec3(0.61, 0.17, 0.075) * (1.0 + jet), core);
        color *= 1.0 + 0.22 * wisps + 0.11 * filaments;
    } else if (body == 6) {
        float polar = smoothstep(0.56, 0.98, abs(flow.y));
        color = mix(neutral, vec3(0.30, 0.38, 0.46), 0.68 * polar);
        color *= 1.0 + vec3(0.40, 0.55, 0.82) * jet;
    } else if (body == 7) {
        float cap = smoothstep(0.70, 0.95, flow.y);
        color = mix(neutral, vec3(0.70, 0.84, 0.87), cap);
        color *= 1.0 + 0.22 * jet;
    } else {
        color = neutral * (1.0 + vec3(1.2, 0.92, 0.62) * jet);
        color *= 1.0 - 0.58 * core;
        float cirrus = smoothstep(0.28, 0.48, jet + 0.14 * collar + 0.11 * wisps);
        color += vec3(0.24, 0.32, 0.33) * cirrus;
    }
    return mix(neutral, color, resolved);
}

vec3 planet_display_albedo(int body, vec3 n, float footprint, bool scientific) {
    vec3 neutral = planet_neutral_albedo(body);
    if (body == 0) return neutral*solar_granulation(n,footprint,scientific);
    if (scientific) return neutral;
    if (body == 2 || (body >= 5 && body <= 8))
        return planet_cloud_albedo(body, n, footprint, neutral);
    return neutral;
}

float planet_ring_optical_depth(float radius) {
    // This legacy shadow API lacks a ray footprint. A conservative fixed
    // cutoff retains the broad density terraces and suppresses fine ringlets.
    return solar_ring_tau(radius,0.006);
}

vec3 planet_shade(int body, vec3 normal, vec3 light, float view_cos, vec3 albedo) {
    if (body == 0) {
        // The albedo caller already filtered the granulation. Preserve the
        // public gamma-output API while sharing the solar scene's HDR emitter.
        vec3 modulation=albedo/max(planet_neutral_albedo(0),vec3(0.01));
        vec3 linear=solar_photosphere(normal,view_cos,1.0,true)*modulation*0.52;
        return pow(solar_optics_tone(linear),vec3(1.0/2.2));
    }
    vec3 sun = normalize(light);
    float mu = max(dot(normal,sun),0.0);
    float diffuse = mu;
    if (body == 1 || body == 4 || body == 9) {
        float lommel = mu/max(mu+view_cos,0.08);
        diffuse = 0.44*mu+0.56*lommel;
    }
    float ring_shadow = 1.0;
    if (body == 6 && abs(sun.y)>0.0001) {
        float distance = -normal.y/sun.y;
        if (distance>0.0) {
            vec3 at_ring = normal+distance*sun;
            float opacity = planet_ring_optical_depth(length(at_ring.xz));
            ring_shadow = exp(-opacity/max(abs(sun.y),0.025));
        }
    }
    vec3 linear = albedo*(0.004+1.06*diffuse*ring_shadow);
    // Smooth aerial scattering models a cloud envelope; never terrain relief.
    if (body == 2 || (body>=5 && body<=8)) {
        vec3 tint = (body>=7) ? vec3(0.035,0.12,0.20) : vec3(0.18,0.14,0.08);
        linear += tint*pow(1.0-view_cos,4.0)*mu*0.16;
    }
    return pow(max(linear,vec3(0.0)),vec3(1.0/2.2));
}

vec3 planet_halo(int body, vec3 limb, vec3 light, float radius2) {
    if (body==1 || body==9) return vec3(0.0);
    float altitude = max(0.0,sqrt(radius2)-1.0);
    if (body==0) {
        // The orthographic legacy API has no perspective depth. Its caller
        // masks the disc; this is a local display glow, not coronal photometry.
        if(altitude>1.8)return vec3(0.0);
        float lobe=(0.32*exp(-altitude*16.0)+0.05*exp(-altitude*5.0))
                    *(1.0-smoothstep(1.3,1.8,altitude));
        return pow(solar_optics_tone(vec3(1.0,0.93,0.82)*lobe),vec3(1.0/2.2));
    }
    if (body!=2 && body<5) return vec3(0.0);
    float sunlight = smoothstep(-0.04,0.22,dot(limb,normalize(light)));
    vec3 tint = body>=7 ? vec3(0.012,0.038,0.055) : vec3(0.032,0.025,0.013);
    return tint*exp(-altitude*48.0)*sunlight;
}

// Orthographic ray/plane intersection in units of Saturn's equatorial radius.
// Ring edges use NASA Planetary Rings Fact Sheet main-ring radii / 60,268 km.
// Optical depth/color are analytic display models, not Cassini ring photometry.
// Legacy output is straight gamma RGB + alpha; shared optics remain linear.
vec4 planet_saturn_ring(vec2 p, float surface_z, mat3 camera_to_body,
                        vec3 light, float pixel_width, bool scientific) {
    vec3 origin = camera_to_body*vec3(p,3.0);
    vec3 direction = camera_to_body*vec3(0,0,-1);
    if (abs(direction.y)<0.00001) return vec4(0.0);
    float distance = -origin.y/direction.y;
    if (distance<0.0 || 3.0-distance<surface_z) return vec4(0.0);
    vec3 point = origin+distance*direction;
    vec3 origin_dx=camera_to_body[0]*pixel_width;
    vec3 origin_dy=camera_to_body[1]*pixel_width;
    vec3 point_dx=origin_dx-direction*(origin_dx.y/direction.y);
    vec3 point_dy=origin_dy-direction*(origin_dy.y/direction.y);
    float footprint=max(length(point_dx),length(point_dy));
    // The isolated viewer still draws a unit sphere, so its occulting shape
    // uses k=1. The solar scene passes Saturn's oblate polar/equatorial ratio.
    vec4 ring=solar_ring_scatter(point,vec3(0,1,0),-direction,light,
                                footprint,0.00465/9.58,scientific,1.0);
    return vec4(pow(solar_optics_tone(ring.rgb),vec3(1.0/2.2)),ring.a);
}
