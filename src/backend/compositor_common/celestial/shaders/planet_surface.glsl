// Bounded surface/lighting approximations shared by celestial scene shaders.
// IDs: Sun=0, Mercury=1, Venus=2, Earth=3, Mars=4, Jupiter=5,
// Saturn=6, Uranus=7, Neptune=8, Moon=9. Lengths in equatorial radii.
// No generated geographic relief is used in scientific presentation. The
// neutral colors and analytic ring opacity are labelled display models.
// JWM_SOLAR_OPTICS_INCLUDE

// NASA GSFC 1-bar polar/equatorial radii, shared with CPU picking. Display
// distances/radii remain compressed; flattening itself is not exaggerated.
const float polar_ratio[9]=float[9](1.,1.,1.,1.,1.,.9351256,.90203756,.97707266,.98291874);

// Both cameras use the same north-up map frame. The central meridian is
// +Z and east is north crossed with +Z, hence +X. Keep longitude arbitrary
// but finite at an exact pole. Surface, clouds and lights share this lookup.
vec2 planet_uv(vec3 direction) {
    float longitude = dot(direction.xz,direction.xz) > 1e-12
        ? atan(direction.x, direction.z) : 0.0;
    return vec2(0.5 + longitude/(2.0*PI),0.5 - asin(clamp(direction.y,-1.0,1.0))/PI);
}

// Analytic gradients avoid a full-texture jump at the longitude wrap and
// remain defined inside ray-hit branches and adaptive antialiasing samples.
vec2 equirect_gradient(vec3 n, vec3 dn) {
    float longitude_scale = max(dot(n.xz,n.xz), 0.00000001);
    float latitude_scale = max(length(n.xz), 0.0001);
    return vec2((n.z*dn.x-n.x*dn.z)/(2.0*PI*longitude_scale),
                -dn.y/(PI*latitude_scale));
}

// Approximate the local horizon only at low solar elevations. Sample along
// the great circle to the Sun, including the drop below the tangent plane.
// The finite taps soften at distance to avoid flickering between ridges.
float terrain_visibility(sampler2D surface, float height_scale, float solar_radius,
                         vec3 n, vec3 sun, float mu, float height, float step_angle,
                         float lod, float pixel_spread) {
    vec3 tangent = normalize(sun - n * mu);
    float solar_slope = mu * inversesqrt(1.0 - mu * mu);
    float distance = step_angle * 1.5;
    float shadow = 0.0;
    float max_rise = (254.25 / 255.0 - height) * height_scale + pixel_spread;
    for (int i = 0; i < 7; ++i) {
        // A nearby ridge has a larger angular uncertainty from the measured
        // height quantisation. Keep the finite solar disc for distant
        // peaks. Flat terrain must never shadow itself at grazing light.
        float width = solar_radius + (0.5*height_scale/255.0)/distance;
        if (max_rise <= distance * (solar_slope + 0.5 * distance) || shadow >= 1.0) break;
        vec3 q = normalize(n + tangent * distance);
        float h = textureLod(surface, planet_uv(q), lod + 0.42 * float(i)).a;
        float slope = (h - height) * height_scale / distance - 0.5 * distance;
        float spread = pixel_spread / distance;
        shadow = max(shadow,smoothstep(-spread,2.0*width+spread,slope-solar_slope));
        distance *= 1.60;
    }
    return 1.0 - 0.93 * shadow * (1.0 - smoothstep(0.24, 0.38, mu));
}

vec2 terrain_slopes(sampler2D surface, vec2 uv, vec2 u, vec2 v, float lod) {
    float east = textureLod(surface, uv+u, lod).a - textureLod(surface, uv-u, lod).a;
    float south = textureLod(surface, uv+v, lod).a - textureLod(surface, uv-v, lod).a;
    return vec2(east,south);
}

// Lambert and Lommel-Seeliger terms for a rough regolith. The two
// cameras keep their existing blends and grazing-angle clamps.
float rocky_light(float mu, float emission, vec2 profile) {
    return mix(mu/max(mu+emission,profile.y),mu,profile.x);
}

