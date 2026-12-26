// Both projections use the same body-fixed observations. The R/A channels
// store cloud density and inverted VIIRS night intensity. The maps are historical
// composites, so neither the spectral colours nor the weather are live.
// The NASA image constrains horizontal coverage. The 2–14 km vertical
// extent and conversion to optical depth are display approximations.
// Heights are in Earth radii. Each projection supplies body-fixed samples.
const float CLOUD_BASE = 0.00032;
const float CLOUD_TOP = 0.00220;
float earth_clouds(vec3 n, vec3 dx, vec3 dy);

float cloud_depth(float coverage) {
    return coverage * (0.76 + 2.32 * coverage * coverage);
}

// Positive exit distance to a concentric sphere from the surface. This
// rationalized form retains precision at the zenith on mobile GPUs.
float cloud_exit(float mu, float height) {
    float h2 = height * (2.0 + height);
    return h2 / (sqrt(mu * mu + h2) + mu);
}

// Transfer surface ray differentials to a sphere at the sample altitude.
// In the orthographic projection dview is zero. Never take derivatives
// across the longitude seam or across branches at the limb.
float cloud_sample(vec3 p, vec3 direction, vec3 dx, vec3 dy) {
    float inv_radius = inversesqrt(dot(p,p));
    vec3 n = p * inv_radius;
    vec3 slope = direction / max(dot(n,direction),0.02);
    dx = (dx - slope * dot(dx,n)) * inv_radius;
    dy = (dy - slope * dot(dy,n)) * inv_radius;
    return earth_clouds(n,dx,dy);
}

// A single sample in the upper deck estimates the solar optical depth
// above a ground point. Limit the length of unresolved grazing shadows.
float earth_cloud_shadow(vec3 n, vec3 sun, vec3 dx, vec3 dy) {
    float mu = max(dot(n,sun),0.0);
    float t = cloud_exit(mu,0.00185);
    float c = cloud_sample(n + sun*t,sun,dx,dy);
    return 1.0 - exp(-cloud_depth(c)/max(0.24,mu+t));
}

// Integrate extinction front to back through the spherical layer.
// The three strata share a sample when their parallax is below both
// the screen and source resolution. No noise, wind or temporal jitter.
vec3 earth_cloud_volume(vec3 ground, vec3 n, vec3 view, vec3 sun,
                        vec3 dx, vec3 dy, vec3 dvx, vec3 dvy) {
    float mu = clamp(dot(n,view),0.0,1.0);
    float t0 = cloud_exit(mu,CLOUD_BASE);
    float t1 = cloud_exit(mu,CLOUD_TOP);
    float span = t1 - t0;
    float mid = (t1 + t0) * 0.5;
    vec3 p = n + mid*view;
    float center = cloud_sample(p,view,dx+mid*dvx,dy+mid*dvy);
    float footprint = max(2.0*PI/2048.0,max(length(dx),length(dy)));
    float parallax = span * sqrt(max(0.0,1.0-mu*mu));
    float resolved = smoothstep(0.35,0.95,parallax/footprint);
    vec3 depth = vec3(cloud_depth(center));
    if (resolved > 0.0) {
        float a = mid + span/3.0, b = mid - span/3.0;
        float upper = cloud_sample(n+a*view,view,dx+a*dvx,dy+a*dvy);
        float lower = cloud_sample(n+b*view,view,dx+b*dvx,dy+b*dvy);
        depth.xz = mix(depth.xz,vec2(cloud_depth(upper),cloud_depth(lower)),resolved);
    }
    float column = dot(depth,vec3(1.0/3.0));
    if (column <= 0.0) return ground;

    // Beer-Lambert transmittance at the back of each stratum. Differences
    // give the contribution of each cell, including occultation by cells
    // closer to the camera. A slant view sees a longer column.
    vec3 tau = depth * (span/(3.0*(CLOUD_TOP-CLOUD_BASE)));
    const vec3 night = vec3(0.00065,0.0011,0.0020);
    float light = dot(normalize(p),sun);
    float total = exp(-(tau.x+tau.y+tau.z));
    // With no incident sunlight every cell has the same source.
    // Preserve the entire optical depth, including the two side taps.
    if (light <= -0.066) return ground*total + night*(1.0-total);
    vec3 through = vec3(exp(-vec2(tau.x,tau.x+tau.y)),total);
    vec3 weight = vec3(1.0,through.xy) - through;
    float twilight = smoothstep(-0.066,0.085,light);
    vec3 tint = mix(vec3(1.0,0.35,0.115),vec3(0.92,0.96,1.0),
                    smoothstep(-0.02,0.20,light));
    // Follow sunlight from the middle of the volume towards its upper
    // stratum. At a low Sun angle this crosses a different cloud column
    // than the ray from the ground. Fixed in world space, without jitter.
    float opacity = 1.0 - through.z;
    float slant = 1.0/(3.0*max(light,0.12));
    float overhead = column, top = 1.0;
    if (light > 0.02 && light < 0.90 && opacity > 0.02) {
        const float deck = CLOUD_TOP - (CLOUD_TOP-CLOUD_BASE)/12.0;
        float delta = deck*(2.0+deck) - mid*(2.0*mu+mid);
        float along = dot(p,sun);
        float path = delta / (sqrt(along*along+delta) + along);
        float lateral = path * sqrt(1.0-light*light);
        // Skip unresolved displacement on small or moving views. The
        // upper bound above follows from the native 2048-wide footprint.
        if (lateral > 0.20*footprint) {
            vec3 slope = view / max(dot(p,view),0.02);
            vec3 px = dx + mid*dvx, py = dy + mid*dvy;
            px -= slope*dot(px,p);
            py -= slope*dot(py,p);
            float cover = cloud_sample(p+sun*path,sun,px,py);
            float visible = smoothstep(0.02,0.12,light) * smoothstep(0.02,0.15,opacity);
            float resolve = smoothstep(0.20,0.85,lateral/footprint);
            overhead = mix(column,cloud_depth(cover),visible*resolve);
            // Excess density on the solar path also screens the first
            // visible half-cell, even when looking down on the deck.
            top = exp(-0.5*max(overhead-column,0.0)*slant);
        }
    }
    float beam = exp(-overhead*slant);
    float direct = dot(weight,vec3(1.0,beam,beam*beam));
    float forward = pow(max(0.0,-dot(view,sun)),12.0);
    vec3 fill = night + tint*0.115*twilight;
    vec3 sunlight = tint*(1.20*max(light,0.0) + 0.11*forward*twilight);
    // Keep an isotropic fraction of the diffuse fill in shadow.
    float scatter = 0.32*opacity + top*(0.32*opacity + 0.36*direct);
    return ground*through.z + fill*opacity + sunlight*scatter;
}

