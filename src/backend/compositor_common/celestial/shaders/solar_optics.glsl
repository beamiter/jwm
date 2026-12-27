#ifndef JWM_SOLAR_OPTICS_GLSL
#define JWM_SOLAR_OPTICS_GLSL
// Shared, bounded visible-light display optics. All RGB outputs are LINEAR.
// Generic granulation, coronal exposure and ring substructure are analytic
// display models, not current solar observations or Cassini photometry.
// No sunspots, active regions, named storms or imaginary terrain are generated.
// Every detail uses caller-supplied analytic footprints: no derivatives inside
// divergent ray-hit branches, texture fetches, time-dependent noise or raymarch.

// NASA Black Marble is a historical display composite, not photometry.
// The cloud texture stores inverse night intensity in A (opaque = no data).
// Suppress the JPEG floor and fade in between sunset and nautical twilight.
// The warm colour ramp is illustrative. Clouds and air attenuate it later.
vec3 earth_night_emission(float inverse_lights, float sun_cos, float view_cos) {
    float light = max(0.0, 1.0 - inverse_lights - 0.018);
    float darkness = 1.0 - smoothstep(-0.208, -0.018, sun_cos);
    vec3 tint = mix(vec3(1.0,0.40,0.11),vec3(1.0,0.83,0.52),smoothstep(0.1,0.86,light));
    return tint * min(1.0, light * 1.48) * darkness * smoothstep(0.0,0.32,view_cos);
}

// Evaluate four neighbouring lattice corners in parallel. Integer seeds
// keep high-frequency cells fixed even when a GPU fuses floating-point
// arithmetic differently. Only the high 16 bits become colour values.
vec4 solar_lattice(uvec4 v) {
    v=(v^(v>>16u))*2246822519u;
    v=(v^(v>>13u))*3266489917u;
    return vec4(v>>16u)*(1.0/65535.0);
}

float solar_filtered_noise(vec3 p,float width) {
    const uvec3 scale=uvec3(1597334677u,3812015801u,2798796415u);
    vec3 cell=floor(p);
    uvec3 i=uvec3(ivec3(cell))*scale;
    uvec4 seeds=(i.x+i.y+i.z)+uvec4(0u,scale.x,scale.y,scale.x+scale.y);
    vec3 f=clamp(p-cell,0.0,1.0);
    vec3 s=f*f*f*(f*(f*6.0-15.0)+10.0);
    // As the footprint approaches a cell, blend toward linear rather
    // than sampling the steep centre of a quintic. The quadratic weight
    // approximates the leading correction of a symmetric pixel filter.
    f=mix(s,f,min(1.0,width*width*0.75));
    vec4 z=mix(solar_lattice(seeds),solar_lattice(seeds+scale.z),f.z);
    vec2 y=mix(z.xy,z.zw,f.y);
    return mix(y.x,y.y,f.x)-0.5;
}

float solar_optics_detail(float footprint,float frequency) {
    return 1.0-smoothstep(0.45,2.4,max(footprint,0.0)*frequency);
}

float solar_granulation(vec3 body_normal,float footprint,bool scientific) {
    // Generic, body-fixed convection. Resolve the broad mottling first,
    // then the fine granules and their darker intergranular lanes. Rotate
    // the sampling frame between scales to break up lattice alignment.
    float coarse=solar_optics_detail(footprint,17.0);
    if(coarse<=0.001)return 1.0;
    vec3 n=body_normal;
    vec3 q=n-dot(n,vec3(2.0/3.0));
    float broad=solar_filtered_noise(n*17.0+vec3(8.1,13.2,4.7),footprint*17.0);
    float detail=0.25*broad*coarse;
    float weight=solar_optics_detail(footprint,58.0);
    if(weight>0.001){
        float flow=solar_filtered_noise(q*58.0+vec3(2.7,31.4,7.1),footprint*58.0);
        detail+=0.36*weight*flow;
        weight=solar_optics_detail(footprint,168.0);
        if(weight>0.001){
            // Warp the small-scale pattern along the larger convective field.
            vec3 warp=vec3(flow,-broad,flow+broad);
            float cells=solar_filtered_noise(n*139.0+warp,footprint*168.0);
            float lanes=smoothstep(0.01,0.22,abs(cells))-0.65;
            detail+=weight*(0.49*cells+0.23*lanes*solar_optics_detail(footprint,350.0));
            weight=solar_optics_detail(footprint,490.0);
            if(weight>0.001)
                detail+=0.60*weight*solar_filtered_noise(q*460.0+warp,footprint*490.0);
            weight=solar_optics_detail(footprint,1080.0);
            if(weight>0.001)
                detail+=0.35*weight*solar_filtered_noise(n*1030.0+warp,footprint*1080.0);
        }
    }
    return clamp(1.0+detail*(scientific?1.05:1.32),0.46,1.54);
}