// A separate R8 MOLA map swizzles red to alpha for the terrain taps. Keep
// the geometric hit (and therefore the atmosphere, limb and picking) fixed.
// A full alpha unit spans 255 codes of 120 metres on a 3389.5 km sphere.
float mars_light(sampler2D surface, vec3 n, vec3 sun, vec3 view,
                 vec2 uv, vec2 dx, vec2 dy, vec2 profile) {
    const float height_scale = 255.0 * 120.0 / 3389500.0;
    float mu = dot(n,sun);
    if (mu <= 0.0) return 0.0;
    float emission = max(0.0,dot(n,view));
    float smooth_light = rocky_light(mu,emission,profile);
    float latitude_cos = length(n.xz);
    if (emission <= 0.0 || latitude_cos <= 0.01) return smooth_light;

    // Widen the longitudinal baseline towards the poles. Use that same
    // metric for the pixel footprint so the east-west slope stays bounded.
    vec2 size = vec2(textureSize(surface,0));
    float polar = mix(latitude_cos,1.0,smoothstep(0.15,0.40,latitude_cos));
    vec2 metric = size * vec2(polar,1.0);
    float footprint = max(length(dx*metric),length(dy*metric));
    float texels = max(1.0,footprint);
    float angle = 2.0 * PI * texels / size.x;
    float resolved = smoothstep(0.01,0.10,latitude_cos) * smoothstep(0.0,0.12,emission)
                   * (1.0-smoothstep(0.04,0.16,angle));
    if (resolved <= 0.0) return smooth_light;
    float lod = log2(texels);

    vec2 u = vec2(texels/metric.x,0.0), v = vec2(0.0,texels/metric.y);
    vec2 slope = terrain_slopes(surface,uv,u,v,lod);
    // Suppress one-code stair steps on smooth plains under grazing light.
    float rise = 2.0 * angle * mu / height_scale;
    slope *= smoothstep(1.0,16.0,(dot(slope,slope)+rise*rise)*(255.0*255.0));
    vec3 east = vec3(n.z,0.0,-n.x) / latitude_cos;
    vec3 tilt = (slope.y*cross(n,east) - slope.x*(polar/latitude_cos)*east)
              * (0.5 * height_scale / angle) * resolved * smoothstep(0.0,0.018,mu);
    vec3 local = normalize(n+tilt);
    float incidence = max(0.0,dot(local,sun));
    float direct = rocky_light(incidence,max(0.0,dot(local,view)),profile);
    if (mu < 0.38 && incidence > 0.0) {
        float height = textureLod(surface,uv,lod).a;
        float spread = 0.65 * (2.0 * PI * footprint / size.x) * (mu + length(tilt));
        float transmission = terrain_visibility(surface,height_scale,0.00465/1.524,
                                                 n,sun,mu,height,angle,lod,spread);
        direct *= mix(1.0,transmission,resolved);
    }
    // A small diffuse sky component opens shadows in sunlit valleys.
    // Preserve flat-ground exposure and leave the night side untouched.
    return mix(direct,smooth_light,0.12);
}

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
    return weight * solar_filtered_noise(p, cells_per_pixel);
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

