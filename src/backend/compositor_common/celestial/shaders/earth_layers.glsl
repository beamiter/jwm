// Both projections use the same body-fixed observations. The R/A channels
// store cloud density and inverted VIIRS night intensity. The maps are historical
// composites, so neither the spectral colours nor the weather are live.
// The NASA image constrains horizontal coverage. The 2–14 km vertical
// extent and conversion to optical depth are display approximations.
// Heights are in Earth radii. Each projection supplies body-fixed samples.
const float CLOUD_BASE = 0.00032;
const float CLOUD_TOP = 0.00220;
// Angular pitch of the 2048 x 1024 density and slope map at the equator.
const float CLOUD_TEXEL = 2.0*PI/2048.0;
// The other channels carry signed east/south differences. Filtering
// density and slope in the same lookup also keeps their mip levels aligned.
vec3 earth_clouds(vec3 n, vec3 dx, vec3 dy);
vec3 cloud_material(vec3 layers) {
    return vec3(smoothstep(0.025,0.955,layers.r), layers.gb - 128.0/255.0);
}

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
vec3 cloud_sample(vec3 p, vec3 direction, vec3 dx, vec3 dy) {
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
    float c = cloud_sample(n + sun*t,sun,dx,dy).x;
    return 1.0 - exp(-cloud_depth(c)/max(0.24,mu+t));
}

// Estimate cloud-top gradients from the observed coverage, not from screen
// derivatives. The spin axis points north in both projections.
float cloud_incidence(vec3 n, vec3 sun, float light, vec2 slope, vec3 axis) {
    vec3 east = cross(axis,n);
    float lat_cos = length(east);
    vec3 south = cross(east,n);
    // The central difference spans two samples, each about 19.5 km
    // north-south. Meridians converge, so limit amplification near a pole
    // and fade the entire estimate where longitude is poorly defined.
    float spacing = max(lat_cos,0.35);
    float scale = (CLOUD_TOP-CLOUD_BASE)/CLOUD_TEXEL;
    vec3 tilt = (east*(slope.x/spacing) + south*slope.y)
              * (scale/spacing);
    float incidence = (light-dot(tilt,sun))*inversesqrt(1.0+dot(tilt,tilt));
    // Raised sunward faces still catch direct light as the Sun sets.
    // The spherical shadow in cloud_lighting limits the exposed fraction.
    return mix(light,max(incidence,0.0),smoothstep(-0.05,0.03,light));
}

// Two-stream diffuse transport through three equal optical intervals.
// Direct illumination falls by "beam" per interval. Split each midpoint's
// outgoing diffuse light equally between the two directions, and sum all
// subsequent exchanges by solving S = (1,beam,beam^2) + K S.
// The half-cell path uses cos(theta)=1/sqrt(3) and a reduced optical
// depth for forward-scattering droplets. Both coefficients are estimates.
vec3 cloud_sources(float column, float beam) {
    const float albedo = 0.96;
    const float transport = 0.33;
    float t = exp((-0.5*1.7320508*transport/3.0)*column);
    float a = 1.0-albedo*(1.0-t);
    float b = 0.5*albedo*t*(1.0-t*t);
    float c = b*t*t;
    // I-K has diagonal a, neighbours -b and opposite corners -c.
    // Solve the symmetric pair and centre separately from the odd mode.
    float even = 0.5*(1.0+beam*beam);
    float odd = (1.0-even)/(a+c);
    float inv = 1.0/(a*(a-c)-2.0*b*b);
    float mean = (a*even+b*beam)*inv;
    float middle = ((a-c)*beam+2.0*b*even)*inv;
    return vec3(mean+odd,middle,mean-odd);
}