vec3 solar_photosphere(vec3 body_normal,float view_cos,float footprint,bool scientific) {
    float mu=clamp(view_cos,0.0,1.0);
    float edge=1.0-mu;
    // Bounded quadratic limb darkening; the subtly warmer limb is visible
    // light, not a narrowband H-alpha/EUV false-colour image. Exposure is a
    // display choice, independent of the compressed scene's geometric scales.
    vec3 limb=vec3(1.0)-vec3(0.51,0.59,0.66)*edge
                              -vec3(0.18,0.18,0.17)*edge*edge;
    // Leave room under the filmic shoulder for the resolved bright granules.
    // The illustrative display has a warmer white balance.
    vec3 emission=scientific?vec3(1.83,1.60,1.36):vec3(2.26,1.27,0.55);
    return emission*limb*solar_granulation(body_normal,footprint,scientific);
}

vec3 solar_glow_tint(bool scientific) {
    return scientific?vec3(1.0,0.84,0.66):vec3(1.0,0.60,0.25);
}

// Three image-space scales keep the immediate shoulder compact and give
// the outer glow a gradual, dim tail. Both views use the same exposure.
vec3 solar_glow_profile(float core,float shoulder,float tail,bool scientific) {
    float lobe=0.159*exp(-core)+0.109*exp(-shoulder)+0.026*exp(-tail);
    return solar_glow_tint(scientific)*lobe;
}

vec3 solar_lens_glow(float edge_angle,float source_angle,float angular_pixel,bool scientific) {
    float extent=min(0.10,source_angle*1.8);
    if(edge_angle>=extent)return vec3(0.0);
    float narrow=max(min(source_angle*0.09,0.012),max(angular_pixel*0.5,0.0002));
    float broad=max(min(source_angle*0.32,0.034),max(angular_pixel*0.8,0.0004));
    float support=1.0-smoothstep(extent*0.70,extent,edge_angle);
    return solar_glow_profile(3.0*edge_angle/narrow,edge_angle/narrow,
                              edge_angle/broad,scientific)*support;
}

float solar_corona_column(float z,float impact) {
    // Analytic integral of 1/(impact^2+z^2)^2, with impact >= 1.
    float square=impact*impact;
    return (atan(z/impact)+z*impact/(square+z*z))/(2.0*square*impact);
}

const float solar_corona_extent=3.8;

// Approximate the angular structure at the tangent of the column, where
// the weight peaks. Sampling on the solar sphere avoids a longitude seam
// and keeps the fans registered during a roll or a change of viewing pole.
// This is an enhanced display exposure, never a map of active regions.
vec3 solar_corona_light(vec3 radial,float impact,float column,float pixel,bool scientific) {
    float altitude=impact-1.0;
    float coverage=smoothstep(0.0,clamp(pixel,0.0001,0.08),altitude);
    float footprint=pixel/impact;
    // Broader fans contain thinner radial filaments. Shear their roots a
    // little as the envelope opens out. Filter angular detail at distance.
    float shear=altitude/(0.6+altitude);
    vec3 p=normalize(radial*vec3(1.0,1.0+0.52*shear,1.0));
    float fan=solar_filtered_noise(p*4.8+vec3(3.2,1.8,9.3),footprint*6.0)
              *solar_optics_detail(footprint,6.0);
    float bundle=solar_filtered_noise(p*19.0+fan,footprint*28.0)
                 *solar_optics_detail(footprint,28.0);
    float fibers=0.0;
    float detail=solar_optics_detail(footprint,160.0);
    if(detail>0.0)fibers=detail*solar_filtered_noise(p*119.0+bundle+fan,footprint*130.0);
    float structure=clamp(0.68+fan*1.55+bundle*0.80+fibers*0.61*exp(-altitude*3.0),0.04,2.1);
    float falloff=0.018*exp(-altitude*3.6)+0.0016;
    float intensity=column*falloff*coverage*(0.25+structure*structure);
    return (scientific?vec3(1.0,0.98,0.94):vec3(1.6,1.15,0.66))*intensity;
}