// Approximate zonal reflectance of an unmapped cloud deck. These broad
// latitude profiles have no longitude-dependent features or weather history.
// Filter the narrower belts separately as a body recedes or turns edge-on.
vec3 planet_zonal_reflectance(int body, vec3 n, float footprint) {
    if (body != 2 && (body < 6 || body > 8)) return vec3(1.0);
    float lat = asin(clamp(n.y, -1.0, 1.0));
    float latitude = abs(lat);
    float resolved = 1.0 - smoothstep(0.06, 0.22, footprint);
    float pole = smoothstep(0.57, 1.36, latitude);
    float envelope = 1.0 - 0.74*smoothstep(0.88,1.46,latitude);
    float broad = cos(14.0*lat+0.75*sin(5.0*lat)+0.23)
                * (1.0 - smoothstep(0.15, 1.1, 14.0 * footprint))*envelope;
    if (body == 2) {
        vec3 veil = mix(vec3(1.03,1.00,0.93), vec3(0.91,0.92,0.95), pole);
        veil += vec3(0.018,0.023,0.032) * broad;
        return mix(vec3(1.0), veil, resolved);
    }
    // Keep cloud reflectance axisymmetric but break up regularly spaced
    // bands. The envelope softens the innermost circles near each pole.
    float fine = 0.66*cos(43.0*lat+1.2*sin(9.0*lat)+0.36)
               * solar_optics_detail(footprint,56.0);
    float coord = 2.0+lat;
    fine += 0.94*solar_optics_bands(coord,17.0,footprint);
    float strata = solar_optics_bands(coord,43.0,footprint)
                 + 0.86*solar_optics_bands(coord,109.0,footprint)
                 + 0.60*solar_optics_bands(coord,283.0,footprint);
    fine *= envelope;
    strata *= envelope;
    vec3 profile;
    if (body == 6) {
        float equator = 1.0 - smoothstep(0.14, 0.32, latitude);
        profile = mix(vec3(0.96,0.86,0.75), vec3(0.49,0.68,0.96), pole);
        profile += vec3(0.11,0.17,0.24) * equator
                 + vec3(0.084,0.11,0.15) * (broad + 0.65*fine + 0.64*strata);
    } else if (body == 7) {
        profile = mix(vec3(0.88,0.99,1.03), vec3(1.23,1.12,1.07), pole);
        profile += vec3(0.052,0.040,0.035) * (broad + 0.46*fine + 0.34*strata);
    } else {
        profile = mix(vec3(0.84,0.93,1.03), vec3(1.24,1.11,1.0), pole);
        profile += vec3(0.14,0.092,0.062) * (broad + 0.58*fine + 0.39*strata);
    }
    return mix(vec3(1.0), profile, resolved);
}

vec3 planet_display_albedo(int body, vec3 n, float footprint, bool scientific) {
    vec3 neutral = planet_neutral_albedo(body);
    if (body == 0) return neutral*solar_granulation(n,footprint,scientific);
    if (scientific) return neutral * planet_zonal_reflectance(body, n, footprint);
    if (body == 2 || (body >= 5 && body <= 8))
        return planet_cloud_albedo(body, n, footprint, neutral);
    return neutral;
}

// Reuse the observed mosaic at three mip footprints. Restore contrast in
// the cloud belts without adding synthetic weather to the Cassini image.
vec3 planet_mapped_color(int body, sampler2D surface, vec2 uv, vec2 dx, vec2 dy) {
    vec3 rgb = textureGrad(surface,uv,dx,dy).rgb;
    if (body != 5) return rgb;
    vec2 size = vec2(textureSize(surface,0));
    float width = max(length(dx*size),length(dy*size));
    float resolved = 1.0-smoothstep(2.0,6.0,width);
    if (resolved <= 0.0) return rgb;
    vec2 span = 3.2*max(1.0,width)/size;
    vec3 mean = textureGrad(surface,uv,vec2(span.x,0),vec2(0,span.y)).rgb;
    vec3 wide = textureGrad(surface,uv,vec2(4.0*span.x,0),vec2(0,4.0*span.y)).rgb;
    const vec3 luma = vec3(0.2126,0.7152,0.0722);
    float detail = dot(0.64*(rgb-mean)+0.29*(mean-wide),luma);
    float gain = resolved*clamp(detail,-0.055,0.055)/max(0.30,dot(rgb,luma));
    return clamp(rgb*(1.0+gain),0.0,1.0);
}