// Display exposure for the unlit deck. Keep the same source radiance
// across the limb, with optical depth still supplied by the cloud map.
const vec3 CLOUD_NIGHT = vec3(0.00145,0.00265,0.0051);
void cloud_lighting(vec3 normal, vec3 view, vec3 sun, float light, vec2 slope,
                    vec3 axis, out vec3 fill, out vec3 sunlight) {
    // At sunset the top of the deck still sees the Sun. Integrate the
    // fraction above the spherical shadow and give the long, reddened
    // beam a separate colour from the diffuse skylight.
    float below = min(light,0.0);
    float lit = 1.0-smoothstep(CLOUD_BASE,CLOUD_TOP,0.5*below*below);
    float twilight = smoothstep(-0.066,0.10,light);
    vec3 tint = mix(vec3(1.0,0.29,0.09),vec3(0.92,0.96,1.0),
                    smoothstep(-0.02,0.21,light));
    // Henyey–Greenstein forward lobe at a backlit edge.
    const float g = 0.76;
    float q = 1.0+g*g+2.0*g*clamp(dot(view,sun),-1.0,1.0);
    float forward = (1.0-g*g)/(q*sqrt(q));
    float face = cloud_incidence(normal,sun,light,slope,axis);
    fill = CLOUD_NIGHT + vec3(0.090,0.100,0.115)*twilight;
    float horizon = 0.076*lit*(1.0-smoothstep(0.0,0.13,light));
    sunlight = tint*(0.94*lit*max(face,0.0) + horizon + 0.009*forward*twilight);
}

// Taking each cell's incident beam at its front face clips dense clouds.
// Interpolate its endpoint values with a front-weighted visibility kernel
// (1-z)*exp(-tau*z), 0 <= z <= 1. Its mean depth starts at 1/3 with
// slope -1/18. A rational fit avoids cancellation in optically thin cells.
float cloud_cell_light(float beam, float tau) {
    return 1.0-(1.0-beam)/(3.0+0.5*tau);
}

// A ray that misses the ground can still graze the upper deck. Intersect
// the near side of its spherical shell and sample the same front stratum
// as the surface path. Only this thin annulus needs an extra sky lookup.
vec4 cloud_limb(vec3 tangent, vec3 view, vec3 sun, vec3 axis,
                float altitude, float pitch) {
    if (altitude >= CLOUD_TOP) return vec4(0.0);
    float outer = sqrt((CLOUD_TOP-altitude)*(2.0+CLOUD_TOP+altitude));
    // At the inner tangent the near chord ends with an infinite slope.
    // Bridge one pixel with a cubic matching both value and slope, so the
    // sample and its texture footprint cross the tangent together. Never
    // widen it past the ground, even on a thumbnail.
    float chord2 = (CLOUD_BASE-altitude)*(2.0+CLOUD_BASE+altitude);
    float band = clamp(pitch,1e-8,2.0*CLOUD_BASE);
    float inner, slope;
    if (chord2 < band) {
        float t = max(0.0,0.5+0.5*chord2/band);
        inner = t*t*(2.0-t)*sqrt(band);
        slope = t*(4.0-3.0*t)*inversesqrt(band);
    } else {
        inner = sqrt(chord2);
        slope = 1.0/inner;
    }
    float cell = (outer-inner)/3.0;
    vec3 closest = (1.0+altitude)*tangent;
    vec3 p = closest + (outer-0.5*cell)*view;
    // The sample moves with both shell intersections. Differentiate their
    // weighted distances, bounding the tangent singularity by a pixel.
    float limit = sqrt(max(pitch,1e-8));
    float dz = 5.0/max(outer,limit)+slope;
    vec3 radial = tangent - ((1.0+altitude)*dz/6.0)*view;
    float inv_radius = inversesqrt(dot(p,p));
    vec3 q = p*inv_radius;
    vec3 dx = radial - q*dot(q,radial);
    float step_size = pitch*inv_radius;
    vec3 deck = earth_clouds(q,step_size*dx,step_size*cross(tangent,view));
    if (deck.x <= 0.0) return vec4(0.0);
    float column = cloud_depth(deck.x);
    float tau = column*cell/(CLOUD_TOP-CLOUD_BASE);
    float alpha = (1.0-exp(-tau))*smoothstep(0.0,max(0.0003,pitch),CLOUD_TOP-altitude);
    // Match the surface integrator's midpoint for lighting. The Sun
    // controls the source term, never the extinction of background stars.
    vec3 normal = normalize(closest + (0.5*(outer+inner))*view);
    float light = dot(normal,sun);
    if (light <= -0.066) return vec4(CLOUD_NIGHT*alpha,alpha);
    vec3 fill, sunlight;
    cloud_lighting(normal,view,sun,light,deck.yz,axis,fill,sunlight);
    float beam = exp(-column/(3.0*max(light,0.12)));
    float gain = cloud_cell_light(beam,tau);
    return vec4((fill+sunlight*cloud_sources(column,beam).x*gain)*alpha,alpha);
}