vec3 solar_imaging_glow(vec3 origin,vec3 ray,vec3 sun_center,float sun_radius,
                       float visible_depth,float angular_pixel,bool scientific) {
    // Separately labelled local imaging glow. It gives a bright source a
    // readable warm-white shoulder under the scene's compressed display
    // exposure; it is NOT coronal brightness, magnetic plasma or a PSF solver.
    // Source-depth masking intentionally preserves foreground silhouettes.
    vec3 offset=sun_center-origin;
    float along=dot(offset,ray),distance2=dot(offset,offset);
    if(along<=0.0 || visible_depth<=along || sun_radius<=0.0)return vec3(0.0);
    vec3 miss=cross(offset,ray);
    float impact2=dot(miss,miss);
    float distance=sqrt(distance2);
    float bound=sun_radius+min(sun_radius*1.8,distance*0.10);
    if(impact2<sun_radius*sun_radius || impact2>bound*bound)return vec3(0.0);
    float source_angle=asin(clamp(sun_radius/max(distance,sun_radius),0.0,0.999));
    float edge_angle=max(0.0,atan(sqrt(impact2),along)-source_angle);
    return solar_lens_glow(edge_angle,source_angle,angular_pixel,scientific);
}

vec3 solar_ring_zones(float r,float radial_footprint) {
    // Fraction of the radial pixel interval covered by each C/B/A region.
    // Keep geometric coverage separate from optical depth. Applying the
    // grazing-angle exponential to a partly covered pixel makes even a sliver
    // of ice opaque and causes the Cassini division to blink during motion.
    // Smooth cubic coverage approximates the projection of a square pixel.
    // A half-width of sqrt(5/12) matches its variance and rounds the corners
    // of bright subpixel edges before the nonlinear display transform.
    float width=0.6455*max(abs(radial_footprint),0.00005);
    vec3 near_edge=vec3(1.24,1.526,2.027);
    vec3 far_edge=vec3(1.526,1.951,2.269);
    return smoothstep(-width,width,r-near_edge)-smoothstep(-width,width,r-far_edge);
}

float solar_optics_bands(float r,float cells,float footprint) {
    // A density profile sampled along radius or latitude. A compact
    // integer lattice avoids periodic stripes and matches both shader APIs.
    float weight=1.0-smoothstep(0.25,1.05,footprint*cells);
    if(weight<=0.0)return 0.0;
    float x=r*cells;
    float cell=floor(x);
    uvec2 bin=uvec2(uint(cell))+uvec2(0,1);
    bin=bin*1664525u+1013904223u;
    bin=(bin^(bin>>16u))*2246822519u;
    vec2 value=vec2(bin>>16u)/32768.0-1.0;
    return weight*mix(value.x,value.y,smoothstep(0.12,0.88,x-cell));
}

// Linear ice colour and normal optical depth. Keep scattering and shadow
// density on the same radial profile, including the empty Cassini division.
vec4 solar_ring_material(float r,float radial_footprint,out float coverage) {
    coverage=0.0;
    float margin=0.65*max(radial_footprint,0.00005);
    if(r<1.24-margin || r>2.269+margin)return vec4(0.0);
    vec3 zones=solar_ring_zones(r,radial_footprint);
    coverage=dot(zones,vec3(1.0));
    if(coverage<0.00001)return vec4(0.0);
    zones/=coverage;
    float broad=solar_optics_bands(r,15.0,radial_footprint);
    float medium=solar_optics_bands(r,43.0,radial_footprint);
    float fine=solar_optics_bands(r,101.0,radial_footprint);
    float finer=solar_optics_bands(r,259.0,radial_footprint);
    float micro=solar_optics_bands(r,681.0,radial_footprint);
    float strata=0.49*medium+0.59*fine+0.47*finer+0.38*micro;
    float c=0.10+0.03*broad+0.10*strata;
    float b=1.43+0.38*broad+0.82*strata;
    float a=0.53+0.087*broad+0.22*strata;
    float tau=dot(zones,max(vec3(c,b,a),vec3(0.025)));
    // In the opaque regions a change in optical depth alone is invisible.
    // Model a darker, dustier inner B ring and a lighter outer rim.
    vec3 ice=mix(vec3(0.64,0.56,0.45),vec3(0.96,0.90,0.81),smoothstep(1.53,1.86,r));
    vec3 srgb=vec3(0.55,0.48,0.43)*zones.x+ice*zones.y
               +vec3(0.73,0.71,0.67)*zones.z;
    srgb*=0.93+0.07*broad+0.24*strata;
    return vec4(pow(min(srgb,vec3(1.0)),vec3(2.2)),tau);
}