// Extra optical depth relative to a face-on sunlit cloud deck. Bound the
// slant paths at the limb and terminator to account for curvature. This
// shapes the diffuse response, separate from the thin outer atmosphere.
vec3 planet_cloud_light(int body, vec3 albedo, float mu, float view_cos) {
    float view_path = 1.0/sqrt(0.04+0.96*view_cos*view_cos)-1.0;
    float sun_path = 1.0/sqrt(0.04+0.96*mu*mu)-1.0;
    float path = 0.18*view_path+0.10*sun_path;
    vec3 depth = body>=7 ? vec3(1.25,1.00,0.77) : vec3(0.84,0.98,1.19);
    vec3 transmission = exp(-path*depth);
    vec3 haze = body>=7 ? vec3(0.076,0.17,0.30) : vec3(0.28,0.27,0.26);
    vec3 deck=mix(haze,albedo,transmission);
    // At near-tangency a longer illuminated column of haze scatters light
    // above the darker cloud deck. Leave the unlit limb dark.
    vec3 scatter=body>=7 ? vec3(0.19,0.51,0.75) : vec3(0.54,0.60,0.66);
    return mu*(deck+scatter*0.15*exp(-26.0*view_cos*view_cos));
}

vec3 planet_expose(vec3 albedo, vec3 direct) {
    return pow(max(albedo*0.004+1.06*direct,vec3(0.0)),vec3(1.0/2.2));
}

vec3 planet_shade(int body, vec3 normal, vec3 light, float view_cos, vec3 albedo,
                  float ring_shadow, bool scientific) {
    if (body == 0) {
        // The albedo caller already filtered the granulation. Preserve the
        // public gamma-output API while sharing the solar scene's HDR emitter.
        vec3 modulation=albedo/max(planet_neutral_albedo(0),vec3(0.01));
        vec3 linear=solar_photosphere(normal,view_cos,1.0,scientific)*modulation*0.52;
        return pow(solar_optics_tone(linear),vec3(1.0/2.2));
    }
    vec3 sun = normalize(light);
    float mu = max(dot(normal,sun),0.0);
    float diffuse = mu;
    if (body == 1 || body == 4 || body == 9) {
        diffuse = rocky_light(mu,view_cos,vec2(0.44,0.08));
    }
    vec3 direct = (body==2 || (body>=5 && body<=8))
        ? planet_cloud_light(body,albedo,mu,view_cos) : albedo*diffuse;
    return planet_expose(albedo,direct*ring_shadow);
}

// Use the Solar System viewer's nominal lens for the display glow.
// The disc geometry and coverage remain orthographic. Lower the sky
// exposure for this bright source before combining it with the glow.
vec3 planet_solar_sky(vec3 sky,vec3 radial,float radius2,float radius_pixels,
                      vec2 size,float pixel_width,bool scientific) {
    float pitch=1.0/(1.5*max(min(size.x,size.y),1.0));
    float angle=atan(radius_pixels*pitch);
    float limb=max(0.0,atan(sqrt(radius2)*radius_pixels*pitch)-angle);
    vec3 glow=solar_lens_glow(limb,angle,pitch,scientific);
    if(radius2>1.0 && radius2<solar_corona_extent*solar_corona_extent) {
        float impact=sqrt(radius2);
        float chord=sqrt(solar_corona_extent*solar_corona_extent-radius2);
        // Orthographic rays traverse both halves of the envelope.
        float column=2.0*solar_corona_column(chord,impact);
        glow+=solar_corona_light(normalize(radial),impact,column,pixel_width,scientific);
    }
    vec3 linear=0.24*pow(max(sky,vec3(0.0)),vec3(2.2))+glow;
    return pow(solar_optics_tone(linear),vec3(1.0/2.2));
}

vec3 planet_halo(int body, vec3 limb, vec3 light, float radius2) {
    if (body==1 || body==9) return vec3(0.0);
    float altitude = max(0.0,sqrt(radius2)-1.0);
    if (body!=2 && body<5) return vec3(0.0);
    float light_cos = dot(limb,normalize(light));
    // Venus's thick upper haze scatters sunlit twilight farther past the terminator.
    float sunlight = body==2
        ? smoothstep(-0.22,0.24,light_cos)
        : smoothstep(-0.04,0.22,light_cos);
    vec3 tint = body==2 ? vec3(0.11,0.095,0.068)
        : (body>=7 ? vec3(0.037,0.10,0.16) : vec3(0.067,0.077,0.091));
    return tint*(0.78*exp(-altitude*244.0)+0.22*exp(-altitude*57.0))*sunlight;
}