// Integrate extinction front to back through the spherical layer.
// The three strata share a sample when their parallax is below both
// the screen and source resolution. No noise, wind or temporal jitter.
vec3 earth_cloud_volume(vec3 ground, vec3 n, vec3 view, vec3 sun,
                        vec3 dx, vec3 dy, vec3 dvx, vec3 dvy, vec3 axis,
                        out vec4 upper_cloud) {
    upper_cloud = vec4(0.0);
    float mu = clamp(dot(n,view),0.0,1.0);
    float t0 = cloud_exit(mu,CLOUD_BASE);
    float t1 = cloud_exit(mu,CLOUD_TOP);
    float span = t1 - t0;
    float mid = (t1 + t0) * 0.5;
    vec3 p = n + mid*view;
    vec3 center = cloud_sample(p,view,dx+mid*dvx,dy+mid*dvy);
    float pixel = sqrt(max(dot(dx,dx),dot(dy,dy)));
    float footprint = max(CLOUD_TEXEL,pixel);
    float parallax = span * sqrt(max(0.0,1.0-mu*mu));
    // Each outer tap is only one third of the span from the centre.
    // Share the centre below ~0.18 of a footprint at desktop scale.
    // Restore the finer ~0.12 threshold as a source texel grows to five
    // pixels. Fully resolved layers keep all three taps at either scale.
    float start = 0.35 + 0.20*smoothstep(0.20,0.45,pixel/CLOUD_TEXEL);
    float resolved = smoothstep(start,0.95,parallax/footprint);
    vec3 depth = vec3(cloud_depth(center.x));
    if (resolved > 0.0) {
        float a = mid + span/3.0, b = mid - span/3.0;
        vec3 upper = cloud_sample(n+a*view,view,dx+a*dvx,dy+a*dvy);
        float lower = cloud_sample(n+b*view,view,dx+b*dvx,dy+b*dvy).x;
        depth.xz = mix(depth.xz,vec2(cloud_depth(upper.x),cloud_depth(lower)),resolved);
        center.yz = mix(center.yz,upper.yz,resolved);
    }
    float column = dot(depth,vec3(1.0/3.0));
    if (column <= 0.0) return ground;

    // Beer-Lambert transmittance at the back of each stratum. Differences
    // give the contribution of each cell, including occultation by cells
    // closer to the camera. A slant view sees a longer column.
    vec3 tau = depth * (span/(3.0*(CLOUD_TOP-CLOUD_BASE)));
    vec3 normal = normalize(p);
    float light = dot(normal,sun);
    float total = exp(-(tau.x+tau.y+tau.z));
    // With no incident sunlight every cell has the same source.
    // Preserve the entire optical depth, including the two side taps.
    if (light <= -0.066) {
        float alpha = 1.0-exp(-tau.x);
        upper_cloud = vec4(CLOUD_NIGHT*alpha,alpha);
        return ground*total + CLOUD_NIGHT*(1.0-total);
    }
    vec3 through = vec3(exp(-vec2(tau.x,tau.x+tau.y)),total);
    vec3 weight = vec3(1.0,through.xy) - through;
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
            float cover = cloud_sample(p+sun*path,sun,px,py).x;
            float visible = smoothstep(0.02,0.12,light) * smoothstep(0.02,0.15,opacity);
            float resolve = smoothstep(0.20,0.85,lateral/footprint);
            overhead = mix(column,cloud_depth(cover),visible*resolve);
            // Excess density on the solar path also screens the first
            // visible half-cell, even when looking down on the deck.
            top = exp(-0.5*max(overhead-column,0.0)*slant);
        }
    }
    float beam = exp(-overhead*slant);
    // An adjacent bank attenuates the incident beam. The diffuse sky
    // illumination remains even in a deep cast shadow.
    // The transport solve assumes three equal cells. Use their mean
    // optical depth here too, retaining the individual extinction weights.
    float gain = cloud_cell_light(beam,(tau.x+tau.y+tau.z)/3.0);
    vec3 sources = cloud_sources(column,beam)*(top*gain);
    vec3 fill, sunlight;
    cloud_lighting(normal,view,sun,light,center.yz,axis,fill,sunlight);
    float scatter = dot(weight,sources);
    // The ~12 km stratum sits at the split of the two air columns.
    // Retain its premultiplied contribution so haze below it cannot veil
    // its sunlit face.
    upper_cloud = vec4((fill+sunlight*sources.x)*weight.x,weight.x);
    return ground*through.z + fill*opacity + sunlight*scatter;
}