float solar_ring_opacity(float r,float footprint,float incidence) {
    float coverage;
    float tau=solar_ring_material(r,footprint,coverage).a;
    return coverage*(1.0-exp(-tau/max(abs(incidence),0.005)));
}

// Differentiate the projected shadow in equatorial radii. The radial
// gradient is the same for an orthographic or perspective surface hit.
float solar_ring_shadow(vec3 position,vec3 dx,vec3 dy,vec3 axis,vec3 sun,float sun_angle) {
    float incidence=dot(axis,sun);
    if(abs(incidence)<0.0001)return 1.0;
    float distance=-dot(position,axis)/incidence;
    if(distance<=0.0)return 1.0;
    vec3 point=position+sun*distance;
    float r=length(point);
    vec3 radial=point/max(r,0.00001);
    vec3 gradient=radial-axis*(dot(radial,sun)/incidence);
    float pixel=length(vec2(dot(gradient,dx),dot(gradient,dy)));
    float penumbra=sun_angle*distance*length(gradient);
    return 1.0-solar_ring_opacity(r,max(pixel,penumbra),incidence);
}

float solar_ring_body_shadow(vec3 point,vec3 axis,vec3 sun,
                             float footprint,float sun_angle,float polar_ratio) {
    // Test against the same oblate ellipsoid as the rendered body. The
    // penumbra uses the solar angular radius independently of display scale.
    float k=clamp(polar_ratio,0.5,1.0);
    float flatten=1.0/(k*k)-1.0;
    vec3 metric_sun=sun+axis*(flatten*dot(axis,sun));
    float quadratic=dot(sun,metric_sun);
    float projection=dot(point,metric_sun);
    if(projection>=0.0)return 1.0;
    float axial=dot(point,axis);
    float metric2=dot(point,point)+flatten*axial*axial;
    float miss=sqrt(max(0.0,metric2-projection*projection/quadratic));
    float distance=-projection/quadratic;
    float softness=clamp(max(abs(footprint)*1.15,max(sun_angle,0.00001)*distance)/k,
                         0.00008,0.10);
    return smoothstep(1.0-softness,1.0+softness,miss);
}

vec4 solar_ring_scatter(vec3 relative_point_in_saturn_radii,vec3 ring_normal,
                       vec3 direction_to_viewer,vec3 direction_to_sun,
                       float radial_footprint,float sun_angular_radius,
                       bool scientific,float polar_ratio) {
    float r=length(relative_point_in_saturn_radii);
    float coverage;
    vec4 ring_material=solar_ring_material(r,radial_footprint,coverage);
    float tau=ring_material.a;
    if(tau<0.00001)return vec4(0.0);
    vec3 axis=normalize(ring_normal);
    vec3 view=normalize(direction_to_viewer),sun=normalize(direction_to_sun);
    float signed_view=dot(axis,view),signed_sun=dot(axis,sun);
    float mu=max(abs(signed_view),0.008),mu0=max(abs(signed_sun),0.0005);
    float alpha=1.0-exp(-tau/mu);
    vec3 albedo=ring_material.rgb;
    float phase_cos=clamp(dot(view,sun),-1.0,1.0);
    float scatter;
    if(signed_view*signed_sun>=0.0) {
        // Same-side single scattering: finite grazing behaviour and stronger
        // backscatter at small phase angles, without a metallic/specular disc.
        scatter=mu0/(mu+mu0)*(1.0-exp(-tau*(1.0/mu+1.0/mu0)));
        scatter*=1.54*(0.72+0.28*pow(max(phase_cos,0.0),8.0));
    } else {
        // Opposite-side transmission. Dense B rings darken strongly, while
        // thinner C/A material can still transmit sunlight. The equal-cosine
        // limit avoids subtractive cancellation and division by zero.
        if(abs(mu-mu0)<0.01*max(mu,mu0)) {
            float optical=tau/max(0.0005,0.5*(mu+mu0));
            scatter=optical*exp(-optical);
        } else {
            scatter=mu0/(mu0-mu)*(exp(-tau/mu0)-exp(-tau/mu));
        }
        scatter*=1.085*(0.60+0.40*pow(max(-phase_cos,0.0),5.0));
    }
    float shadow=solar_ring_body_shadow(relative_point_in_saturn_radii,axis,sun,
                                        radial_footprint,sun_angular_radius,polar_ratio);
    float planetshine=0.012*max(dot(relative_point_in_saturn_radii/r,sun),0.0)/(r*r);
    float fill=(scientific?0.001:0.004)+planetshine;
    // Return straight linear colour and Beer-Lambert alpha. Dividing the
    // integrated radiance by alpha makes ordinary mix(background,rgb,alpha)
    // correct for both transparent C and optically thick B rings.
    vec3 color=albedo*(max(scatter,0.0)*shadow/max(alpha,0.00001)+fill);
    return vec4(max(color,vec3(0.0)),clamp(coverage*alpha,0.0,1.0));
}

