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
    vec3 through = exp(-vec3(tau.x,tau.x+tau.y,tau.x+tau.y+tau.z));
    vec3 weight = vec3(1.0,through.xy) - through;
    float light = dot(normalize(p),sun);
    float twilight = smoothstep(-0.066,0.085,light);
    vec3 tint = mix(vec3(1.0,0.35,0.115),vec3(0.92,0.96,1.0),
                    smoothstep(-0.02,0.20,light));
    // The sun traverses more cloud to reach the lower cells. Retain
    // diffuse fill where the direct beam is strongly attenuated.
    float sun_depth = column/max(light,0.12);
    float beam = exp(-sun_depth/3.0);
    float direct = dot(weight,vec3(1.0,beam,beam*beam));
    float opacity = 1.0 - through.z;
    float forward = pow(max(0.0,-dot(view,sun)),12.0);
    vec3 fill = vec3(0.00065,0.0011,0.0020) + tint*0.115*twilight;
    vec3 sunlight = tint*(1.20*max(light,0.0) + 0.11*forward*twilight);
    return ground*through.z + fill*opacity + sunlight*(0.64*opacity+0.36*direct);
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

// Isotropic higher orders in a two-stream slab. At the quadrature ordinates
// +/-1/sqrt(3), average the fractions re-intercepted above and below this
// layer. If b is the probability of another scattering event, the source
// from orders 2..infinity is the isotropic first source times b/(1-b).
vec3 air_multiple(float density) {
    vec3 optical = 1.7320508 * AIR_TAU;
    vec3 escape = 0.5 * (exp(-optical*density) + exp(-optical*(1.0-density)));
    vec3 bounce = (1.0-escape) * AIR_SCATTER / AIR_TAU;
    return bounce / (1.0-bounce);
}

vec3 air_source(float mu, float height, float density, float phase_cos) {
    // The solid planet blocks even a long solar chord. An elevated layer
    // remains lit past geometric sunset. Soften over its finite height.
    float horizon = sqrt(2.0*height);
    float lit = smoothstep(-horizon-0.022, -horizon+0.022, mu);
    if (lit <= 0.0) return vec3(0.0);
    float column = density * air_mass(abs(mu));
    if (mu < 0.0) {
        float tangent = max(0.0,height-0.5*mu*mu);
        column = 2.0 * exp(-tangent/AIR_H) * air_mass(0.0) - column;
    }
    vec3 beam = exp(-AIR_TAU*column);
    float rayleigh = 0.75*(1.0+phase_cos*phase_cos);
    // Henyey-Greenstein phase of the aerosol fraction.
    const float g = 0.76;
    float q = 1.0 + g*g - 2.0*g*clamp(phase_cos,-1.0,1.0);
    float mie = (1.0-g*g)/(q*sqrt(q));
    vec3 single = AIR_R*rayleigh + vec3(0.0081*mie);
    return lit*beam*(single + AIR_SCATTER*air_multiple(density))/AIR_TAU;
}

// Integrate each half-column analytically with a source evaluated at its
// representative height. A sky ray crosses two halves, a ground ray one.
// mu is the solar zenith cosine at the surface or tangent, phase_cos is
// dot(camera ray, sunlight direction). Inputs and compositing are linear.
vec3 earth_air(vec3 color, float view_cos, float mu, float phase_cos,
               float altitude, bool ground) {
    if (altitude >= AIR_TOP) return color;
    float density = exp(-altitude/AIR_H);
    float mass = air_mass(view_cos);
    vec3 transmission = exp(-AIR_TAU*(density*mass));
    // Do not evaluate phase or higher orders on the unlit hemisphere.
    if (ground && mu < -0.16) return color * transmission;
    // Give the thin blue limb a higher exposure than the bright foreground.
    float grazing = 1.0-smoothstep(0.0,0.39,view_cos);
    vec3 exposure = mix(vec3(0.155,0.142,0.176), vec3(0.068,0.295,0.65), grazing);
    // Project the solar zenith onto the front/back of the curved column.
    float rise = AIR_H * mix(0.50, 0.85, smoothstep(0.0,0.18,view_cos));
    float distance = 2.0*rise/(view_cos+sqrt(view_cos*view_cos+2.0*rise));
    float height = altitude+rise;
    float local = density*exp(-rise/AIR_H);
    if (!ground) {
        vec3 back = air_source((mu + phase_cos*distance)/(1.0+rise),height,local,phase_cos);
        color = mix(back*exposure,color,transmission);
    }
    vec3 front = air_source((mu - phase_cos*distance)/(1.0+rise),height,local,phase_cos);
    return mix(front*exposure,color,transmission);
}