// A magnified Black Marble texel previously turned into a square of
// orange light. Reconstruct the diffuse envelope and the compact peaks
// from the same historical observations. No additional light locations.
vec3 night_row(ivec3 x, int y) {
    return 1.0 - vec3(texelFetch(cloud_map,ivec2(x.x,y),0).a,
                      texelFetch(cloud_map,ivec2(x.y,y),0).a,
                      texelFetch(cloud_map,ivec2(x.z,y),0).a);
}

// Positive radial kernel. Its value and slope vanish at 1.5 texels,
// where the 3x3 neighbourhood changes. Mix a broad quadratic skirt
// with a narrower centre and normalize the nine samples together.
vec3 night_kernel(vec3 x, float y) {
    vec3 w = max(1.0-(4.0/9.0)*(x*x+y*y),0.0);
    vec3 w2 = w*w;
    return w2*(0.6+w2*(0.4+0.46*w));
}

vec2 night_signal(vec2 uv, vec2 size) {
    // Match the sampler's longitude wrap and latitude clamp explicitly,
    // including the single-texel fallback when a map is absent.
    vec2 grid = vec2(fract(uv.x),clamp(uv.y,0.0,1.0))*size;
    ivec2 last = ivec2(size)-1;
    ivec2 i = min(ivec2(grid),last);
    vec2 f = grid-vec2(i)-0.5;
    ivec3 columns = ivec3(i.x>0 ? i.x-1 : last.x, i.x, i.x<last.x ? i.x+1 : 0);
    vec3 top = night_row(columns,max(i.y-1,0));
    vec3 row = night_row(columns,i.y);
    vec3 bottom = night_row(columns,min(i.y+1,last.y));
    if (all(lessThan(max(max(top,row),bottom),vec3(0.015)))) return vec2(0.0);
    vec3 x = f.x+vec3(1.0,0.0,-1.0);
    vec3 a = night_kernel(x,f.y+1.0);
    vec3 b = night_kernel(x,f.y);
    vec3 c = night_kernel(x,f.y-1.0);
    float envelope = (dot(top,a)+dot(row,b)+dot(bottom,c))/dot(a+b+c,vec3(1.0));

    // Only the excess over adjacent samples gets a compact core. This
    // leaves a uniform city free of grid dots. Pull the core slightly
    // toward brighter neighbours, tapering to zero at the cell boundary.
    float high = max(max(top.y,bottom.y),max(row.x,row.z));
    float mean = (top.y+bottom.y+row.x+row.z)*0.25;
    float peak = max(0.0,row.y-mix(high,mean,0.19)-0.019);
    float gate = max(0.0,1.0-4.0*dot(f,f));
    vec2 offset = f + gate*0.17*vec2(row.x-row.z,top.y-bottom.y)/max(row.y,0.001);
    float shape = max(0.0,1.0-4.0*dot(offset,offset));
    return vec2(envelope,peak*shape*shape*smoothstep(0.0,0.055,peak));
}

