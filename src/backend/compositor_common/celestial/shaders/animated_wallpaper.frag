#version 330 core
// Astronomy wallpaper: original renderer, NASA equirectangular daytime map.
uniform vec2 resolution;
uniform vec2 canvas_origin;
uniform float sphere_radius;
uniform vec3 sun_direction;
// Orthonormal camera-to-body basis, computed once on the CPU per material frame.
// Normals, texture differentials, sunlight and reflections share this basis.
uniform mat3 view_to_body;
uniform sampler2D mars_height_map;
uniform int mars_height_enabled;
uniform sampler2D earth_map;
// Globe draws never enter the catalogue or volume transitions. Constant
// inputs let the same source eliminate those branches before rasterization.
#ifdef JWM_GLOBE
const int celestial_body = JWM_GLOBE;
const bool moon_material = celestial_body == 10;
const int panorama_enabled = 1;
#else
uniform bool moon_material;
// Zero retains legacy Earth/Moon shader probes; production uploads catalogue
// ID + 1. A missing optional planet map uses a labelled material, never Earth.
uniform int celestial_body;
uniform int panorama_enabled;
#endif
uniform bool surface_mapped;
// Session zoom controls only a restrained, filtered material grain. Actual
// continents, maria and craters always come from the selected NASA colour map.
uniform float surface_detail;
uniform sampler2D cloud_map;
uniform bool clouds_enabled;
uniform sampler2D sky_map;
uniform bool sky_enabled;
// (cos, sin), or (0, 0) for the exact original stationary framing.
uniform vec2 sky_rotation;
// Full camera-to-panorama frame and vertical field of view (degrees).
// The catalogue program also supports legacy non-panoramic regression views.
uniform mat3 panorama_view;
uniform float panorama_fov;
// Zero retains legacy SDR gamma-encoded output; one emits scene-linear HDR
// radiance directly into an FP16 render target with >1.0 highlight headroom.
uniform int output_linear;
out vec4 frag_color;
const float PI = 3.141592653589793;
// JWM_COSMIC_SKY_INCLUDE
// JWM_PLANET_SURFACE_INCLUDE
// JWM_EARTH_LAYERS_INCLUDE
// Original decorative fallback, not an observed star catalogue.
// Coherent slow drift only: no twinkle, extra textures or sample loops.
float sky_hash(vec2 p) {
    vec3 q = fract(vec3(p.xyx) * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}
float sky_noise(vec2 p) {
    vec2 cell = floor(p);
    // Use one cell for both the hash corners and the interpolation fraction.
    vec2 f = clamp(p - cell, vec2(0.0), vec2(1.0));
    f = f*f*(3.0-2.0*f);
    return mix(mix(sky_hash(cell), sky_hash(cell+vec2(1,0)), f.x),
               mix(sky_hash(cell+vec2(0,1)), sky_hash(cell+vec2(1,1)), f.x), f.y);
}
vec3 star_layer(vec2 pixel, float spacing, float seed, float brightness) {
    vec2 cell = floor(pixel / spacing) + seed;
    float h = sky_hash(cell);
    // Leave a margin so the complete star fits within its own cell.
    vec2 center = (0.15 + 0.7*vec2(h, sky_hash(cell+17.0))) * spacing;
    vec2 d = mod(pixel, spacing) - center;
    float radius = mix(0.40, 1.55, h*h);
    float core = 1.0-smoothstep(radius*0.25, radius+0.8, length(d));
    float glow = max(0.0, 1.0-dot(d,d)/16.0);
    glow = glow*glow*0.12;
    vec3 tint = mix(vec3(0.63,0.76,1.0), vec3(1.0,0.89,0.70), h);
    // Large-scale variations break up the regular cell distribution.
    float density = sky_noise(pixel / 380.0 + seed);
    float visible = step(mix(0.82, 0.32, density), h);
    return tint * (core+glow) * brightness * visible * (0.35+0.65*h*h);
}
vec3 procedural_background(vec2 pixel) {
    vec2 uv = (pixel-resolution*0.5)/max(resolution.y,1.0);
    // Diagonal milky band with a soft dust lane, scaled by screen height.
    float along = dot(uv,vec2(0.94,0.342));
    float across = dot(uv,vec2(-0.342,0.94)) - 0.08;
    float cloud = 0.55*sky_noise(vec2(along*3.0,across*9.0)+11.0)
                + 0.30*sky_noise(uv*19.0+37.0)
                + 0.15*sky_noise(uv*47.0+61.0);
    float band = exp(-across*across*20.0);
    float dust_distance = across+0.025*sin(along*4.0);
    float dust = exp(-(dust_distance*dust_distance)*320.0);
    dust *= 0.55 + 0.65*sky_noise(vec2(along*12.0, across*42.0)+83.0);
    float filaments = sky_noise(vec2(along*8.0, across*50.0)+23.0);
    vec3 sky = vec3(0.003,0.005,0.013);
    sky += mix(vec3(0.065,0.075,0.105),vec3(0.18,0.16,0.18),cloud)
           * band * (0.28+cloud) * (1.0-0.78*dust) * (0.65+0.35*filaments);
    sky += star_layer(pixel,23.0,5.0,0.30);
    sky += star_layer(pixel,59.0,43.0,0.66);
    sky += star_layer(pixel,137.0,91.0,0.90);
    return sky;
}

vec3 panorama_ray(vec2 pixel, out vec3 world_dx, out vec3 world_dy) {
    float scale = 2.0*tan(clamp(panorama_fov,0.001,110.0)*PI/360.0)
                / max(resolution.y,1.0);
    vec3 camera = vec3((pixel-resolution*0.5)*scale,1.0);
    float inverse_length = inversesqrt(dot(camera,camera));
    vec3 ray = camera*inverse_length;
    world_dx = panorama_view*(vec3(scale,0,0)-ray*(ray.x*scale))*inverse_length;
    world_dy = panorama_view*(vec3(0,scale,0)-ray*(ray.y*scale))*inverse_length;
    return panorama_view*ray;
}

vec3 galaxy_background(vec2 pixel) {
    if (panorama_enabled != 0) {
        vec3 dx,dy;
        vec3 ray = panorama_ray(pixel,dx,dy);
        // The catalogue mip footprint follows the sample grid. Locator
        // radii and camera coordinates always use physical screen pixels.
        vec2 step_px = motion_pass == 1 ? motion_rect.zw/motion_grid : vec2(1.0);
        // A fully entered volume samples its own orbiting star field. Keep
        // the catalogue view through the transition and on missing maps.
        bool local_sky = celestial_body == 11 && cosmic_focus_target > 0 && nebula_blend >= 1.0 && sky_enabled;
        vec3 color = local_sky ? vec3(0.0)
            : cosmic_sky_background(ray,dx*step_px.x,dy*step_px.y,sky_enabled,celestial_body == 11);
        if (celestial_body == 11) {
            vec3 background = color;
            if (nebula_blend < 1.0) color = cosmic_deep_sky(ray,dx,dy,color);
            if (cosmic_focus_target > 0 && nebula_blend > 0.0) {
                int target = cosmic_focus_target-1;
                vec4 credit = motion_pass == 0 ? cosmic_nebula_credit(pixel,resolution,target) : vec4(0.0);
                // Only a fully opaque native credit can skip its volume ray.
                if (credit.a < 1.0) {
                    vec2 screen = (pixel-resolution*0.5)/max(resolution.y,1.0);
                    vec3 volume = cosmic_nebula_volume(screen,target,background);
                    color = mix(color,volume,nebula_blend);
                }
                color = color*(1.0-credit.a)+credit.rgb;
            }
        }
        if (output_linear != 0 && celestial_body == 11) {
            return solar_hdr_tone(color);
        }
        return pow(max(color,vec3(0.0)),vec3(1.0/2.2));
    }
    bool moving = dot(sky_rotation, sky_rotation) > 0.5;
    // Preserve the original static framing exactly when motion is disabled.
    if (!moving && !sky_enabled) return procedural_background(pixel);
    vec2 uv = (pixel-resolution*0.5)/max(resolution.y,1.0);
    vec2 g = vec2(dot(uv,vec2(0.94,0.342)),dot(uv,vec2(-0.342,0.94))-0.08);
    vec2 sky_uv = vec2(0.57+g.x*0.22,0.5-g.y*0.44);
    vec2 sky_dx = vec2(0.94*0.22,0.342*0.44)/max(resolution.y,1.0);
    vec2 sky_dy = vec2(0.342*0.22,-0.94*0.44)/max(resolution.y,1.0);
    if (moving) {
        // Travel through the panorama, rather than spinning the canvas. The
        // aspect-correct ray stays within the texture poles on ultrawide views.
        vec3 view = vec3(g*(0.44*PI), 1.0);
        float inverse_length = inversesqrt(dot(view,view));
        vec3 ray = view*inverse_length;
        vec3 view_dx = vec3(0.94,-0.342,0.0)*(0.44*PI/max(resolution.y,1.0));
        vec3 view_dy = vec3(0.342,0.94,0.0)*(0.44*PI/max(resolution.y,1.0));
        vec3 ray_dx = (view_dx-ray*dot(ray,view_dx))*inverse_length;
        vec3 ray_dy = (view_dy-ray*dot(ray,view_dy))*inverse_length;
        mat2 roll = mat2(sky_rotation.x, -sky_rotation.y,
                         sky_rotation.y, sky_rotation.x);
        ray.xz = roll*ray.xz;
        ray_dx.xz = roll*ray_dx.xz;
        ray_dy.xz = roll*ray_dy.xz;
        sky_uv = vec2(0.57 + atan(ray.x,ray.z)/(2.0*PI),
                      0.5 - asin(clamp(ray.y,-1.0,1.0))/PI);
        sky_dx = equirect_gradient(ray,ray_dx);
        sky_dy = equirect_gradient(ray,ray_dy);
        if (!sky_enabled) {
            // A periodic spatial fallback: both sides meet at the same sample
            // and first derivative. Blend over the whole circumference so no
            // seam, reset or hard cut enters the view as new sky drifts in.
            float circumference = max(resolution.y,1.0)/0.22;
            float x = fract(sky_uv.x)*circumference;
            vec2 p = vec2(x, (0.5-sky_uv.y)*max(resolution.y,1.0)/0.44
                            + resolution.y*0.5);
            return mix(procedural_background(p),
                       procedural_background(p-vec2(circumference,0.0)),
                       smoothstep(0.0,circumference,x));
        }
    }
    // NASA SVS/Gaia catalogue panorama, decorative rather than a live sky.
    // Horizontal REPEAT joins catalogue longitude; latitude stays in [0,1].
    // The bundled JPEG is sampled as UNORM and dimmed in display space.
    return textureGrad(sky_map,sky_uv,sky_dx,sky_dy).rgb*0.34;
}

// All three axes remain defined at the poles and through a complete revolution.
vec3 earth_normal(vec3 n) {
    return view_to_body * n;
}

// This is artistic microscopic material grain, not invented geographic relief.
// Three incommensurate body-space waves have no longitude seam or polar pinch.
// Explicit normal differentials remove unresolved frequencies before they can
// sparkle during pointer motion. The ordinary unzoomed renderer is unchanged.
float detail_wave(vec3 n, vec3 dx, vec3 dy, vec3 frequency) {
    float footprint = max(abs(dot(dx, frequency)), abs(dot(dy, frequency)));
    float filtered = 1.0 - smoothstep(0.7, 2.2, footprint);
    return sin(dot(n, frequency)) * filtered;
}

float surface_grain(vec3 n, vec3 dx, vec3 dy) {
    if (surface_detail <= 1.2) return 0.0;
    float coarse = detail_wave(n, dx, dy, vec3(241.0, 313.0, 179.0))
                 * detail_wave(n, dx, dy, vec3(-193.0, 127.0, 269.0));
    float middle = detail_wave(n, dx, dy, vec3(617.0, -433.0, 839.0))
                 * detail_wave(n, dx, dy, vec3(709.0, 983.0, -547.0));
    float fine = detail_wave(n, dx, dy, vec3(1873.0, 1297.0, -1553.0))
               * detail_wave(n, dx, dy, vec3(-1637.0, 2141.0, 1181.0));
    return smoothstep(1.2, 4.0, surface_detail)
         * (coarse * 0.50 + middle * 0.32 + fine * 0.18);
}
// On the transient software grid a shaded sample covers several native pixels.
float raster_pitch() {
    if (motion_pass != 1) return 1.0;
    vec2 pitch = motion_rect.zw / motion_grid;
    return max(pitch.x,pitch.y);
}

// Apply aerial extinction to the stars as well as lighting the limb.
vec3 earth_sky(vec3 background, vec2 p, float radius2) {
    if (radius2 >= (1.0+AIR_TOP)*(1.0+AIR_TOP)) return background;
    vec3 limb = earth_normal(vec3(normalize(p),0.0));
    vec3 light = normalize(sun_direction);
    float altitude = max(0.0,sqrt(radius2)-1.0);
    vec4 deck = clouds_enabled
        ? cloud_limb(limb,view_to_body[2],light,vec3(0.0,1.0,0.0),
                     altitude,raster_pitch()/max(sphere_radius,1.0))
        : vec4(0.0);
    vec3 air = earth_air(pow(background,vec3(2.2)),0.0,dot(limb,light),
                         -dot(view_to_body[2],light),altitude,false,deck,0.0);
    return pow(max(air,vec3(0.0)),vec3(1.0/2.2));
}

vec3 earth_clouds(vec3 q, vec3 dx, vec3 dy) {
    vec2 uv = planet_uv(q);
    // Test the actual projected footprint before computing either gradient.
    // Both axes use the same angular pitch. Multiply the squared footprint
    // and the texel area by cos^4(latitude) to avoid divisions at this step.
    float cos2 = max(dot(q.xz,q.xz),1e-8);
    vec2 lon = q.z*vec2(dx.x,dy.x) - q.x*vec2(dx.z,dy.z);
    vec2 lat = vec2(dx.y,dy.y);
    vec2 footprint2 = lon*lon + lat*lat*cos2;
    float pitch = CLOUD_TEXEL*cos2;
    vec3 layers = max(footprint2.x,footprint2.y) < pitch*pitch
        ? textureLod(cloud_map,uv,0.0).rgb
        : textureGrad(cloud_map,uv,equirect_gradient(q,dx),equirect_gradient(q,dy)).rgb;
    return cloud_material(layers);
}

// LROC RGB and a body-fixed LOLA height in alpha share the same UV and
// mip chain. An opaque alpha channel is the original, unmodified sphere.
// The geometric normal determines the illuminated hemisphere.
const float MOON_RADIUS_M = 1737400.0;
const float MOON_HEIGHT_SCALE = 255.0 * 88.0 / MOON_RADIUS_M;

// Orthographic intersection with the radial height field, in camera space.
// All legal height codes (0..254) lie within 0.0065 reference radii.
const float MOON_MAX_R2 = 1.0065 * 1.0065;
float lunar_height(vec3 n, float lod) {
    return textureLod(earth_map, planet_uv(n), lod).a;
}
float lunar_radius(float height, float scale) {
    return 1.0 + (height - 128.0 / 255.0) * scale;
}
vec3 lunar_shell(vec2 p, float r2, float radius) {
    return vec3(p, sqrt(max(0.0, radius * radius - r2))) / radius;
}

struct LunarSection {
    float blend;
    float slope;
    float depth_span;
};

void lunar_intersection(vec2 p, float r2, float edge, inout vec3 n,
                        inout float coverage, inout LunarSection section) {
    // Fade subpixel geometry on small globes.
    float pixel_radius = sphere_radius / raster_pitch();
    if (pixel_radius <= 64.0 || r2 > MOON_MAX_R2 + 0.5 * edge) return;
    float relief = smoothstep(64.0, 128.0, pixel_radius);
    float scale = MOON_HEIGHT_SCALE * relief;
    float pitch = float(textureSize(earth_map, 0).x) / (2.0 * PI * pixel_radius);
    // Away from the horizon the camera ray is nearly radial. Reproject
    // onto the sampled shell and refine only where parallax is resolved.
    // At 3–5x radial foreshortening steep crater walls can hide one
    // another. Transition to the section sweep before the first folds.
    const float sweep_start = 0.90;
    const float sweep_full = 0.952;
    if (r2 < sweep_full) {
        // A radial pixel spans 1/cos(view) times as much ground near
        // the limb. Filter both projections over this footprint so a
        // subpixel camera motion cannot jump between unresolved slopes.
        // A custom map has alpha 255 everywhere. The elevation grid
        // excludes that code even after filtering, so the first terrain
        // lookup also detects the sentinel throughout the disc interior.
        float lod = log2(max(1.0, pitch / n.z));
        float height = lunar_height(earth_normal(n), lod);
        if (height >= 0.999) return;
        float radius = lunar_radius(height, scale);
        n = lunar_shell(p, r2, radius);
        float shift = abs(radius - 1.0) * sqrt(r2) * pixel_radius;
        if (shift > 0.25) {
            height = lunar_height(earth_normal(n), lod);
            radius = mix(radius, lunar_radius(height, scale), smoothstep(0.25, 1.0, shift));
            n = lunar_shell(p, r2, radius);
        }
        if (r2 <= sweep_start) return;
    } else if (texelFetch(earth_map, ivec2(0), 0).a == 1.0) {
        // At the limb we have no surface sample before the ridge search.
        return;
    }

    // Near grazing incidence multiple ridges can cross a ray. Sweep the
    // radial section front to back, including peaks beyond the tangent.
    // Fixed z samples follow the same section for adjacent radial pixels.
    // The sweep resolves the radial axis itself. Filter only across
    // the section to retain the peaks that form the silhouette.
    float lod = log2(max(1.0, pitch));
    vec2 axis = p * inversesqrt(r2);
    // The entire section spans just these two body-space vectors.
    vec3 radial = earth_normal(vec3(axis, 0.0));
    float inner = r2 - 0.5 * edge;
    float outer = r2 + 0.5 * edge;
    // Filtering preserves the code range 0..254. Apply the same fade as
    // the displaced surface, with a quarter code of rounding margin.
    float highest = 1.0 + (126.25 / 255.0) * scale;
    float bound = highest * highest;
    if (inner >= bound) {
        coverage = 0.0;
        return;
    }
    // Keep z = 0 on the grid at every scale. One extra knot on each
    // side supplies the adjacent slopes for the visible intervals.
    float density = mix(32.0, 160.0, smoothstep(144.0, 800.0, pixel_radius));
    float start = 1.0 + ceil(density * sqrt(max(0.0, 1.0 - inner / bound)));
    float peak = 0.0, previous = 0.0, previous_radius = 1.0;
    float first = 0.0, second = 0.0, tilt = 0.0;
    float previous_slope = 0.0, carry = 0.0;
    for (int i = 0; i < 72; ++i) {
        float z = (start - float(i)) / density;
        float xy2 = 1.0 - z * z;
        if (carry == 0.0 && z < 0.0 && xy2 * bound <= max(peak, inner)) break;
        float height = lunar_height(radial * sqrt(xy2) + view_to_body[2] * z, lod);
        float radius = lunar_radius(height, scale);
        float projected = xy2 * radius * radius;
        float slope = radius - previous_radius;
        tilt += carry * slope;
        carry = 0.0;
        if (peak >= outer) break;

        // Only the part extending past all nearer ridges is visible.
        // Integrate depth in local grid units to retain subpixel precision.
        float lo = max(peak, inner);
        float hi = min(projected, outer);
        if (hi > lo) {
            float weight = hi - lo;
            float t = (projected - 0.5*(lo + hi)) / (projected - previous);
            float width = weight / (projected - previous);
            float variance = width*width / 12.0;
            float center = float(i) - t;
            first += weight * center;
            second += weight * (center*center + variance);
            // Integrate the quadratic B-spline of the three slope
            // samples. Defer the last term until its knot is available.
            float a = 0.5 * (t*t + variance);
            float b = a + 0.5 - t;
            tilt += weight * ((1.0-a-b)*slope + a*previous_slope);
            carry = weight * b;
        }
        peak = max(peak, projected);
        previous_slope = slope;
        previous = projected;
        previous_radius = radius;
    }
    coverage = 1.0 - smoothstep(peak - 0.5 * edge, peak + 0.5 * edge, r2);
    if (peak <= inner) return;
    float weight = min(peak, outer) - inner;
    float mean = first / weight;
    float hit_z = (start - mean) / density;
    section.blend = relief * smoothstep(sweep_start, sweep_full, r2);
    section.slope = density * tilt / weight;
    // Width of a uniform interval with the same depth variance.
    section.depth_span = sqrt(max(0.0, 12.0*(second/weight - mean*mean))) / density;
    vec3 hit = vec3(axis * sqrt(1.0 - hit_z * hit_z), hit_z);
    n = normalize(mix(n, hit, section.blend));
}

float lunar_visibility(vec3 n, vec3 sun, float mu, float height, float step_angle,
                       float lod, float pixel_spread) {
    return terrain_visibility(earth_map,MOON_HEIGHT_SCALE,0.00465,
                              n,sun,mu,height,step_angle,lod,pixel_spread);
}

vec2 lunar_slopes(vec2 uv, vec2 u, vec2 v, float lod) {
    return terrain_slopes(earth_map,uv,u,v,lod);
}

float lunar_diffuse(vec3 n, vec3 sun, float mu, float view_cos, float height,
                    vec2 uv, vec2 dx, vec2 dy, LunarSection section) {
    float visibility = 1.0;
    float incidence = mu;
    float emission = view_cos;
    float latitude_cos = length(n.xz);
    // At and beyond the tangent the view fade below is exactly zero.
    if (mu > 0.0 && view_cos > 0.0 && height < 0.999 && latitude_cos > 0.01) {
        vec2 size = vec2(textureSize(earth_map, 0));
        // Stop at the native elevation grid even for the 8K colour map.
        // Meridians converge near the poles. Compensate their spacing in
        // both the LOD and the east-west baseline to avoid radial streaks.
        float polar = mix(latitude_cos, 1.0, smoothstep(0.15, 0.4, latitude_cos));
        vec2 metric = size * vec2(polar, 1.0);
        vec2 x = dx * metric, y = dy * metric;
        float footprint = sqrt(max(dot(x,x), dot(y,y)));
        float texels = max(max(1.0, size.x / 4096.0), footprint);
        vec2 step_uv = vec2(texels) / size;
        float lod = log2(max(1.0, footprint));
        vec2 u = vec2(step_uv.x / polar, 0.0), v = vec2(0.0, step_uv.y);
        // Magnified terrain has four bilinear taps at level zero. Keep
        // that level literal so the sampler can bypass mip selection.
        vec2 slope = lod == 0.0 ? lunar_slopes(uv,u,v,0.0) : lunar_slopes(uv,u,v,lod);
        float angle = 2.0 * PI * step_uv.x;
        // At grazing light a single 88 m rounding step can turn an
        // almost level crater floor into a staircase of black squares.
        // Express both terrain and solar rise over the two-tap baseline
        // in height codes. Fade only the uncertain normal, leaving the
        // measured relief and slopes above four codes intact.
        float rise = 2.0 * angle * mu / MOON_HEIGHT_SCALE;
        float signal = dot(slope,slope) + rise * rise;
        slope *= smoothstep(1.0, 16.0, signal * (255.0*255.0));
        vec3 e = vec3(n.z,0.0,-n.x) / latitude_cos;
        vec3 north = cross(n,e);
        vec3 tilt = (slope.y * north - (slope.x * polar / latitude_cos) * e) * (0.5 * MOON_HEIGHT_SCALE / angle);
        // At the pole longitude is undefined, and unresolved features
        // disappear as the footprint grows. Keep silhouette coverage fixed.
        float resolved = smoothstep(0.01,0.10,latitude_cos) * smoothstep(0.0,0.12,view_cos)
                       * (1.0-smoothstep(0.04,0.16,angle));
        if (section.blend > 0.0) {
            // Replace only the component along the swept section. The
            // map still supplies the slope running around the limb.
            vec3 along = view_to_body[2] - n*view_cos;
            float radial_slope = dot(tilt,along) / (1.0 - view_cos*view_cos);
            tilt += along * (section.slope - radial_slope) * section.blend;
        }
        tilt *= resolved;
        float norm = inversesqrt(1.0 + dot(tilt,tilt));
        float local_mu = clamp((mu + dot(tilt,sun)) * norm,0.0,1.0);
        incidence = mix(mu,local_mu,smoothstep(0.0,0.018,mu));
        emission = clamp((view_cos + dot(tilt,view_to_body[2])) * norm,0.0,1.0);
        // Both reflectance terms vanish on a back-facing slope. Skip the
        // horizon march (and its polar height correction) there and where
        // the footprint has already faded out terrain shadows.
        if (mu < 0.38 && incidence > 0.0 && resolved > 0.0) {
            // The colour lookup already supplied this exact level when
            // both gradients fit in one texel even before convergence.
            if (polar < 1.0 && footprint > polar)
                height = textureLod(earth_map, uv, lod).a;
            // Estimate the variation in ray clearance over roughly half
            // a pixel diagonal. Convert to an angular width at each
            // blocker, keeping distant shadows sharper than nearby ones.
            float pitch = 2.0 * PI * footprint / size.x;
            // Two ridges in one pixel can span much more terrain than
            // the spherical footprint. Keep the flat-ground term exact.
            float span = max(pitch, section.depth_span * section.blend);
            float spread = 0.65 * (pitch * mu + span * length(tilt));
            visibility = mix(1.0,lunar_visibility(n,sun,mu,height,angle,lod,spread),resolved);
        }
    }
    float lommel = incidence / max(incidence + emission,0.08);
    return visibility * (0.48 * incidence + 0.52 * lommel);
}

vec3 finalize_frag(vec3 encoded) {
    return output_linear != 0 ? pow(max(encoded, vec3(0.0)), vec3(2.2)) : encoded;
}

void main() {
    vec2 pixel = gl_FragCoord.xy - canvas_origin;
    if (motion_pass == 2) {
        // Unit zero now holds the motion target. Clamp to its initialized region
        // so a portrait or shared clip never reads another output's pixels.
        vec2 pos = (gl_FragCoord.xy-motion_rect.xy)*motion_grid/motion_rect.zw;
        pos = clamp(pos,vec2(0.5),motion_grid-0.5);
        vec3 rgb = textureLod(earth_map,pos/vec2(textureSize(earth_map,0)),0.0).rgb;
        if (celestial_body == 11 && cosmic_focus_target > 0 && nebula_blend > 0.0 && deep_sky_mapped) {
            vec4 credit = cosmic_nebula_credit(pixel,resolution,cosmic_focus_target-1);
            if (credit.a > 0.0) {
                vec3 linear = pow(rgb,vec3(2.2))*(1.0-credit.a)+credit.rgb;
                rgb = pow(linear,vec3(1.0/2.2));
            }
        }
        frag_color = vec4(rgb,1.0);
        return;
    }
    if (motion_pass == 1)
        pixel = motion_rect.xy + gl_FragCoord.xy*motion_rect.zw/motion_grid - canvas_origin;
    int body = celestial_body == 0 ? (moon_material ? 9 : 3) : celestial_body - 1;
    vec2 p = (pixel - resolution * 0.5) / max(sphere_radius, 1.0);
    float radius2 = dot(p, p);
    // Complete the square along the orthographic ray in the spheroid's
    // metric. The minimum gives the projected ellipse (also used for mouse
    // picking); its depth shifts off the equator when the pole tilts.
    bool giant = body >= 5 && body <= 8;
    float flatten = 0.0, quadratic = 1.0, tangent_z = 0.0;
    vec3 view = view_to_body[2];
    if (giant) {
        float k = polar_ratio[clamp(body,5,8)];
        flatten = 1.0/(k*k)-1.0;
        quadratic = 1.0 + flatten*view.y*view.y;
        float axis = dot(p,vec2(view_to_body[0].y,view_to_body[1].y));
        tangent_z = -flatten*axis*view.y/quadratic;
        radius2 += flatten*axis*axis/quadratic;
    }
    // One framebuffer pixel of analytic silhouette coverage, stable over motion.
    float edge = max(fwidth(radius2), 0.000001);
    float coverage = 1.0 - smoothstep(1.0-edge*0.5, 1.0+edge*0.5, radius2);
    vec3 n = vec3(p, sqrt(max(0.0, 1.0 - radius2)));
    if (radius2 > 1.0) n.xy *= inversesqrt(radius2);
    LunarSection lunar_section = LunarSection(0.0,0.0,0.0);
    if (moon_material) lunar_intersection(p, radius2, edge, n, coverage, lunar_section);
    // One sky evaluation site keeps the inlined nebula integrator out of
    // each material branch. Fully covered planet pixels still skip it.
    vec3 background = vec3(0.0);
    if (body == 10 || coverage < 1.0) {
        background = galaxy_background(pixel);
        if (body == 3) background = earth_sky(background,p,radius2);
        // Partial solar pixels need the glow behind the disc as well. Using
        // bare sky here produces a dark seam between photosphere and halo.
        if (body == 0) {
            background = planet_solar_sky(background,earth_normal(vec3(p,0.0)),radius2,
                sphere_radius,resolution,raster_pitch()/max(sphere_radius,1.0),cosmic_scientific!=0);
        }
    }
    if (body == 10) {
        frag_color = vec4(panorama_enabled != 0 && output_linear != 0 ? background : finalize_frag(background), 1.0);
        return;
    }
    if (coverage < 1.0 && body != 3) {
        vec3 limb = view_to_body*vec3(p,tangent_z);
        limb.y *= 1.0 + flatten;
        background += planet_halo(body,normalize(limb),sun_direction,radius2);
    }
    float inverse_radius = raster_pitch()/max(sphere_radius,1.0);
    float surface_z = giant ? tangent_z + n.z*inversesqrt(quadratic) : n.z;
    vec4 foreground = vec4(0.0);
    if (body == 6 || body == 7) {
        bool in_front;
        vec4 ring = body == 6
            ? planet_saturn_ring(p,surface_z,view_to_body,sun_direction,
                inverse_radius,cosmic_scientific!=0,coverage>=1.0,in_front)
            : planet_uranus_ring(p,surface_z,view_to_body,sun_direction,
                inverse_radius,cosmic_scientific!=0,coverage>=1.0,in_front);
        if (in_front && coverage > 0.0) foreground = ring;
        else background = planet_ring_over(background,ring);
    }
    if (coverage <= 0.0) {
        frag_color = vec4(finalize_frag(background),1.0);
        return;
    }
    // Orientation changes the view; Earth sunlight remains in geographic space.
    vec3 earth_n, normal_dx, normal_dy, surface_n;
    float emission = n.z, ring_shadow = 1.0;
    if (giant) {
        vec3 position = view_to_body*vec3(p,surface_z);
        surface_n = normalize(position + vec3(0.0,flatten*position.y,0.0));
        emission = max(0.0,dot(surface_n,view));
        // Illumination follows the surface normal. Mapped latitudes follow
        // the radius vector; differentiate the hit, then its normalization.
        float inv_length = inversesqrt(dot(position,position));
        earth_n = position*inv_length;
        vec3 slope = surface_n/max(emission,sqrt(inverse_radius));
        vec3 dx = (view_to_body[0]-view*dot(slope,view_to_body[0]))*inverse_radius;
        vec3 dy = (view_to_body[1]-view*dot(slope,view_to_body[1]))*inverse_radius;
        if (body == 6)
            ring_shadow = solar_ring_shadow(position,dx,dy,vec3(0,1,0),
                                             normalize(sun_direction),0.00465/9.58);
        normal_dx = (dx-earth_n*dot(earth_n,dx))*inv_length;
        normal_dy = (dy-earth_n*dot(earth_n,dy))*inv_length;
    } else {
        earth_n = earth_normal(n);
        surface_n = earth_n;
        // Bound the tangent differential by one pixel's curved-surface footprint.
        float normal_z = max(abs(n.z),sqrt(inverse_radius));
        normal_dx = earth_normal(vec3(inverse_radius,0.0,-p.x*inverse_radius/normal_z));
        normal_dy = earth_normal(vec3(0.0,inverse_radius,-p.y*inverse_radius/normal_z));
    }
    vec2 uv = planet_uv(earth_n);
    vec2 uv_dx = equirect_gradient(earth_n,normal_dx);
    vec2 uv_dy = equirect_gradient(earth_n,normal_dy);
    if (body != 3 && body != 9) {
        vec3 albedo = surface_mapped
            ? pow(planet_mapped_color(body,earth_map,uv,uv_dx,uv_dy),vec3(2.2))
            : planet_display_albedo(body,earth_n,max(length(normal_dx),length(normal_dy)),cosmic_scientific!=0);
        vec3 color;
        if (body == 4 && surface_mapped && mars_height_enabled != 0) {
            float diffuse = mars_light(mars_height_map,earth_n,normalize(sun_direction),view,
                                       uv,uv_dx,uv_dy,vec2(0.44,0.08));
            color = planet_expose(albedo,albedo*diffuse);
        } else {
            color = planet_shade(body,surface_n,sun_direction,emission,albedo,ring_shadow,cosmic_scientific!=0);
        }
        if (coverage < 1.0) color = mix(background,color,coverage);
        if (body == 6 || body == 7) color = planet_ring_over(color,foreground);
        frag_color = vec4(finalize_frag(color),1.0);
        return;
    }
    vec4 material = textureGrad(earth_map,uv,uv_dx,uv_dy);
    vec3 surface = material.rgb;
    float grain = surface_grain(earth_n, normal_dx, normal_dy);
    vec3 sun = normalize(sun_direction);
    float light = dot(earth_n, sun);
    float view_cos = max(0.0, n.z);
    float mu = max(light, 0.0);
    // Airless regolith has strong backscatter and a softly modelled limb.
    // The LROC mosaic supplies real maria/craters; no invented bump geography.
    if (moon_material) {
        // Fine grain modulates albedo only. The topography in A is
        // independent of the phase and uses the same map coordinates.
        float diffuse = lunar_diffuse(earth_n,sun,mu,view_cos,material.a,uv,uv_dx,uv_dy,lunar_section);
        // The illuminated fraction of Earth seen from the Moon is the
        // complement of lunar phase. Use it for a softly limb-darkened
        // earthshine exposure, independent of decorative map rotation.
        // Direct sunlight remains confined to the geometric dayside.
        float phase = clamp(dot(view_to_body[2],sun),-1.0,1.0);
        float earth_fraction = 0.5-0.5*phase;
        float fill = (0.010+0.007*earth_fraction*earth_fraction)*(0.68+0.32*view_cos);
        vec3 gain = vec3(0.82,0.93,1.10)*fill + 1.20*diffuse;
        vec3 color = surface * pow(gain*(1.0+0.065*grain),vec3(1.0/2.2));
        // Opaque lunar pixels must not evaluate a panorama or procedural stars.
        if (coverage < 1.0) color = mix(background,color,coverage);
        frag_color = vec4(finalize_frag(color), 1.0);
        return;
    }
    vec3 albedo = pow(surface, vec3(2.2));
    float shadow = 0.0;
    if (clouds_enabled && light > 0.0) {
        shadow = earth_cloud_shadow(earth_n,sun,normal_dx,normal_dy);
    }
    // The Blue Marble water mask is an approximation based on ocean chroma.
    float water = smoothstep(0.008,0.075,surface.b-max(surface.r,surface.g)*0.90);
    water *= 1.0-smoothstep(0.5,1.35,surface.r+surface.g+surface.b);
    albedo *= 1.0 + mix(0.050,0.012,water)*grain;
    albedo = mix(albedo,max(albedo,vec3(0.005,0.038,0.092)),water*0.93);

    // Direct sunlight ends at the geometric terminator. Skylight fades out
    // at civil twilight. Only the direct component receives the projected shadow.
    float daylight = smoothstep(-0.104528,0.32,light);
    float grazing = 1.0-smoothstep(0.0,0.26,mu);
    vec3 direct_tint = mix(vec3(1.0),vec3(1.0,0.66,0.39),grazing);
    vec3 sky_tint = mix(vec3(0.32,0.51,1.0),vec3(0.87,0.94,1.0),daylight);
    vec3 irradiance = vec3(0.0035,0.006,0.012)
        + 0.94*mu*direct_tint*(1.0-0.76*shadow) + 0.14*daylight*sky_tint;
    vec3 color_linear = albedo*irradiance;
    if (clouds_enabled && light < -0.018) {
        color_linear += earth_mapped_lights(uv,uv_dx,uv_dy,light,view_cos);
    }
    float footprint = sqrt(max(dot(normal_dx,normal_dx),dot(normal_dy,normal_dy)));
    float glint = earth_ocean_reflection(earth_n,sun,view_to_body[2],footprint);
    // Compress the GGX peak before the globe's gamma transfer.
    color_linear += vec3(0.96,0.94,0.88) * direct_tint * glint/(1.0+glint)
                  * water*(1.0-0.96*shadow);

    vec4 upper_cloud = vec4(0.0);
    if (clouds_enabled) {
        color_linear = earth_cloud_volume(color_linear,earth_n,view_to_body[2],sun,
                                          normal_dx,normal_dy,vec3(0.0),vec3(0.0),
                                          vec3(0.0,1.0,0.0),upper_cloud);
    }

    color_linear += earth_aurora(earth_n, sun, view_cos, cosmic_scientific != 0, footprint);
    color_linear = earth_air(color_linear,view_cos,light,-dot(view_to_body[2],sun),
                              0.0,true,upper_cloud,shadow);
    if (output_linear != 0) {
        vec3 hdr = solar_hdr_tone(color_linear);
        if (coverage < 1.0) hdr = mix(pow(max(background,vec3(0.0)),vec3(2.2)), hdr, coverage);
        frag_color = vec4(hdr, 1.0);
        return;
    }
    vec3 color = pow(max(color_linear, vec3(0.0)), vec3(1.0/2.2));
    if (coverage < 1.0) color = mix(background,color,coverage);
    frag_color = vec4(color, 1.0);
}