// This lookup always uses ground coordinates. A second, wider mip footprint
// gives a faint light spill without a screen-space blur or another render pass.
vec3 earth_mapped_lights(vec2 uv, vec2 dx, vec2 dy, float mu, float view_cos) {
    float inverse_lights = textureGrad(cloud_map, uv, dx, dy).a;
    vec2 size = vec2(textureSize(cloud_map, 0));
    float footprint = max(length(dx * size), length(dy * size));
    float lod = max(2.4, 1.35 + log2(max(footprint, 1.0)));
    float spill = max(0.0, 1.0 - textureLod(cloud_map, uv, lod).a - 0.009);
    float fade = (1.0 - smoothstep(-0.208, -0.018, mu)) * smoothstep(0.0, 0.32, view_cos);
    return earth_night_emission(inverse_lights, mu, view_cos)
         + vec3(0.42, 0.13, 0.024) * spill * fade;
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

// Spherical Earth air column. Height and distance are in equatorial radii.
// Approximate RGB Rayleigh vertical optical depths at 680, 550 and 440 nm,
// plus a small, well-mixed aerosol component. No per-pixel LUT or ray march.
const float AIR_H = 8.0 / 6371.0;
const float AIR_TOP = 0.018;
const vec3 AIR_R = vec3(0.0464, 0.108, 0.2648);
// Effective long-path absorption, including the visible ozone band.
const vec3 AIR_TAU = AIR_R + vec3(0.009) + vec3(0.050,0.036,0.005);
const vec3 AIR_SCATTER = AIR_R + vec3(0.0081);

// Interpolate the plane-parallel secant and the finite tangent half column
// sqrt(pi R / 2H) of an exponential density on a sphere.
float air_mass(float cosine) {
    return 2.0 / (cosine + sqrt(cosine*cosine + 8.0*AIR_H/PI));
}

// Split the exponential column at ~11 km. The upper quarter of its mass
// can still illuminate the lower layer when the latter is in shadow.
const float AIR_UPPER = 0.25;
const float AIR_SPLIT = -log(AIR_UPPER)*AIR_H;

// Couple two isotropic sources with a two-stream quadrature (+/-1/sqrt(3)).
// Each row of K integrates from a layer midpoint to both boundaries. A ray
// entering the other layer traverses half of its own layer first. Solve
// D = K (beam + D) once for all orders >= 2. All coefficients are constant.
void air_multiple(vec3 low, vec3 high, out vec3 diffuse_low, out vec3 diffuse_high) {
    const vec3 albedo = AIR_SCATTER/AIR_TAU;
    const vec3 path = -0.5*1.7320508*AIR_TAU;
    const vec3 tl = exp(path*(1.0-AIR_UPPER));
    const vec3 th = exp(path*AIR_UPPER);
    const vec3 a = 1.0-albedo*(1.0-tl);
    const vec3 d = 1.0-albedo*(1.0-th);
    const vec3 b = 0.5*albedo*tl*(1.0-th*th);
    const vec3 c = 0.5*albedo*th*(1.0-tl*tl);
    const vec3 det = a*d-b*c;
    diffuse_low = (d/det-1.0)*low + (b/det)*high;
    diffuse_high = (c/det)*low + (a/det-1.0)*high;
}

vec3 air_beam(float mu, float height, float density) {
    // A solar ray below the local horizontal crosses both sides of the
    // tangent unless the solid planet blocks it. Smooth the finite layer.
    float horizon = sqrt(2.0*height);
    float lit = smoothstep(-horizon-0.022, -horizon+0.022, mu);
    if (lit <= 0.0) return vec3(0.0);
    float column = density*air_mass(abs(mu));
    if (mu < 0.0) {
        float tangent = max(0.0,height-0.5*mu*mu);
        column = 2.0 * exp(-tangent/AIR_H) * air_mass(0.0) - column;
    }
    return lit*exp(-AIR_TAU*column);
}

vec3 air_phase(float phase_cos) {
    float rayleigh = 0.75*(1.0+phase_cos*phase_cos);
    const float g = 0.76;
    float q = 1.0 + g*g - 2.0*g*clamp(phase_cos,-1.0,1.0);
    float mie = (1.0-g*g)/(q*sqrt(q));
    return (AIR_R*rayleigh + vec3(0.0081*mie))/AIR_TAU;
}

// Project the solar zenith onto each layer along one half of a curved
// sightline. Above the split, retain the lower layer as a diffuse emitter.
void air_sources(float mu, float view_cos, float along, float altitude,
                 float density, vec3 phase, out vec3 low, out vec3 high) {
    vec2 mid = 0.5*vec2(max(density,AIR_UPPER)+AIR_UPPER, min(density,AIR_UPPER));
    vec2 height = -log(mid)*AIR_H;
    vec2 rise = max(height-altitude,vec2(0.0));
    vec2 distance_to_layer = sqrt(view_cos*view_cos+2.0*rise)-view_cos;
    vec2 zenith = (mu+along*distance_to_layer)/(1.0+rise);
    vec3 l = air_beam(zenith.x,height.x,mid.x);
    vec3 h = air_beam(zenith.y,height.y,mid.y);
    vec3 dl, dh;
    air_multiple(l,h,dl,dh);
    low = phase*l + (AIR_SCATTER/AIR_TAU)*dl;
    high = phase*h + (AIR_SCATTER/AIR_TAU)*dh;
}

// Integrate the two constant sources in ray order. The upper mass starts
// at the shell intersection, where the ray is steeper than at the tangent.
// mu is the solar zenith cosine at the surface or tangent, phase_cos is
// dot(camera ray, sunlight direction). Inputs and compositing are linear.
vec3 earth_air(vec3 color, float view_cos, float mu, float phase_cos,
               float altitude, bool ground) {
    if (altitude >= AIR_TOP) return color;
    float density = exp(-altitude/AIR_H);
    float mass = density*air_mass(view_cos);
    if (ground && mu < -0.16) return color*exp(-AIR_TAU*mass);
    float split_cos = sqrt(view_cos*view_cos+2.0*max(AIR_SPLIT-altitude,0.0));
    float upper = min(density,AIR_UPPER)*air_mass(split_cos);
    vec3 tl = exp(-AIR_TAU*(mass-upper));
    vec3 th = exp(-AIR_TAU*upper);
    float grazing = 1.0-smoothstep(0.0,0.39,view_cos);
    vec3 exposure = mix(vec3(0.155,0.142,0.176), vec3(0.068,0.295,0.65), grazing);
    vec3 phase = air_phase(phase_cos);
    vec3 low, high;
    if (!ground) {
        air_sources(mu,view_cos,phase_cos,altitude,density,phase,low,high);
        color = mix(high*exposure,color,th);
        color = mix(low*exposure,color,tl);
    }
    air_sources(mu,view_cos,-phase_cos,altitude,density,phase,low,high);
    color = mix(low*exposure,color,tl);
    return mix(high*exposure,color,th);
}