vec3 solar_optics_tone(vec3 linear) {
    vec3 x=max(linear,vec3(0.0));
    return clamp((x*(2.51*x+0.03))/(x*(2.43*x+0.59)+0.14),0.0,1.0);
}

// Controlled HDR linear shoulder for FP16 scene-linear targets. Preserves
// SDR midtones while retaining real >1.0 headroom (up to ~2.8x SDR white)
// for the Sun photosphere, corona, bright stars, night lights and ice rings.
vec3 solar_hdr_tone(vec3 linear) {
    vec3 x=max(linear,vec3(0.0));
    const float peak=2.8;
    return (x*(peak+0.25*x))/(peak+x);
}

// Uranus's narrow, low-albedo charcoal-ice ring system (6/5/4/alpha/beta/eta/
// gamma/delta plus the outer epsilon ring at 1.97..2.01 equatorial radii).
// Uses pixel-footprint antialiased coverage like Saturn's main rings.
vec4 uranus_ring_material(float r,float radial_footprint,out float coverage) {
    coverage=0.0;
    float width=0.6455*max(abs(radial_footprint),0.00008);
    if(r<1.62-width || r>2.03+width)return vec4(0.0);
    // Inner alpha/beta/eta/gamma/delta group (1.64..1.91) and outer epsilon (1.96..2.01).
    float inner=smoothstep(-width,width,r-1.64)-smoothstep(-width,width,r-1.91);
    float eps=smoothstep(-width,width,r-1.965)-smoothstep(-width,width,r-2.012);
    coverage=clamp(inner+eps,0.0,1.0);
    if(coverage<0.00001)return vec4(0.0);
    float bands=0.5+0.5*solar_optics_bands(r,54.0,radial_footprint);
    float fine=0.5+0.5*solar_optics_bands(r,148.0,radial_footprint);
    float tau=inner*(0.035+0.055*bands*fine)+eps*(0.14+0.12*fine);
    vec3 srgb=mix(vec3(0.24,0.28,0.32),vec3(0.42,0.48,0.52),eps/(coverage+0.0001));
    return vec4(pow(srgb,vec3(2.2)),tau);
}

vec4 uranus_ring_scatter(vec3 relative_point,vec3 ring_normal,
                         vec3 direction_to_viewer,vec3 direction_to_sun,
                         float radial_footprint,float sun_angular_radius,
                         bool scientific,float polar_ratio) {
    float r=length(relative_point);
    float coverage;
    vec4 mat=uranus_ring_material(r,radial_footprint,coverage);
    float tau=mat.a;
    if(tau<0.00001)return vec4(0.0);
    vec3 axis=normalize(ring_normal);
    vec3 view=normalize(direction_to_viewer),sun=normalize(direction_to_sun);
    float mu=max(abs(dot(axis,view)),0.012);
    float alpha=1.0-exp(-tau/mu);
    float phase=0.65+0.35*pow(max(dot(view,sun),0.0),4.0);
    float shadow=solar_ring_body_shadow(relative_point,axis,sun,
                                        radial_footprint,sun_angular_radius,polar_ratio);
    float gain=(scientific?0.48:0.85)*phase;
    vec3 color=mat.rgb*(gain*shadow+0.004);
    return vec4(max(color,vec3(0.0)),clamp(coverage*alpha,0.0,1.0));
}

#endif