// Orthographic ray/plane intersection in units of Saturn's equatorial radius.
// Ring edges use NASA Planetary Rings Fact Sheet main-ring radii / 60,268 km.
// Optical depth/color are analytic display models, not Cassini ring photometry.
// Return straight linear RGB + alpha. Partial limb pixels can still see the
// far side of the rings through the uncovered fraction of the sky.
vec4 planet_saturn_ring(vec2 p, float surface_z, mat3 camera_to_body,
                        vec3 light, float pixel_width, bool scientific,
                        bool opaque, out bool in_front) {
    vec3 origin = camera_to_body*vec3(p,3.0);
    vec3 direction = camera_to_body*vec3(0,0,-1);
    in_front = false;
    if (abs(direction.y)<0.00001) return vec4(0.0);
    float distance = -origin.y/direction.y;
    in_front = 3.0-distance>=surface_z;
    if (distance<0.0 || (opaque && !in_front)) return vec4(0.0);
    vec3 point = origin+distance*direction;
    // Reject empty sky before constructing two projected differentials.
    // Foreshortening can stretch the radial footprint by at most 1/mu.
    float margin=0.65*pixel_width/abs(direction.y);
    if (length(point)>2.269+margin || length(point)<1.24-margin) return vec4(0.0);
    vec3 origin_dx=camera_to_body[0]*pixel_width;
    vec3 origin_dy=camera_to_body[1]*pixel_width;
    vec3 point_dx=origin_dx-direction*(origin_dx.y/direction.y);
    vec3 point_dy=origin_dy-direction*(origin_dy.y/direction.y);
    // Foreshortening along the tangent does not blur radial strata. Only
    // project the pixel footprint onto the density gradient across the rings.
    vec3 radial=point/max(length(point),0.00001);
    float footprint=length(vec2(dot(radial,point_dx),dot(radial,point_dy)));
    return solar_ring_scatter(point,vec3(0,1,0),-direction,light,
                              footprint,0.00465/9.58,scientific,polar_ratio[6]);
}

vec4 planet_uranus_ring(vec2 p, float surface_z, mat3 camera_to_body,
                        vec3 light, float pixel_width, bool scientific,
                        bool opaque, out bool in_front) {
    vec3 origin = camera_to_body*vec3(p,3.0);
    vec3 direction = camera_to_body*vec3(0,0,-1);
    in_front = false;
    if (abs(direction.y)<0.00001) return vec4(0.0);
    float distance = -origin.y/direction.y;
    in_front = 3.0-distance>=surface_z;
    if (distance<0.0 || (opaque && !in_front)) return vec4(0.0);
    vec3 point = origin+distance*direction;
    float margin=0.65*pixel_width/abs(direction.y);
    if (length(point)>2.03+margin || length(point)<1.62-margin) return vec4(0.0);
    vec3 origin_dx=camera_to_body[0]*pixel_width;
    vec3 origin_dy=camera_to_body[1]*pixel_width;
    vec3 point_dx=origin_dx-direction*(origin_dx.y/direction.y);
    vec3 point_dy=origin_dy-direction*(origin_dy.y/direction.y);
    vec3 radial=point/max(length(point),0.00001);
    float footprint=length(vec2(dot(radial,point_dx),dot(radial,point_dy)));
    return uranus_ring_scatter(point,vec3(0,1,0),-direction,light,
                               footprint,0.00465/19.19,scientific,polar_ratio[7]);
}

vec3 planet_ring_over(vec3 background, vec4 ring) {
    if (ring.a <= 0.0) return background;
    vec3 linear = mix(pow(background,vec3(2.2)),solar_optics_tone(ring.rgb),ring.a);
    return pow(linear,vec3(1.0/2.2));
}