// Use the existing filtered observations at globe scale and when the
// view foreshortens the map near the limb. A wider mip supplies the spill.
vec3 earth_mapped_lights(vec2 uv, vec2 dx, vec2 dy, float mu, float view_cos) {
    float inverse_lights = textureGrad(cloud_map, uv, dx, dy).a;
    vec2 size = vec2(textureSize(cloud_map, 0));
    vec2 x = dx*size, y = dy*size;
    float footprint2 = max(dot(x,x),dot(y,y));
    float lod = max(2.4, 1.35 + 0.5*log2(max(footprint2,1.0)));
    float spill = max(0.0, 1.0 - textureLod(cloud_map, uv, lod).a - 0.009);
    float fade = (1.0 - smoothstep(-0.208, -0.018, mu)) * smoothstep(0.0, 0.32, view_cos);
    vec3 core = earth_night_emission(inverse_lights, mu, view_cos);
    float detail = 1.0-smoothstep(0.033,0.37,footprint2);
    if (detail > 0.0) {
        vec2 signal = night_signal(uv,size);
        float level = max(0.0,signal.x-0.015);
        // Attenuate unresolved peaks during zoom and roll highlights
        // off smoothly before compositing through the clouds and air.
        float profile = 1.0/(1.0+5.0*footprint2);
        float light = level*(0.44+1.35*level)+2.05*signal.y*profile;
        light *= inversesqrt(1.0+light*light);
        vec3 tint = mix(vec3(1.0,0.42,0.115),vec3(1.0,0.89,0.62),smoothstep(0.05,0.94,light));
        core = mix(core,tint*light*fade,detail);
        spill *= mix(1.0,0.81*smoothstep(0.0,0.08,spill),detail);
    }
    return core + vec3(0.52,0.195,0.05)*spill*fade*(1.0-core.r);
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

// Vertical-column units for an exponential spherical atmosphere. A
// rational fit to the integral of exp((1-sqrt(1+2*mu*t+t*t))/AIR_H)
// over t >= 0, normalized by AIR_H. Constrained at tangent and zenith,
// max relative error < 0.1% for 8 km / 6371 km. Evaluate in Horner form.
float air_mass(float mu) {
    return (mu*(mu+0.097530913)+0.002959443)
         / (mu*(mu*(mu+0.095732043)+0.004674678)+0.00008363477);
}

// Split the exponential column at ~11 km. The upper quarter of its mass
// can still illuminate the lower layer when the latter is in shadow.
const float AIR_UPPER = 0.25;
const float AIR_SPLIT = -log(AIR_UPPER)*AIR_H;

// Couple two isotropic sources with a two-stream quadrature (+/-1/sqrt(3)).
// Each row of K integrates from a layer midpoint to both boundaries. A ray
// entering the other layer traverses half of its own layer first. Solve
// D = K (beam + D) once for all orders >= 2. Fold the scattering albedo
// into this constant matrix and add the first-order phase on its diagonal.
// This yields both sources with one matrix product per colour channel.
void air_multiple(vec3 phase, vec3 low, vec3 high, out vec3 sum_low, out vec3 sum_high) {
    const vec3 albedo = AIR_SCATTER/AIR_TAU;
    const vec3 path = -0.5*1.7320508*AIR_TAU;
    const vec3 tl = exp(path*(1.0-AIR_UPPER));
    const vec3 th = exp(path*AIR_UPPER);
    const vec3 a = 1.0-albedo*(1.0-tl);
    const vec3 d = 1.0-albedo*(1.0-th);
    const vec3 b = 0.5*albedo*tl*(1.0-th*th);
    const vec3 c = 0.5*albedo*th*(1.0-tl*tl);
    const vec3 det = a*d-b*c;
    sum_low = (phase+albedo*(d/det-1.0))*low + (albedo*b/det)*high;
    sum_high = (albedo*c/det)*low + (phase+albedo*(a/det-1.0))*high;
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
                 float density, vec3 phase, float low_sun, out vec3 low, out vec3 high) {
    vec2 mid = 0.5*vec2(max(density,AIR_UPPER)+AIR_UPPER, min(density,AIR_UPPER));
    // Above the split the low layer contributes only through exchange.
    // Its emitter spans the full lower column, not just the top edge.
    // Blend to that midpoint over the first quarter of the upper mass.
    float indirect = 1.0-smoothstep(0.75*AIR_UPPER,AIR_UPPER,density);
    mid.x = mix(mid.x,0.5*(1.0+AIR_UPPER),indirect);
    vec2 height = -log(mid)*AIR_H;
    vec2 rise = max(height-altitude,vec2(0.0));
    vec2 distance_to_layer = sqrt(view_cos*view_cos+2.0*rise)-view_cos;
    vec2 zenith = (mu+along*distance_to_layer)/(1.0+rise);
    // Project this emitter below the upper half-ray's mass centroid.
    // A tangent column has Gaussian density. Its half-mean distance
    // divided by the distance to half-density is 1/sqrt(pi*ln(2)).
    zenith.x += (0.67766*indirect)*(zenith.y-mu);
    vec3 l = low_sun*air_beam(zenith.x,height.x,mid.x);
    vec3 h = air_beam(zenith.y,height.y,mid.y);
    air_multiple(phase,l,h,low,high);
}

// A faint, optically thin nightglow layer above the scattering column.
// Approximate the slant factor with the cosine at ~90 km, softened over
// the layer thickness to keep the tangent finite. The tint and exposure
// are illustrative. No geographically varying emission is invented.
vec3 earth_nightglow(float view_cos, float mu, float along, float altitude) {
    const float height = 90.0/6371.0;
    // At the limb the emitting point can lie almost ten degrees from
    // the tangent. The far side can still be sunlit when the near side
    // enters darkness, so project the Sun onto each half-ray in turn.
    float rise = max(height-altitude,0.0);
    float z2 = view_cos*view_cos+2.0*rise;
    float zenith = (mu+along*(sqrt(z2)-view_cos))/(1.0+rise);
    float dark = 1.0-smoothstep(-0.21,-0.05,zenith);
    float extent = 1.0-smoothstep(height,AIR_TOP,altitude);
    float slant = inversesqrt(z2+0.003);
    return vec3(0.000060,0.000175,0.000138)*(dark*extent*slant);
}

// Static, body-fixed approximation of the two night-side auroral ovals.
vec3 earth_aurora(vec3 normal, vec3 sun, float view_cos, bool scientific,
                  float footprint) {
    // Approximate dipole north at 80.7 N, 72.7 W in map coordinates.
    const vec3 pole = vec3(-0.1544, 0.9868, 0.0480);
    float sin_latitude = abs(dot(normal,pole));
    float mu = dot(normal,sun);
    if (mu >= -0.07 || sin_latitude < 0.85 || sin_latitude > 0.984) return vec3(0.0);

    // Project into the magnetic equatorial plane. The axis falls inside
    // the dark cap. Integer harmonics agree on both sides of the seam.
    vec3 east = normalize(cross(pole,vec3(0.0,0.0,1.0)));
    vec2 p = vec2(dot(normal,east),dot(normal,cross(east,pole)));
    float r = length(p);
    float a = p.x == 0.0 ? sign(p.y)*0.5*PI : atan(p.y,p.x);
    float night = 1.0-smoothstep(-0.32,-0.07,mu);
    float oval = smoothstep(0.19,0.25,r)*(1.0-smoothstep(0.45,0.51,r));

    // Bound the azimuth change over a pixel without taking derivatives
    // inside the hit branch. Filter fine structure before it aliases.
    float pitch = footprint/r;
    float folds = 1.0-smoothstep(0.018,0.055,pitch);
    float fine = 1.0-smoothstep(0.004,0.014,pitch);

    // Two meandering sheets with narrow lower edges and diffuse poleward
    // tails. Shear the folds across the oval so the sheets part and rejoin.
    float fold = a+0.086*sin(4.0*a+0.9)+0.029*sin(11.0*a-1.6);
    float base = r-0.347+0.028*sin(3.0*a)+0.015*sin(7.0*fold+0.5);
    float ripple = folds*sin(17.0*fold+16.0*base+1.6*sin(8.0*a));
    float d = base+0.009*ripple+0.003*folds*sin(43.0*fold+18.0*base);
    float e = base+0.047+0.027*sin(6.0*a+1.3)-0.011*ripple;
    float spread = 1.0-smoothstep(0.14,0.92,view_cos);
    float width = 0.0065+0.004*spread;
    float inv_width = inversesqrt(width*width+0.65*footprint*footprint);
    vec2 edge = vec2(d,e)*inv_width;
    vec2 core = exp(-edge*edge);
    vec2 curtain = exp(-0.052*edge*edge)*(1.0-smoothstep(vec2(-0.4),vec2(1.0),edge));

    // Filaments run across the curtains and stay attached as the globe turns.
    float phase = a+0.017*ripple+0.75*base;
    float rays = 0.64+0.19*folds*sin(61.0*phase)+fine*
                 (0.13*sin(147.0*phase+0.6)+0.11*sin(211.0*phase+0.3));
    float activity = 0.55+0.30*sin(4.0*fold+1.1)+0.15*sin(13.0*fold);
    vec2 weight = vec2(activity,0.66*(1.0-activity));
    vec2 emission = (core+0.55*curtain)*weight*rays;
    vec3 tint = vec3(0.055,1.0,0.31)*emission.x+vec3(0.032,0.85,0.63)*emission.y;
    // Violet-red fringes and faint diffuse emission around bright sheets.
    vec2 red = (edge+4.9)*0.33;
    tint += vec3(0.16,0.012,0.14)*(rays*dot(weight,exp(-red*red)));
    tint += vec3(0.003,0.033,0.019)*dot(weight,exp(-0.016*edge*edge));
    // A grazing ray sees a longer, brighter column of the curtain. Keep
    // the straight-down view dim enough to preserve polar night.
    float column = 0.075+1.375*(1.0-smoothstep(0.50,1.0,view_cos));
    // Preserve the integrated emission as an unresolved sheet widens.
    float gain = (scientific ? 0.041 : 0.68)*width*inv_width;
    return tint*(gain*night*oval*column);
}

// Older SOLAR_SHADER comparison fixtures do not supply a ray footprint.
vec3 earth_aurora(vec3 normal, vec3 sun, float view_cos, bool scientific) {
    return earth_aurora(normal,sun,view_cos,scientific,0.0);
}

// Integrate the two constant sources in ray order. The upper mass starts
// at the shell intersection, where the ray is steeper than at the tangent.
// mu is the solar zenith cosine at the surface or tangent, phase_cos is
// dot(camera ray, sunlight direction). Inputs and compositing are linear.
vec3 earth_air(vec3 color, float view_cos, float mu, float phase_cos,
               float altitude, bool ground, vec4 upper_cloud, float ground_shadow) {
    if (altitude >= AIR_TOP) return color;
    float density = exp(-altitude/AIR_H);
    float mass = density*air_mass(view_cos);
    vec3 glow = earth_nightglow(view_cos,mu,-phase_cos,altitude);
    if (ground && mu < -0.16 && upper_cloud.a == 0.0) return glow + color*exp(-AIR_TAU*mass);
    float split_cos = sqrt(view_cos*view_cos+2.0*max(AIR_SPLIT-altitude,0.0));
    float upper = min(density,AIR_UPPER)*air_mass(split_cos);
    vec3 tl = exp(-AIR_TAU*(mass-upper));
    vec3 th = exp(-AIR_TAU*upper);
    if (ground && mu < -0.16) return glow + mix(upper_cloud.rgb,color,tl)*th;
    float grazing = 1.0-smoothstep(0.0,0.39,view_cos);
    vec3 exposure = mix(vec3(0.155,0.142,0.176), vec3(0.068,0.295,0.65), grazing);
    vec3 phase = air_phase(phase_cos);
    vec3 low, high;
    if (!ground) {
        // Only a ray that misses the globe crosses the far side of the
        // emitting shell. Both halves of the lower air screen that side.
        color += earth_nightglow(view_cos,mu,phase_cos,altitude);
        air_sources(mu,view_cos,phase_cos,altitude,density,phase,1.0,low,high);
        color = mix(high*exposure,color,th);
        color = mix(low*exposure,color,tl);
        color = upper_cloud.rgb + color*(1.0-upper_cloud.a);
    }
    // The lower air and ground share an approximate solar column.
    // At grazing angles their intercepts separate by more than a cloud
    // texel (~19 km for a ~4 km rise), so fade out that approximation.
    // Shadow only the incident beam. Diffuse exchange from above survives.
    float low_sun = 1.0-ground_shadow*smoothstep(0.0,0.20,min(mu,view_cos));
    air_sources(mu,view_cos,-phase_cos,altitude,density,phase,low_sun,low,high);
    // color already contains the entire cloud volume. Restore only the
    // part of the upper deck lost to lower-air extinction and occlude
    // that same fraction of lower-air inscattering. Apply high air last.
    vec3 below = low*exposure*(1.0-upper_cloud.a) + upper_cloud.rgb;
    color = mix(below,color,tl);
    return glow + mix(high*exposure,color,th);
}
