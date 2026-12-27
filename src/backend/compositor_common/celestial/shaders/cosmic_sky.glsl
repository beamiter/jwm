// Shared, bounded celestial sphere for the astronomy and solar-system renderers.
// Included by panorama::cosmic_shader_source before either GLSL dialect compiles.
// The catalogue is NASA SVS 4851 (Gaia/Hipparcos/Tycho). Alpha is DATA:
// 1 - alpha is the constellation-figure mask, not surface transparency.
// Old opaque sky JPEGs naturally have no figure overlay.
const float COSMIC_PI = 3.141592653589793;
const float COSMIC_TAU = 6.283185307179586;
// Zero preserves legacy diagnostic probes. Production scientific mode sets 1
// to suppress invented sky-sphere landmarks. The local 3D volumes below use
// observed catalogue positions with explicitly illustrative internal geometry.
uniform int cosmic_scientific;
uniform bool hide_figures;
// World-space displacement of the local viewer, bounded to a unit sphere.
// The distant atlas, guides and deep-sky catalogue retain their directions.
uniform vec3 sky_observer;

// One fixed, right-handed framing in every mode. Camera-forward initially
// faces the Galactic centre with a 22-degree roll. Manual orientation then
// explores the entire sphere, including both poles, without latitude clamping.
vec3 cosmic_galactic(vec3 world) {
    return vec3(world.z,
                -0.3746065934 * world.x + 0.9271838546 * world.y,
                -0.9271838546 * world.x - 0.3746065934 * world.y);
}

vec2 cosmic_uv(vec3 q) {
    // NASA's Galactic-map longitude increases LEFT from the centre at l=0.
    // GLSL leaves atan(0,0) undefined. Longitude is arbitrary exactly at a
    // pole; select the central meridian before the finite polar mip footprint.
    float longitude = dot(q.xz,q.xz) > 1e-20 ? atan(q.z,q.x) : 0.0;
    return vec2(0.5 - longitude / COSMIC_TAU,
                0.5 - asin(clamp(q.y, -1.0, 1.0)) / COSMIC_PI);
}

vec2 cosmic_gradient(vec3 q, vec3 dq) {
    // Differentiate the continuous direction rather than atan's branch cut.
    float horizontal2 = max(dot(q.xz, q.xz), 1e-10);
    return vec2((q.z*dq.x - q.x*dq.z) / (COSMIC_TAU*horizontal2),
                -dq.y / (COSMIC_PI*max(sqrt(horizontal2), 1e-5)));
}

float cosmic_hash(vec3 p) {
    p = fract(p * 0.1031);
    p += dot(p, p.yzx + 33.33);
    return fract((p.x + p.y) * p.z);
}

float cosmic_noise(vec3 p) {
    vec3 cell = floor(p), f = fract(p);
    f = f*f*(3.0-2.0*f);
    return mix(mix(mix(cosmic_hash(cell), cosmic_hash(cell+vec3(1,0,0)), f.x),
                   mix(cosmic_hash(cell+vec3(0,1,0)), cosmic_hash(cell+vec3(1,1,0)), f.x), f.y),
               mix(mix(cosmic_hash(cell+vec3(0,0,1)), cosmic_hash(cell+vec3(1,0,1)), f.x),
                   mix(cosmic_hash(cell+vec3(0,1,1)), cosmic_hash(cell+vec3(1,1,1)), f.x), f.y), f.z);
}

// A seamless, time-independent fallback. Compact star kernels vanish before
// their 3D cell boundaries, so a pole or longitude seam never resets the field.
// Unresolved stars fade to a bounded contribution instead of shimmering.
vec3 cosmic_fallback(vec3 q, float footprint) {
    vec3 grid = q * 320.0, cell = floor(grid);
    float chance = cosmic_hash(cell);
    float distance = length(fract(grid) - 0.5);
    float width = max(0.025, min(0.23, footprint * 220.0));
    float star = exp(-distance*distance/(width*width));
    star *= 1.0 - smoothstep(0.25, 0.38, distance);
    star *= smoothstep(0.988, 1.0, chance) * min(1.0, 0.0025/(width*width));
    vec3 tint = mix(vec3(0.50,0.67,1.0), vec3(1.0,0.81,0.57), cosmic_hash(cell+19.0));
    float band = exp(-q.y*q.y*65.0);
    float clouds = cosmic_noise(q*8.0 + 37.0);
    float dust = exp(-pow((q.y + 0.02*sin(q.z*8.0))*32.0, 2.0));
    return vec3(0.0004,0.0007,0.0015) + tint*star*0.55
         + vec3(0.009,0.011,0.018)*band*(0.3+clouds)*(1.0-0.7*dust);
}

// Deep-sky landmarks in galactic l/b frame. The first four preserve the
// preceding renderer's coordinates. Additional positions are IAU galactic
// catalogue approximations; the artistic morphologies are NOT telescope data.
// The CPU picking catalogue uses the same centres and radii.
uniform int cosmic_focus_target; // 0=overview; 1..12=close-up
const vec3 COSMIC_NEBULA_DIRECTION[12] = vec3[12](
    vec3(-0.824943831, -0.331876518, -0.457521204), // Orion / M42
    vec3( 0.994392948, -0.020361000,  0.103769428), // Lagoon / M8
    vec3( 0.299894690, -0.010897463, -0.953910069), // Carina / NGC 3372
    vec3( 0.956448362,  0.013831226,  0.291573709), // Eagle / M16
    vec3(-0.481332547, -0.367637672,  0.795714472), // Andromeda / M31
    vec3(-0.589171791, -0.519966434,  0.618475147), // Triangulum / M33
    vec3(-0.895824129, -0.036120457, -0.442938419), // Rosette / NGC 2237
    vec3( 0.272581208, -0.148499838,  0.950603641), // Veil / NGC 6960
    vec3(-0.991766641, -0.100709012, -0.079098822), // Crab / M1
    vec3( 0.437945624, -0.840188215,  0.319824004), // Helix / NGC 7293
    vec3(-0.891847080, -0.399069159,  0.212961479), // Pleiades / M45
    vec3( 0.094967342,  0.014311211,  0.995377513) // North America / NGC 7000
);
const float COSMIC_NEBULA_RADIUS[12] = float[12](0.032, 0.026, 0.039, 0.025, 0.062, 0.048, 0.034, 0.036, 0.023, 0.033, 0.038, 0.037);

// A close-up visits just the selected landmark. Keeping the range uniform
// across a draw also avoids duplicating the noise kernel for every object.
ivec2 cosmic_target_range(int count) {
    if (cosmic_focus_target == 0) return ivec2(0,count);
    if (cosmic_focus_target < 1 || cosmic_focus_target > count) return ivec2(0);
    return ivec2(cosmic_focus_target-1,cosmic_focus_target);
}

vec3 cosmic_nebulae(vec3 q, float footprint) {
    vec3 emission = vec3(0.0);
    ivec2 targets = cosmic_target_range(12);
    for (int i=targets.x; i<targets.y; ++i) {
        vec3 centre = COSMIC_NEBULA_DIRECTION[i];
        float radius = COSMIC_NEBULA_RADIUS[i];
        vec3 delta = (q-centre)/radius;
        float radius2 = dot(delta,delta);
        if (radius2 >= 4.0) continue;
        vec3 tangent = normalize(cross(vec3(0,1,0),centre));
        vec3 north = cross(centre,tangent);
        vec3 p = vec3(dot(delta,tangent),dot(delta,north),float(i)*7.3);
        float density = 0.0, weight = 0.57, frequency = 2.6;
        for (int octave=0; octave<4; octave++) {
            float visible = 1.0-smoothstep(0.3,0.9,footprint*frequency/radius);
            if (visible <= 0.001) break;
            density += weight*visible*cosmic_noise(p*frequency+vec3(8.1,3.7,17.0));
            frequency *= 2.03; weight *= 0.5;
        }
        float envelope = exp(-radius2*1.2)*(1.0-smoothstep(2.4,4.0,radius2));
        float filament = smoothstep(0.22,0.68,density);
        float lane = exp(-pow((p.y + 0.20*sin(p.x*4.0+float(i)))*5.0,2.0));
        vec3 warm = i==2 ? vec3(0.16,0.065,0.020) : vec3(0.15,0.024,0.060);
        vec3 cool = i==0 ? vec3(0.030,0.105,0.14) : vec3(0.032,0.066,0.13);
        float lum = envelope*(0.20+1.8*filament)*(1.0-0.78*lane);
        if (i==4 || i==5) {
            // Andromeda/Triangulum: tilted spiral-disk sketches with dust arms.
            vec2 disk=vec2(p.x,p.y*1.6);
            float r=length(disk), theta=atan(disk.y,disk.x);
            float arms=0.50+0.50*cos(2.0*theta-r*9.0+1.5*density);
            float bulge=exp(-r*r*8.0);
            lum=exp(-r*r*1.1)*(0.3+1.25*arms*filament)+bulge*0.55;
            warm=vec3(0.16,0.11,0.065);
            cool=vec3(0.028,0.070,0.14);
        } else if (i==9) {
            // Helix: luminous ring with a dim central cavity.
            lum *= 0.22+1.9*exp(-pow((length(p.xy)-0.78)*2.1,2.0));
            cool=vec3(0.025,0.15,0.14);
        } else if (i==10) {
            // Pleiades: compact cluster stars and fine blue reflection haze.
            float stars=pow(cos(p.x*17.0)*cos(p.y*13.0)*0.5+0.5,18.0);
            lum=lum*0.55+envelope*stars*0.9;
            cool=vec3(0.048,0.11,0.19);
        } else if (i==7 || i==8) {
            // Veil and Crab: sparse supernova filaments rather than full discs.
            lum *= 0.30+1.6*abs(sin(p.x*8.0+p.y*3.0+density*7.0));
        }
        emission += mix(warm,cool,smoothstep(0.28,0.76,density))*lum;
    }
    return emission;
}

// Software rasterizers sample moving skies on a smaller grid, then resolve
// the same rays onto the native canvas. The default (0) is a direct draw.
uniform int motion_pass;
uniform vec4 motion_rect;
uniform vec2 motion_grid;
uniform float nebula_blend;

// At high magnification the projected star kernels can become tens of
// pixels wide. Reconstruct a cubic B-spline from four bilinear samples.
// The two weights along each axis always sum to one, including at a seam.
vec4 cosmic_magnified_map(vec2 uv, vec2 size) {
    vec2 p=uv*size-0.5, cell=floor(p), f=p-cell, g=1.0-f;
    vec2 w0=g*g*g/6.0, w3=f*f*f/6.0;
    vec2 w1=2.0/3.0-f*f*(1.0-0.5*f);
    vec2 w2=2.0/3.0-g*g*(1.0-0.5*g);
    vec2 a=(cell-0.5+w1/(w0+w1))/size;
    vec2 b=(cell+1.5+w3/(w2+w3))/size;
    vec2 w=w2+w3;
    vec4 lo=mix(textureLod(sky_map,a,0.0),
                textureLod(sky_map,vec2(b.x,a.y),0.0),w.x);
    vec4 hi=mix(textureLod(sky_map,vec2(a.x,b.y),0.0),
                textureLod(sky_map,b,0.0),w.x);
    return mix(lo,hi,w.y);
}

vec3 cosmic_map_radiance(vec3 e) {
    return 0.50*e*(e*(e*0.305306011+0.682171111)+0.012522878);
}

// Low-amplitude optical wings around catalogue stars. Isolate small
// sources on the sphere before adding scattered light: the guide is in
// alpha, and a uniform sky contributes nothing, even at a longitude seam.
vec3 cosmic_star_wings(vec2 uv, vec3 surround, float pitch) {
    float lod=log2(max(2.55,pitch));
    vec3 core=cosmic_map_radiance(textureLod(sky_map,uv,lod).rgb);
    vec3 wing=max(vec3(0.0),core-surround);
    return wing*(0.62*smoothstep(0.0007,0.008,dot(wing,vec3(0.25,0.6,0.15))));
}

// When one atlas texel spans tens of pixels, recover a compact source
// at each resolved local maximum. A parabola through the adjacent samples
// locates the peak between texel centres. Fit in RGB only: the constellation
// coverage stored in alpha must never produce a light source.
vec3 cosmic_stellar_core(vec2 uv, float pitch) {
    vec2 size=vec2(textureSize(sky_map,0));
    vec2 texel=uv*size;
    vec2 delta=fract(texel)-0.5;
    vec2 centre=(floor(texel)+0.5)/size;
    vec3 rgb=textureLod(sky_map,centre,0.0).rgb;
    vec3 luma=vec3(0.25,0.6,0.15);
    float peak=dot(luma,rgb);
    if (peak<=0.085) return vec3(0.0);
    vec2 dx=vec2(1.0/size.x,0.0), dy=vec2(0.0,1.0/size.y);
    vec2 lo=vec2(dot(luma,textureLod(sky_map,centre-dx,0.0).rgb),
                 dot(luma,textureLod(sky_map,centre-dy,0.0).rgb));
    vec2 hi=vec2(dot(luma,textureLod(sky_map,centre+dx,0.0).rgb),
                 dot(luma,textureLod(sky_map,centre+dy,0.0).rgb));
    vec2 shoulder=max(lo,hi);
    float prominence=peak-max(shoulder.x,shoulder.y);
    if (prominence<=0.006) return vec3(0.0);
    vec2 offset=clamp(0.5*(hi-lo)/(2.0*peak-lo-hi),-0.31,0.31);
    vec2 d=delta-offset;
    float width2=0.0016+0.60*pitch*pitch;
    float r2=dot(d,d)/width2;
    float wing=1.0/(1.0+0.12*r2);
    float psf=(exp(-r2)+0.14*wing*wing)*0.0016/width2;
    psf*=1.0-smoothstep(0.36,0.50,max(abs(delta.x),abs(delta.y)));
    return cosmic_map_radiance(rgb)*(psf*22.0*smoothstep(0.006,0.082,prominence));
}

// Half-ray integrals through Gaussian thin and thick discs from (-0.58,0,0).
// With density exp2(-3.8*r^2-k*y^2), substitute t=s*sqrt(a) in the integral
// along the ray, a=3.8+(k-3.8)*q.y^2. The remaining normal CDF times exp2(x*x)
// is approximated by a reciprocal cubic (<0.4% error for |x|<=1.131).
// The target is sqrt(pi/(4*ln2)) * exp2(x*x - 3.8*0.58^2) * (1+erf(x*sqrt(ln2))).
vec2 cosmic_disc_columns(vec3 q) {
    vec2 width=inversesqrt(3.8+(vec2(440.0,71.0)-3.8)*(q.y*q.y));
    vec2 x=(3.8*0.58*q.x)*width;
    return width/(2.2786+x*(-2.1329+x*(0.4291+x*0.0714)));
}

// Illustrative depth and stellar populations, not inferred 3D positions.
vec4 cosmic_galaxy_volume(vec3 q) {
    // Closest approach to the tilted bar in its triaxial metric.
    vec3 origin=vec3(-0.58*4.5,0.0,-0.58*6.0);
    vec3 dir=vec3(4.5*q.x-2.4*q.z,14.0*q.y,6.0*q.x+11.25*q.z);
    float t=max(0.0,-dot(origin,dir)/dot(dir,dir));
    vec3 closest=origin+t*dir;
    float core=exp2(-dot(closest,closest))*smoothstep(0.0,0.2,t);
    vec2 column=cosmic_disc_columns(q);
    // The arm tangencies enhance young blue light on both sides of the
    // bulge. Use direction cosines to remain continuous across longitude.
    vec2 offset=(q.x-vec2(0.75,0.24)-q.z*vec2(0.07,-0.04))*vec2(5.6,4.0);
    vec2 arms=1.0/(1.0+offset*offset);
    float young=column.x*(0.48+dot(arms,vec2(1.2,1.6)));
    vec3 light=vec3(0.018,0.019,0.031)*column.y+vec3(0.015,0.038,0.114)*young;
    light+=vec3(0.438,0.198,0.041)*core;
    return vec4(light,1.0-0.58*column.x);
}

// Catalogue dark lanes attenuate the disc. Separate compact peaks before
// tinting the diffuse light to avoid turning any guide into a bright star.
vec3 cosmic_galaxy_exposure(vec4 volume, vec2 uv, float pitch, float zoom, float narrow, vec3 rgb) {
    float lod=log2(max(8.0,pitch*2.0));
    vec3 diffuse=cosmic_map_radiance(textureLod(sky_map,uv,lod).rgb);
    vec3 base=cosmic_map_radiance(rgb);
    float brightness=dot(base,vec3(0.28,0.58,0.14));
    float local=dot(diffuse,vec3(0.28,0.58,0.14));
    float clarity=brightness/(brightness+0.027);
    float window=smoothstep(0.0,0.012,local);
    float clear=0.004+3.05*clarity*window;
    vec3 stars=max(vec3(0.0),base-diffuse);
    float contrast=brightness-local;
    float peak=smoothstep(0.0005,0.025,contrast);
    // Concentrate compact, high-contrast peaks at large magnifications and
    // roll off the highlights so even the brightest stars retain colour.
    float focus=smoothstep(0.02,0.235,contrast);
    vec3 gas=volume.rgb*clear*mix(volume.a,1.0,clarity);
    vec3 tint=mix(vec3(0.68,1.38,2.88),vec3(1.74,2.15,2.70),clarity);
    vec3 color=base*tint+stars*peak*(5.0+zoom*(14.8*focus-4.85))+gas;
    color+=cosmic_star_wings(uv,diffuse,pitch)*(1.0-zoom);
    if (narrow>0.0) {
        vec3 ambient=0.095*(min(base,diffuse)*tint+gas);
        color=mix(color,ambient+cosmic_stellar_core(uv,pitch),narrow);
    }
    return color/(1.0+(0.80+0.19*zoom)*color);
}

// Shared integer-lattice helpers defined alongside the nebula volumes.
uint nebula_cell(vec3 p);
vec4 nebula_random(uint key);
float nebula_noise(vec3 p);

// Far root of |eye + t*ray| = 1. The observer is inside every shell.
// The two intersections use the same world ray even at the poles.
vec3 cosmic_shell(vec3 ray, vec3 eye) {
    float along=dot(eye,ray);
    return eye+ray*(sqrt(1.0-dot(eye,eye)+along*along)-along);
}

// Illustrative scattering centres in local dust. A cell contributes only
// inside its inscribed sphere. Tangential filtering widens subpixel cores
// while the radial envelope keeps their brightness stable across zoom.
vec3 cosmic_glints(vec3 n, float footprint) {
    vec3 p=n*58.0;
    vec4 v=nebula_random(nebula_cell(p));
    if (v.w<=0.84) return vec3(0.0);
    vec3 d=fract(p)-0.5+(v.xyz-0.5)*0.36;
    float rr=dot(d,d);
    if (rr>=0.098) return vec3(0.0);
    float height=dot(d,n);
    float radius2=max(0.0,rr-height*height);
    float weight=(1.0-smoothstep(0.013,0.098,rr))*smoothstep(0.84,1.0,v.w);
    float width2=0.0026+1050.0*footprint*footprint;
    float psf=width2/(width2+radius2);
    vec3 tint=mix(vec3(0.23,0.58,1.0),vec3(1.0,0.69,0.38),smoothstep(0.18,0.82,v.x));
    return tint*(weight*0.0026*psf*psf/width2);
}

vec3 cosmic_foreground(vec3 sky, vec3 q, float footprint, float lens) {
    // Match the angular fade on native and temporarily reduced grids.
    float wide=smoothstep(0.07,0.32,lens*resolution.y);
    if (wide==0.0) return sky;
    vec3 eye=cosmic_galactic(sky_observer);
    vec3 middle=cosmic_shell(q,eye*0.028);
    float band=1.0-smoothstep(0.02,0.44,abs(middle.y));
    if (band>0.0) {
        vec3 p=middle*vec3(9.0,23.0,10.0)+vec3(2.2,0.3,18.1);
        float coarse=nebula_noise(p);
        float grain=nebula_noise(p.yzx*3.4+coarse*1.8);
        float wisps=nebula_noise(p.zxy*14.0+vec3(3.2,-2.5,1.7)*grain);
        float x=(0.64*coarse+0.25*grain+0.11*wisps-0.48)*8.0;
        float veil=wide*band/(1.0+x*x);
        // Blue light is absorbed more strongly behind nearby dust.
        sky*=1.0-vec3(0.32,0.43,0.56)*veil;
        sky+=vec3(0.0025,0.0047,0.0105)*(veil*grain*(0.3+1.4*wisps));
    }
    // The nearer grains shift about three times as far as the veil.
    vec3 close=cosmic_shell(q,eye*0.094);
    return sky+wide*(cosmic_glints(close,footprint)
                    +0.35*cosmic_glints(middle.yzx,footprint));
}

// Single atlas sample outside Milky Way mode. No per-star traversal.
vec3 cosmic_sky_background(vec3 world, vec3 world_dx, vec3 world_dy, bool mapped, bool observed) {
    vec3 q = cosmic_galactic(world);
    vec3 dx = cosmic_galactic(world_dx), dy = cosmic_galactic(world_dy);
    vec2 angular = vec2(length(dx),length(dy));
    float footprint = max(angular.x,angular.y);
    vec3 color;
    bool galaxy=observed && nebula_blend<1.0;
    vec4 disc=vec4(0.0);
    if (galaxy) disc=cosmic_galaxy_volume(q);
    if (mapped) {
        // A drag can change the shading grid by up to 5x without changing
        // the lens. Use native rays for exposure and guide visibility,
        // retaining the actual filter footprint for all texture taps.
        vec2 native_scale=motion_pass==1 ? motion_grid/motion_rect.zw : vec2(1.0);
        angular*=native_scale;
        float lens=max(angular.x,angular.y);
        vec2 uv = cosmic_uv(q);
        vec2 uv_dx = cosmic_gradient(q,dx), uv_dy = cosmic_gradient(q,dy);
        // Select a coarse mip on the pole where longitude is arbitrary.
        if (dot(q.xz,q.xz) < footprint*footprint*0.25) {
            uv_dx.x = 0.5; uv_dy.x = 0.5;
        }
        vec2 size=vec2(1.0);
        float pitch=0.0, zoom=0.0, cubic=0.0, narrow=0.0;
        if (galaxy) {
            size=vec2(textureSize(sky_map,0));
            vec2 span=vec2(length(uv_dx*size),length(uv_dy*size));
            pitch=max(span.x,span.y);
            vec2 native_span=span*native_scale;
            zoom=1.0-smoothstep(0.22,0.56,max(native_span.x,native_span.y));
            narrow=1.0-smoothstep(0.035,0.165,max(native_span.x,native_span.y));
            // Never replace a minified sample with a level-zero kernel.
            cubic=zoom*(1.0-smoothstep(0.80,1.0,pitch));
        }
        // At full magnification the cubic samples supply RGB and coverage.
        // Keep the original sample for the transition to a local nebula.
        vec4 sample_value=vec4(0.0);
        if (cubic<1.0 || nebula_blend>0.0)
            sample_value=textureGrad(sky_map,uv,uv_dx,uv_dy);
        vec3 sky=cosmic_map_radiance(sample_value.rgb);
        if (galaxy) {
            if (cubic>0.0)
                sample_value=mix(sample_value,cosmic_magnified_map(uv,size),cubic);
            vec3 layer=cosmic_galaxy_exposure(disc,uv,pitch,zoom,narrow,sample_value.rgb);
            layer=cosmic_foreground(layer,q,footprint,lens);
            sky=mix(layer,sky,nebula_blend);
        }
        color=vec3(0.00035,0.00055,0.0010)+sky;
        float figures = clamp(1.0-sample_value.a,0.0,1.0);
        if (observed) {
            float fade=smoothstep(0.00010,0.00064,lens)*(1.0-nebula_blend);
            if (!hide_figures && figures>0.01 && fade>0.0) {
                // Use the filtered coverage alone in wide views. As the
                // stroke grows, sum the four gaps around its centre instead
                // of switching abruptly between the strongest edge taps.
                float inset=1.0-smoothstep(0.00098,0.00248,lens);
                float stroke=figures*(0.10+0.90*figures);
                if (inset>0.0) {
                    vec2 span=vec2(1.12)/size;
                    vec2 x=vec2(span.x,0.0), y=vec2(0.0,span.y);
                    float gaps=textureLod(sky_map,uv+x,0.0).a+textureLod(sky_map,uv-x,0.0).a
                              +textureLod(sky_map,uv+y,0.0).a+textureLod(sky_map,uv-y,0.0).a;
                    float interior=1.0/(1.0+2.15*gaps*gaps);
                    stroke*=mix(1.0,interior,inset);
                }
                color+=vec3(0.017,0.057,0.105)*stroke*fade;
            }
        } else {
            float visibility = 0.08+0.92*smoothstep(0.00025,0.0015,footprint);
            color += vec3(0.0035,0.010,0.018)*figures*0.22*visibility;
        }
    } else {
        color = cosmic_scientific != 0 ? vec3(0.00035,0.00055,0.0010) : cosmic_fallback(q,footprint);
        color+=disc.rgb*disc.a*(1.0-nebula_blend);
    }
    return cosmic_scientific != 0 || observed ? color : color + cosmic_nebulae(q,footprint);
}

vec3 cosmic_sky(vec3 world, vec3 world_dx, vec3 world_dy, bool mapped) {
    return cosmic_sky_background(world,world_dx,world_dy,mapped,false);
}

// JWM_DEEP_SKY_CATALOG_INCLUDE
uniform sampler2D deep_sky_map;
uniform bool deep_sky_mapped;
uniform float deep_sky_locator_radius;
uniform mat3 nebula_orbit;
uniform float nebula_distance;
// Camera-plane displacement in local +right, +up coordinates (length <= 1).
uniform vec2 nebula_observer;

// Taper the outer gas to zero at the same radius used by the ray bounds.
// The embedded sources have a smaller radius to leave room for their halos.
const float NEBULA_RADIUS_SQUARED=0.90;

// Continuous model-space gas, dust and ionization. These are illustrative
// three-dimensional structures, not a recovered gas distribution.

// Hash four corners at a time. Using integer lattice keys keeps adjacent cells
// continuous on either side of zero and avoids trigonometric hash noise in the
// innermost volume loop.
const uvec3 NEBULA_STRIDE=uvec3(1597334677u,3812015801u,2798796415u);
uint nebula_cell(vec3 p) {
    uvec3 key=uvec3(ivec3(floor(p)))*NEBULA_STRIDE;
    return key.x+key.y+key.z;
}

vec4 nebula_random(uint key) {
    uvec4 v=key+uvec4(0u,NEBULA_STRIDE.x,NEBULA_STRIDE.y,NEBULA_STRIDE.x+NEBULA_STRIDE.y);
    v=(v^(v>>16u))*2246822519u;
    return vec4(v>>8u)/16777216.0;
}

float nebula_noise(vec3 p, out float gradient) {
    uint key=nebula_cell(p);
    vec3 f=fract(p);
    vec3 t=f*f*(3.0-2.0*f);
    vec4 corners=mix(nebula_random(key),nebula_random(key+NEBULA_STRIDE.z),t.z);
    vec2 row=mix(corners.xz,corners.yw,t.x);
    // Differentiate the same interpolant in a fixed local direction.
    // This resolves a lit edge without another octave of lattice reads.
    vec2 d=6.0*f.xy*(1.0-f.xy);
    d*=vec2(mix(corners.y-corners.x,corners.w-corners.z,t.y),row.y-row.x);
    gradient=dot(d,vec2(0.7,-0.7));
    return mix(row.x,row.y,t.y);
}

float nebula_noise(vec3 p) {
    float unused;
    return nebula_noise(p,unused);
}

float nebula_ridge(float x) {
    return exp(-x*x);
}

// Match the tilted stellar and interstellar layers of each disc.
vec2 nebula_disc_slope(int target) {
    return vec2(0.030,target==4 ? -0.25 : -0.08);
}

float nebula_disc_height(vec3 p, int target) {
    return p.z-dot(p.xy,nebula_disc_slope(target));
}

// Reflect along the cube diagonal. Giving each octave a different
// orientation prevents aligned cell edges in grazing views of the gas.
vec3 nebula_reflect_axis(vec3 p) {
    return p-dot(p,vec3(2.0/3.0));
}

// x and y carry emitting and absorbing density. z is the excitation of the
// gas and w is a fine filament mask. All distances here are model units.
vec4 cosmic_nebula_field(vec3 q, int target, float visibility) {
    vec3 seed=vec3(float(target)*7.13+3.0,19.3,float(target)*3.71);
    // Nested domain distortion. A coarse eddy shears the smaller curl and
    // the fine grain, keeping thin ridges locked to the parent cloud.
    bool galaxy=target==4 || target==5;
    vec3 n=galaxy ? q : nebula_reflect_axis(q);
    float coarse=nebula_noise(n*3.9+seed);
    vec3 warp=q+q.zxy*q.yzx*0.36+(coarse-0.5)*vec3(0.17,-0.12,0.14);
    vec3 u=galaxy ? warp : nebula_reflect_axis(warp*vec3(1.0,-1.0,1.0));
    float middle=nebula_noise(u*10.7+seed.zxy);
    vec3 v=galaxy ? warp : nebula_reflect_axis(warp.yzx*vec3(-1.0,1.0,1.0));
    float gradient;
    float fine=nebula_noise(v*32.3+seed.yzx+(middle-0.5)*vec3(-1.8,2.1,1.75),gradient);
    float edge_light=clamp(0.5+0.57*gradient*visibility,0.0,1.0);
    float turbulence=galaxy ? 0.55*coarse+0.30*middle+0.15*fine-0.5 :
          0.49*coarse+0.30*middle+0.17*fine+0.04*edge_light-0.5;
    float r2=dot(q,q);
    float boundary=1.0-smoothstep(0.53,NEBULA_RADIUS_SQUARED,r2);
    if (target<4 || target==6 || target==10) {
        boundary*=1.0-smoothstep(0.22,0.96,r2+1.09*turbulence+0.21*warp.y);
    }
    // The turbulent edge depends only on the common noise. Skip the
    // target-specific field evaluation outside it, including the pillars.
    if (boundary<=0.0) return vec4(0.0);
    float drift=0.57*middle+0.33*fine+0.1*edge_light;
    float filaments=galaxy ? nebula_ridge((middle+0.29*fine-0.64)*11.5)
            : nebula_ridge((drift-0.54)*17.0)*(0.21+1.47*edge_light*edge_light);
    float gas,dust,ionization;

    if (galaxy) {
        // Stellar bulge and spiral density waves. Displaced dust lanes trace
        // the inside of each arm instead of filling all the inter-arm sky.
        float radius2=dot(q.xy,q.xy);
        float z=nebula_disc_height(q,target);
        float disc=exp(-z*z/(0.007+radius2*0.012)-radius2*2.5);
        // Winding phase from the second and third Cartesian harmonics.
        // The small central core keeps the spiral finite at its origin.
        vec2 a=q.xy*inversesqrt(radius2+0.0002);
        vec2 b=vec2(a.x*a.x-a.y*a.y,2.0*a.x*a.y);
        if (target==5) b=vec2(b.x*a.x-b.y*a.y,b.x*a.y+b.y*a.x);
        float phase=log(1.0+radius2*27.0)*(target==4 ? 6.5 : 4.7);
        phase+=turbulence*(target==4 ? 3.3 : 6.1);
        vec2 twist=vec2(cos(phase),sin(phase));
        float wave=dot(b,twist);
        float arms=smoothstep(-0.38,1.0,wave);
        float lane=dot(b,vec2(twist.x*0.54-twist.y*0.84,twist.y*0.54+twist.x*0.84));
        float bulge=exp(-radius2*(target==4 ? 27.0 : 66.0)-z*z*42.0);
        float knots=smoothstep(0.56,0.91,0.44*middle+0.56*fine);
        gas=disc*(0.42+arms*(1.48+knots*19.0+filaments*1.9))+bulge*(2.6+5.0*bulge);
        // A thin displaced dust sheet occludes the inner, older stars.
        float sheet=exp(-120.0*(z-0.065)*(z-0.065)-radius2*1.4);
        float dust_band=sheet*smoothstep(0.014,0.14,radius2);
        dust=dust_band*smoothstep(0.22,1.0,lane)*(0.59+middle*middle*20.0);
        float old_stars=exp(-radius2*(target==4 ? 4.3 : 16.0));
        ionization=old_stars*(1.0-0.76*knots*arms);
        filaments=0.45*filaments+knots*arms;
    } else if (target==9 || target==11) {
        // Helix has a corrugated, tilted equator surrounding an ionized
        // cavity. Bubble has a nearly spherical wind front and denser cap.
        float radius=sqrt(r2);
        float shell=radius-0.65+turbulence*(target==9 ? 0.14 : 0.081);
        shell+=target==9 ? 0.12*q.z*q.y-0.073*q.y*q.y : 0.056*q.x*q.y;
        float rim=nebula_ridge(shell*(target==9 ? 12.0 : 21.0));
        float equator=nebula_ridge((q.z+0.38*q.y)*4.1);
        float interior=exp(-r2*4.8);
        if (target==9) {
            float halo=nebula_ridge((shell-0.15)*23.0);
            // Radially aligned knots remain tied to the shell through an orbit.
            float knots=nebula_noise(q*(28.0/max(0.25,radius))+seed);
            gas=(rim*(0.023+equator*3.6)+halo*(0.12+equator*0.40))*(0.57+fine+filaments)*knots*knots*3.9+0.19*interior;
            ionization=1.0-smoothstep(-0.195,0.031,shell);
        } else {
            float cap=smoothstep(0.12,0.56,q.y-0.43*q.x+turbulence);
            gas=rim*(0.13+middle*middle*0.7+cap*(1.4+filaments))+0.035*interior;
            gas+=(cap+0.068)*max(0.0,0.23+4.1*turbulence);
            ionization=1.0-smoothstep(-0.025,0.094,shell);
        }
        dust=rim*smoothstep(0.60,0.78,middle)*0.85;
    } else if (target==7 || target==8) {
        // Two shocks at different depths. A crescent of swept gas in the
        // Veil gives way to a web around the inner Crab synchrotron glow.
        float radius=length(q*vec3(1.0,0.91,1.12));
        float shock=radius-0.69+turbulence*0.35;
        float rim=nebula_ridge(shock*17.0);
        float strands=nebula_ridge((shock+0.10)*25.0);
        float arc=target==7 ? smoothstep(-0.2,0.48,q.x+q.z*0.83+0.44*q.y+0.42*turbulence) : 1.0;
        gas=(rim+0.63*strands)*arc*(0.05+filaments*2.3+fine*0.29);
        if (target==8) gas+=exp(-r2*6.3)*(0.33+filaments*0.91);
        dust=rim*smoothstep(0.04,0.26,turbulence);
        ionization=target==7 ? smoothstep(-0.035,0.056,shock) : exp(-r2*4.9);
    } else {
        // Fragmented ionization fronts around an embedded young cluster.
        float mist=exp(-r2*2.25);
        float cloud=smoothstep(-0.14,0.24,turbulence);
        float front=nebula_ridge((turbulence+0.016)*21.0);
        gas=mist*(0.012+cloud*cloud*(0.81+filaments*2.7)+0.69*front*filaments);
        dust=mist*smoothstep(0.03,0.21,turbulence)*3.3;
        vec3 source=q-vec3(-0.17,0.11,0.10);
        ionization=exp(-dot(source,source)*5.2);
        if (target==3) {
            // Three tilted, tapering columns and bright evaporating rims.
            float pillars=0.0;
            for (int column=0; column<3; ++column) {
                float offset=float(column-1);
                float x=offset*0.24+(0.24+offset*0.055)*q.y;
                x+=0.088*(coarse-0.5)+0.034*(middle-0.5);
                vec2 section=(q.xz-vec2(x,offset*0.17))/vec2(0.094+0.026*offset,0.20);
                float tip=max(q.y-0.28-offset*0.14+0.10*turbulence,0.0)*8.0;
                float radius=sqrt(dot(section,section)+tip*tip)+1.1*turbulence+0.43*q.y;
                pillars+=1.0-smoothstep(0.77,1.16,radius);
                gas+=nebula_ridge((radius-1.09)*7.4)*smoothstep(-0.64,0.26,q.y)*2.0;
            }
            gas=(gas*0.36+mist*(0.21+cloud*1.02)*smoothstep(-0.28,0.18,-q.z))*(1.0-clamp(pillars,0.0,1.0));
            dust=dust*0.24+pillars*(21.0+6.0*coarse);
            ionization=smoothstep(-0.44,0.47,q.y+0.19*q.x+turbulence);
        } else if (target==10) {
            // The Horsehead is a dark, hooked condensation in front of a
            // glowing hydrogen curtain. Both have independent depth.
            float x=q.x+q.y*0.24+turbulence*0.10;
            float base=max(-q.y,0.0);
            vec3 neck=vec3(x*(4.8-base*3.4),max(0.0,q.y-0.27)*6.0,q.z*4.2);
            vec3 head=(q-vec3(-0.23,0.25,0.01))*vec3(3.7,9.6,6.3);
            head.y-=q.x*2.7;
            float bank=(q.y+0.64+0.23*q.x+0.23*q.z)*6.0;
            float edge=min(bank,min(length(neck),length(head)))+turbulence*0.95;
            float pillar=1.0-smoothstep(0.77,1.01,edge);
            float curtain=nebula_ridge((q.z+0.37+0.17*q.y)*3.2);
            gas=(gas*0.32+curtain*(0.38+1.60*cloud))*(1.0-pillar);
            gas+=nebula_ridge((edge-1.04)*9.0)*smoothstep(-0.43,0.23,q.y);
            dust+=pillar*18.0;
            ionization=smoothstep(0.02,0.80,q.y+turbulence);
        } else if (target==6) {
            float radius=sqrt(r2)+turbulence*0.38;
            // Rosette's central stars have cleared an expanding cavity.
            float ring=nebula_ridge((radius-0.65)*7.8);
            gas=gas*(0.03+4.9*ring)*(0.36+0.64*nebula_ridge(q.z*2.3));
            dust*=1.0-smoothstep(0.47,0.66,radius);
            ionization=1.0-smoothstep(0.29,0.63,radius);
        } else {
            // Orion's offset cavity, Lagoon's cleft and the Carina ridges.
            float ridge=target==0 ? q.y+0.57*abs(q.x)+0.09 :
                        target==1 ? q.x-0.35*q.y+0.12*sin(q.y*6.0) :
                                    q.y-0.27*q.x+0.15*sin(q.x*5.0);
            float lane=ridge+0.47*turbulence+0.11*q.z;
            gas+=mist*nebula_ridge((lane+0.11)*18.0)*(0.18+4.5*middle);
            gas+=mist*front*nebula_ridge((lane+0.18)*4.8)*2.0;
            dust+=nebula_ridge(lane*13.0)*smoothstep(-0.4,0.12,q.z)*mist*8.0;
            if (target==2) ionization=smoothstep(-0.1,0.42,lane);
            if (target==0) gas+=1.5*ionization*ionization*ionization;
        }
    }
    return vec4(gas*boundary,dust*boundary,ionization,filaments);
}

// Resolve embedded point sources analytically across the ray. Sampling the
// core with the density step size instead would make small lights pop as the
// camera turns. Each centre stays inside the middle of its 1/7-wide cell:
// even the longest possible step in scaled space (2/24) sees its own centre.
// The assigned depth fraction also attenuates each source by foreground dust.
const float STAR_WING_BOUND=24.0;
vec3 nebula_stars(vec3 q, vec3 extent, vec3 ray, float step_size, float depth,
                  float angular_pixel, vec3 extinction, int target) {
    vec3 grid=q*7.0;
    vec4 random=nebula_random(nebula_cell(grid)+uint(target)*733u);
    if (random.w<0.60) return vec3(0.0);
    vec3 offset=0.34+0.32*random.xyz-fract(grid);
    vec3 displacement=offset*(extent/7.0);
    float along=dot(displacement,ray);
    if (along < -0.5*step_size || along >= 0.5*step_size) return vec3(0.0);
    vec3 separation=displacement-ray*along;
    float distance2=dot(separation,separation);
    float intensity=(random.w-0.60)*2.5;
    intensity*=intensity;
    float width=0.0009+0.00285*intensity;
    float range=depth+along;
    if (range<=0.0) return vec3(0.0);
    // The core is unresolved. Limit the angular size in close flybys
    // so nearby stars never expand into discs filling the field.
    width=min(width,0.00172*range);
    float pixel=range*angular_pixel;
    float width2=width*width+pixel*pixel*0.35;
    if (distance2>width2*STAR_WING_BOUND) return vec3(0.0);
    vec3 source=q+offset/7.0;
    float envelope=1.0-smoothstep(0.29,0.78,dot(source,source));
    if (target==4 || target==5) {
        float z=nebula_disc_height(source,target);
        envelope*=exp(-z*z*68.0);
    }
    float norm=distance2/width2;
    // Narrow Gaussian core and soft Moffat wings. Fade the very faint
    // tails before the source search bound, retaining the subpixel flux.
    float wing=1.0/(1.0+norm*0.20);
    float core=exp(-norm*1.55)*2.80+0.11*wing*wing;
    core*=width*width/width2;
    core*=1.0-smoothstep(12.0,STAR_WING_BOUND,norm);
    vec3 transmission=exp(-extinction*(along+0.5*step_size));
    float amber=smoothstep(0.65,1.0,fract(random.x*7.0));
    vec3 tint=mix(vec3(4.6,4.85,6.4),vec3(6.8,3.9,1.65),amber);
    return tint*(core*envelope*transmission*intensity*intensity);
}

vec3 cosmic_nebula_palette(int target, vec2 uv) {
    if (!deep_sky_mapped) return vec3(0.026,0.026,0.032);
    vec4 rect=DEEP_SKY_ATLAS_RECT[target];
    float credit_top=(DEEP_SKY_CREDIT_RECT[target].y-rect.y)/rect.w;
    uv.y*=max(0.1,credit_top-0.04);
    // Broad colour swatches exclude both stellar point sources and all credit
    // lettering. Palette samples never depend on camera or model depth.
    vec3 value=textureLod(deep_sky_map,rect.xy+uv*rect.zw,5.0).rgb;
    vec3 linear=value*(value*(value*0.305306011+0.682171111)+0.012522878);
    float luminance=dot(linear,vec3(0.2126,0.7152,0.0722));
    return linear/(0.025+luminance)*0.16;
}

// Enhance contrast in the published display colours. Subtracting each
// channel independently can turn a white star on red gas into a cyan dot.
vec3 nebula_detail(vec3 rgb, vec3 local, vec3 wing, bool disc) {
    const vec3 luma=vec3(0.2126,0.7152,0.0722);
    float brightness=dot(rgb,luma);
    if (disc) {
        // The observed fields cover only part of each galaxy. Retain
        // positive stellar residuals without adding a second bulge. Share
        // light with the next mip level as a core moves between pixels.
        float core=max(0.0,dot(mix(rgb,wing,0.38)-local,luma));
        return min(vec3(1.0),rgb*(4.0*core/max(brightness,0.08)));
    }
    float contrast=clamp(0.46*dot(rgb-local,luma),-0.05,0.10);
    return min(vec3(1.0),rgb*(1.0+contrast/max(brightness,0.15)));
}

vec3 nebula_front_sample(vec2 coord, float lod, vec3 local, bool disc) {
    vec3 rgb=textureLod(deep_sky_map,coord,lod).rgb;
    vec3 wing=disc ? textureLod(deep_sky_map,coord,min(4.0,lod+1.0)).rgb : rgb;
    rgb=nebula_detail(rgb,local,wing,disc);
    return rgb*(rgb*(rgb*0.305306011+0.682171111)+0.012522878);
}

// Apply the column's E/(1+E) shoulder to the isolated stellar contribution
// E=scale*linear/(1-0.84*linear) before integrating its clipped core.
vec3 disc_highlight(vec3 linear, float scale) {
    return linear*scale/(1.0+(scale-0.84)*linear);
}

// Keep the observed filaments on a curved ionization front within the
// volume. Its depth is illustrative. Resolve the intersection analytically:
// repeating the same star in every depth sample makes streaks on a dolly.
// The two spiral fields follow their own tilted stellar discs.
vec3 nebula_front(vec3 closest, vec3 direction, float eye_depth, float pixel,
                  vec3 ray, vec3 extent, int target, vec4 rect, vec2 size, out float offset) {
    offset=0.0;
    float visibility=smoothstep(0.10,0.67,abs(direction.z));
    if (visibility==0.0) return vec3(0.0);
    bool disc=target==4 || target==5;
    // z = dot(slope,xy) + curvature*(0.32-r^2). Always solve from +z to
    // select the same physical surface when seen through the rear dust.
    vec2 slope=disc ? nebula_disc_slope(target) : vec2(-0.15,0.12);
    float curvature=disc ? 0.0 : 0.42;
    vec3 d=direction*(-sign(direction.z));
    float a=curvature*dot(d.xy,d.xy);
    float b=d.z+dot(2.0*curvature*closest.xy-slope,d.xy);
    float c=closest.z-dot(slope,closest.xy)+curvature*(dot(closest.xy,closest.xy)-0.32);
    float discriminant=b*b-4.0*a*c;
    if (discriminant<=0.04) return vec3(0.0);
    float incidence=sqrt(discriminant);
    if (incidence-b<=0.01) return vec3(0.0);
    offset=-sign(direction.z)*2.0*c/(incidence-b);
    vec3 hit=closest+direction*offset;
    float r2=dot(hit,hit);
    if (r2>=NEBULA_RADIUS_SQUARED) return vec3(0.0);
    // Taper into the surrounding star field along wispy, broken edges.
    // Both noise bands are fixed in the cloud as the observer travels.
    vec3 seed=vec3(float(target)*3.2,0.0,float(target)*5.7);
    float eddy=nebula_noise(hit*4.8+seed);
    float lace=nebula_noise(hit.zxy*17.0+eddy*2.7+seed);
    float wisps=0.66*(eddy-0.42)+0.29*(lace-0.45)
               +0.15*(nebula_noise(hit*62.0+lace*3.1+seed)-0.45);
    visibility*=smoothstep(0.20,0.60,incidence)
              *(1.0-smoothstep(0.06,0.84,r2+wisps*smoothstep(0.02,0.40,r2)))
              *(1.0-smoothstep(0.39,NEBULA_RADIUS_SQUARED,r2));
    if (visibility<=0.0) return vec3(0.0);
    // Leave room for both trilinear taps. The Helix and Bubble shells
    // are smaller and lower in their source fields than the other fronts.
    float footprint=max(1.0,pixel*(eye_depth+offset)*size.y*0.50/incidence);
    float lod=min(log2(footprint),4.0);
    vec2 inset=min(vec2(0.49),24.0/size); // 1.5 texels at the coarsest level (4)
    // Fit the whole front into the usable region. Clamping a sampling
    // coordinate to a bright border texel paints it across a long streak.
    vec2 fit=vec2(0.515,-0.50);
    if (disc) {
        // The caption takes up a large fraction of the narrow M31 crop.
        // Keep the remaining stellar cores round in model space.
        vec2 visible=size*(1.0-2.0*inset);
        fit.x=0.50*min(1.0,extent.x*visible.y/visible.x);
    }
    vec2 uv=vec2(0.5,0.475)+hit.xy*fit;
    if (target==9) uv=vec2(0.50,0.56)+hit.xy*vec2(0.41,-0.44);
    if (target==11) uv=vec2(0.56,0.60)+hit.xy*vec2(0.41,-0.44);
    vec2 coord=rect.xy+mix(inset,1.0-inset,uv)*rect.zw;
    vec3 local=textureLod(deep_sky_map,coord,clamp(lod+1.4,3.0,4.0)).rgb;
    vec3 linear=nebula_front_sample(coord,lod,local,disc);
    // Mips filter the photograph before local contrast and clipping, so a
    // resolved star seen obliquely can still jump between adjacent pixels.
    // Only integrate bright cores along the foreshortened disc direction.
    float bright=max(linear.r,max(linear.g,linear.b));
    if (disc && bright>0.0002 && lod<2.0) {
        vec3 normal=normalize(vec3(-slope,1.0)/extent);
        float mu=dot(normal,ray);
        float blend=(1.0-smoothstep(0.32,0.70,abs(mu)))*smoothstep(0.0002,0.018,bright)
                    *(1.0-smoothstep(1.0,2.0,lod));
        if (blend>0.0) {
            vec3 along=normalize(ray-normal*mu);
            float span=pixel*(eye_depth+offset)/max(abs(mu),0.001);
            // Three-point Gauss-Legendre on a pixel, +/-sqrt(3/5)/2.
            // Keep the side taps and their mip wings within the atlas inset.
            vec2 delta=(along.xy/extent.xy)*fit*(0.38729833*span);
            delta=clamp(delta,-4.0/size,4.0/size)*rect.zw*(1.0-2.0*inset);
            vec3 lo=nebula_front_sample(coord-delta,lod,local,true);
            vec3 hi=nebula_front_sample(coord+delta,lod,local,true);
            float scale=2.3*visibility*visibility;
            vec3 sides=0.5*(disc_highlight(lo,scale)+disc_highlight(hi,scale));
            vec3 average=mix(disc_highlight(linear,scale),sides,(5.0/9.0)*blend);
            // Undo the shoulder before combining with the gas and dust.
            return average/(1.0-average);
        }
    }
    // The common shoulder acts on the entire integrated column, including
    // the near dust and embedded stars. Reserve headroom for the bright cores.
    return linear/(1.0-0.84*linear)*(2.3*visibility*visibility);
}

// Single scattering of the cluster light by interstellar dust.
// Approximate its finite extent by softening the forward lobe near the
// source. Distances and directions use the same model as the gas light.
const vec3 DUST_CROSS_SECTION=vec3(2.25,3.3,4.7);
vec3 nebula_reflection(float dust, float axial, float excitation) {
    // Light arrives along sample minus cluster, then leaves along -ray.
    float cosine=clamp(-axial*sqrt(18.0*excitation),-1.0,1.0);
    // Henyey-Greenstein, g = 0.52, relative to an isotropic source.
    float q=1.2704-1.04*cosine;
    float phase=0.7296*inversesqrt(q*q*q);
    // Estimate shielding over a short path in the local dust. Deep
    // columns can extinguish light without becoming bright emitters.
    vec3 shield=exp(-0.16*dust*DUST_CROSS_SECTION);
    return DUST_CROSS_SECTION*vec3(0.30,0.39,0.54)*(dust*shield*phase*excitation);
}

// A much thinner, dusty envelope surrounds the bright field. Project
// onto the closest points to two displaced cloud centres. They have
// independent parallax and fade as the eye enters the cloud. Evaluate
// this once per ray, without extending the denser 24-cell march.
vec3 nebula_envelope(vec3 closest, vec3 direction, float eye_depth, int target,
                     vec3 background) {
    float r2=dot(closest,closest);
    if (r2>=2.56 || eye_depth<=-1.6 || target==4 || target==5) return background;
    vec3 seed=vec3(13.3,1.8,27.1)*float(target+1);
    float depth=dot(direction,vec3(-0.15,0.21,0.48));
    vec3 near_point=closest+direction*depth;
    vec3 far_point=closest-direction*depth;
    float eddy=nebula_noise(near_point*3.1+seed);
    float knots=nebula_noise(near_point.yzx*13.0+seed+2.6*eddy);
    float fine=nebula_noise(near_point*51.0+seed+2.1*knots);
    float dust=smoothstep(0.24,0.78,0.47*eddy+0.32*knots+0.21*fine);
    float ridge=nebula_noise(far_point*5.7+seed.zxy);
    float billow=nebula_noise(far_point.yzx*23.0+seed+3.1*ridge);
    float veil=nebula_noise(far_point.zxy*81.0+seed+2.6*billow);
    float cloud=smoothstep(0.26,0.85,0.42*ridge+0.34*billow+0.24*veil);
    float column=exp2(-2.60*r2)*(1.0-smoothstep(1.0,2.56,r2));
    vec4 rect=DEEP_SKY_ATLAS_RECT[target];
    rect.w=DEEP_SKY_CREDIT_RECT[target].y-rect.y;
    vec2 uv=vec2(0.5)+vec2(0.22,-0.22)*far_point.xy;
    vec3 gas=textureLod(deep_sky_map,rect.xy+uv*rect.zw,2.7).rgb;
    float glow=column*smoothstep(-0.7,0.7,eye_depth-depth)*cloud*cloud;
    float opacity=column*smoothstep(-0.7,0.7,eye_depth+depth)*dust*dust;
    vec3 light=gas*gas*(glow*(cosmic_scientific!=0 ? 0.21 : 0.31));
    return (background+light)*exp(-opacity*DUST_CROSS_SECTION);
}

// Integrate a soft ellipsoidal volume with independent gas emission and dust
// extinction. Stable, ray-aligned steps need no frame-dependent jitter, so the
// wallpaper rests without grain flicker when the pointer stops moving.
vec3 nebula_march(vec3 origin, vec3 ray, int target, vec3 background, bool embedded_sources) {
    float ratio=clamp(DEEP_SKY_HALF_SIZE_LY[target].x/DEEP_SKY_HALF_SIZE_LY[target].y,0.12,6.0);
    vec3 extent=vec3(ratio,1.0,0.78);
    vec3 scaled_origin=origin/extent, scaled_ray=ray/extent;
    float length_scale=inversesqrt(dot(scaled_ray,scaled_ray));
    vec3 direction=scaled_ray*length_scale;
    // Closest-approach form avoids subtracting the squares of catalogue
    // distances when rendering a physically tiny nebula in the overview.
    float closest_t=-dot(scaled_origin,direction);
    vec3 closest=scaled_origin+direction*closest_t;
    bool resolved=embedded_sources && deep_sky_mapped;
    if (resolved) background=nebula_envelope(closest,direction,closest_t,target,background);
    float half_interval2=NEBULA_RADIUS_SQUARED-dot(closest,closest);
    if (half_interval2<=0.0) return background;
    float half_interval=sqrt(half_interval2);
    if (closest_t<=-half_interval) return background;
    bool disc=target==4 || target==5;
    vec3 warm=cosmic_nebula_palette(target,vec2(0.32,0.38));
    vec3 cool=cosmic_nebula_palette(target,vec2(0.65,0.58));
    vec3 middle=cosmic_nebula_palette(target,vec2(0.51,0.23));
    if (deep_sky_mapped) {
        // Observed broad-band colours mix with bounded emission/reflection
        // palettes to retain distinct gas phases after a complete 3D orbit.
        vec3 warm_phase=vec3(0.22,0.035,0.018), cool_phase=vec3(0.015,0.115,0.20);
        if (target==0 || target==6) warm_phase=vec3(0.27,0.023,0.074);
        if (target==1 || target==10) warm_phase=vec3(0.30,0.02,0.026);
        if (target==2 || target==3) warm_phase=vec3(0.31,0.11,0.012);
        if (target==8) warm_phase=vec3(0.34,0.042,0.012);
        if (target==9 || target==11) cool_phase=vec3(0.012,0.16,0.21);
        if (disc) warm_phase=vec3(0.21,0.155,0.095);
        warm=mix(warm_phase,warm,disc ? 0.28 : 0.52);
        cool=mix(cool_phase,cool,disc ? 0.28 : 0.47);
    }
    // Exciting stars within the volume carve bright faces into the gas.
    // Distances are measured in the local field, not in the image plane.
    vec3 light_centre=vec3(-0.17,0.11,0.10);
    if (target==3) light_centre=vec3(-0.11,0.34,0.12);
    if (target==10) light_centre=vec3(-0.12,0.23,-0.31);
    if (target==7 || target==8 || target==9 || target==11)
        light_centre=vec3(-0.27,0.42,0.21);
    // Expand 1 + 18 * |from_light + offset * direction|^2 once per ray,
    // leaving just a quadratic per sample for softened inverse-square light.
    vec3 from_light=closest-light_centre;
    float axial=dot(from_light,direction);
    vec2 falloff=vec2(1.0+18.0*dot(from_light,from_light),36.0*axial);
    // Normally centre the sampling lattice at closest approach, including
    // grazing chords. Moving the first sample with the sphere's edge would
    // sweep rings through thin shock fronts as the camera turns.
    const int max_samples=24;
    const float cells_per_radius=float(max_samples)*0.5;
    const float stride=1.0/cells_per_radius;
    const float cluster_frequency=77.0;
    vec3 transmission=vec3(1.0);
    vec3 emission=vec3(0.0);
    // Convert the 50-degree camera to a model-space pixel footprint once.
    float angular_pixel=0.932615316/max(resolution.y,1.0);
    if (motion_pass==1) angular_pixel*=motion_rect.w/motion_grid.y;
    float front_offset=0.0, colour_lod=0.0, cluster_blur=0.0;
    vec3 front=vec3(0.0);
    vec4 colour_rect=vec4(0.0);
    vec2 density=vec2(1.0);
    if (resolved) {
        // Keep the baked credit outside both the emitting surface and the
        // diffuse material. The native credit pass still uses its full rect.
        colour_rect=DEEP_SKY_ATLAS_RECT[target];
        colour_rect.w=DEEP_SKY_CREDIT_RECT[target].y-colour_rect.y;
        vec2 size=colour_rect.zw*vec2(textureSize(deep_sky_map,0));
        float pixel=angular_pixel*length_scale;
        front=nebula_front(closest,direction,closest_t,pixel,ray,extent,target,colour_rect,size,front_offset);
        colour_lod=clamp(log2(max(1.0,pixel*closest_t*size.y*0.5)),0.0,3.0);
        if (disc) {
            // Grazing cells can span twenty knots along the long axis.
            // Filter only the diffuse material over part of that length.
            // Point sources and the thin photographed front keep their
            // own footprints, independent of the volume step.
            cluster_blur=smoothstep(7.5,15.0,cluster_frequency*stride*length_scale);
            float texels=length(size*direction.xy)*(0.43*stride);
            colour_lod=max(colour_lod,2.4*cluster_blur*smoothstep(3.0,14.0,texels));
        }
        // A 12-texel guard keeps the diffuse taps clear at level 3 on
        // downsampled atlases too. Inset the rect just once per ray.
        vec2 guard=min(vec2(0.49),12.0/size)*colour_rect.zw;
        colour_rect.xy+=guard;
        colour_rect.zw-=2.0*guard;
        // The observed colours already include extinction and scattered
        // light. Restore the full model towards a grazing line of sight.
        if (!disc) {
            float observed=smoothstep(0.15,0.77,abs(direction.z));
            density.x=mix(0.42,cosmic_scientific!=0 ? 0.048 : 0.092,observed);
            density.y=1.0-observed*((target==3 || target==10) ? 0.98 : 0.80);
        }
    }
    // Partition a finite thickness between adjacent cells continuously.
    // Foreground dust, gas and stars retain their own paths and parallax.
    float entered=smoothstep(-0.11,0.11,-closest_t-front_offset);
    // Round to cell midpoints for gas. A filtered star can reach past
    // that sphere, but its centre is inside sqrt(0.78). Bound the
    // displacement from sample to centre two ways. In scaled space the
    // depth is at most half a step and the halo grows by at most the
    // inverse shortest axis. Before scaling, depth and halo are orthogonal.
    // Either bound can exclude the outer cells without losing a source.
    float limit=half_interval*cells_per_radius;
    float far_pixel=(closest_t+half_interval+stride)*length_scale*angular_pixel;
    float halo2=STAR_WING_BOUND*(0.00375*0.00375+0.35*far_pixel*far_pixel);
    float shortest=min(extent.x,extent.z);
    // A slope change spans roughly 0.4 of a fine noise cell. Fade its
    // contrast before it shrinks below a pixel, including the motion grid.
    float slope_scale=angular_pixel*length_scale*84.0/shortest;
    float margin=sqrt(NEBULA_RADIUS_SQUARED)-sqrt(0.78);
    float gap=(margin-0.5*stride)*shortest;
    float half_depth=0.5*stride*length_scale;
    float space=margin*shortest;
    bool wide=embedded_sources && deep_sky_mapped && halo2>=gap*gap
           && halo2+half_depth*half_depth>=space*space;

    // Inside a galaxy the closest point shifts by several cells across
    // the frame, sweeping concentric bands through nearby dust. Anchor
    // the depth lattice to the eye here and ease back outside the disc.
    // The bounded half-angle correction flattens the first few samples
    // towards a plane without the divergent secant of a grazing ray.
    float shift=0.0;
    if (resolved && disc) {
        float radius=length(scaled_origin);
        float cosine=clamp(closest_t/max(radius,0.001),0.0,1.0);
        float curve=0.25*(1.0-cosine)/(1.0+cosine);
        shift=(radius-closest_t+curve)*(1.0-smoothstep(0.95,1.5,radius));
    } else if (resolved && !disc) {
        // Deterministic ray-indexed Interleaved Gradient Noise micro-offset
        // breaks up concentric depth slices inside diffuse emission nebulae
        // identically across direct draws, 1:1 motion passes and monitor offsets.
        vec2 sample_px=(ray.xy/max(abs(ray.z),0.1))/max(angular_pixel,1e-5);
        float ign=fract(52.9829189*fract(dot(sample_px,vec2(0.06711056,0.00583715))));
        shift=(ign-0.5)*0.24*stride;
    }
    // Move both bounds with the phase. Even a diameter touches at most
    // 24 cells (2*sqrt(0.90)*12 < 23 plus a partial first cell).
    float advance=shift*cells_per_radius;
    float first=wide ? -ceil(limit+advance) : -floor(limit+advance+0.5);
    limit=wide ? ceil(limit-advance) : floor(limit-advance+0.5);
    if (closest_t<half_interval) first=floor((-closest_t-shift)*cells_per_radius);
    for (int sample_index=0; sample_index<max_samples; ++sample_index) {
        float cell=first+float(sample_index);
        if (cell>=limit) break;
        float end=(cell+1.0)*stride+shift;
        // When inside the gas, integrate only the visible part of the
        // nearest cell. Cells beyond the sphere fade continuously to zero.
        float span=clamp(end+closest_t,0.0,stride);
        float offset=end-0.5*span;
        float step_size=span*length_scale;
        vec3 q=closest+direction*offset;
        float slope_visibility=resolved ? 1.0-smoothstep(0.38,1.12,(closest_t+offset)*slope_scale) : 0.0;
        vec4 field=cosmic_nebula_field(q,target,slope_visibility);
        field.xy*=density;
        // Neutral absorption by the gas plus stronger blue extinction
        // by the dust. These broad-band coefficients are display estimates.
        vec3 extinction=field.x*1.6+field.y*DUST_CROSS_SECTION;
        // Evaluate the star kernel at one site, even in hollow cells.
        // A zero extinction then leaves only the foreground attenuation.
        vec3 light=vec3(0.0);
        if (resolved) {
            float depth=(closest_t+offset)*length_scale;
            light=nebula_stars(q,extent,ray,step_size,depth,angular_pixel,extinction,target);
            float portion=smoothstep(-0.11,0.11,end-front_offset);
            light+=front*(portion-entered);
            entered=portion;
        }
        if (field.x==0.0 && field.y==0.0) {
            emission+=transmission*light;
            continue;
        }
        vec3 through=exp(-extinction*step_size);
        vec3 tint=mix(warm,cool,smoothstep(0.15,0.82,field.z));
        tint=mix(tint,middle,field.w*0.23);
        // Diffuse light from the young cluster also reaches a thin
        // dust lane without any glowing gas in that cell.
        vec3 reflection=vec3(0.0);
        vec3 illumination=vec3(1.07)+field.z*vec3(1.35,2.00,2.95);
        if (disc) {
            tint=mix(cool,warm,smoothstep(0.04,0.55,field.z));
            illumination=mix(vec3(2.1,2.0,2.3),vec3(6.6,5.4,4.2),field.z*field.z);
            if (deep_sky_mapped) tint+=vec3(0.15,0.013,0.042)*smoothstep(0.34,1.0,field.w);
            if (resolved) {
                // Compact stellar populations in a smooth central bulge.
                // Recover the mean before the knots shrink below a pixel.
                vec3 physical=q*extent;
                float radius2=dot(physical,physical);
                float clusters=nebula_noise(physical*cluster_frequency);
                float visibility=1.0-smoothstep(0.35,1.0,angular_pixel*length_scale*(closest_t+offset)*cluster_frequency);
                visibility*=1.0-0.76*cluster_blur;
                illumination*=mix(1.0,0.49+clusters*clusters*1.83,visibility);
                illumination+=vec3(72.0,61.0,48.0)*exp2(-radius2*330.0);
            }
        } else {
            float excitation=1.0/(falloff.x+offset*(falloff.y+18.0*offset));
            if (deep_sky_mapped && field.y>0.0)
                reflection=nebula_reflection(field.y,axial+offset,excitation);
            illumination*=vec3(0.58,0.63,0.73)+excitation*vec3(3.7,3.9,4.5);
        }
        if (resolved) {
            // Uneven excitation through the depth of the gas. Twist the
            // colour field with depth so side views retain the fine
            // structure of the original field without extruded streaks.
            vec2 uv=vec2(0.5)+vec2(0.43,-0.43)*
                (q.xy+0.38*q.z*(vec2(0.53,0.31)+vec2(-q.y,q.x)));
            vec3 material=textureLod(deep_sky_map,colour_rect.xy+uv*colour_rect.zw,colour_lod).rgb;
            // The same photographed gas informs both broad colour and
            // local emission. Avoid applying its saturation twice.
            if (!disc) {
                float luminance=dot(tint,vec3(0.2126,0.7152,0.0722));
                tint=mix(tint,vec3(luminance),0.38);
            }
            illumination*=disc ? vec3(0.14)+material*material*5.2 : vec3(0.10)+material*material*5.6;
        }
        // Bound filament contrast while retaining a smooth background glow.
        illumination*=0.49+field.w*(disc ? 0.96 : 1.86);
        // Integrate uniform emission within the cell with the same
        // wavelength-dependent extinction as the sources behind it.
        vec3 source=tint*illumination*(6.1*field.x)+reflection;
        light+=source*((1.0-through)/max(extinction,vec3(0.0001)));
        emission+=transmission*light;
        transmission*=through;
        // Red is the least absorbed channel. A percent of residual
        // linear light is still conspicuous against a dark silhouette.
        // Stop below one 8-bit display step for a unit background
        // (pow(1.0/255.0,2.2) is about 5e-6).
        if (transmission.r < 0.000002) break;
    }
    // A soft shoulder protects bright star cores before the shared display transfer.
    return emission/(1.0+emission)+background*transmission;
}

vec3 cosmic_nebula_integrate(vec3 origin, vec3 ray, int target, vec3 background) {
    // The angular field bounds are rectangular, but the emitting volume is
    // not. Misses must preserve the full surrounding catalogue brightness.
    return nebula_march(origin,ray,target,background,false);
}

// The local camera sees a wide field around the target. Turn the distant
// stars with its orbit, using the same east/north frame as the field. This
// is a backdrop, not a prediction of the sky from another solar system.
vec3 nebula_sky(vec3 ray, int target, vec3 background) {
    if (!bool(sky_enabled)) return background*0.15;
    mat3 field=mat3(DEEP_SKY_RIGHT[target],DEEP_SKY_UP[target],
                    -normalize(DEEP_SKY_POSITION_LY[target]));
    vec3 q=field*ray;
    // Differentiate the off-axis 50-degree perspective ray. Its
    // angular footprint shrinks toward the corners of a wide view.
    // A constant centre-screen mip erases stars as they rotate outwards.
    float pitch=-dot(ray,nebula_orbit[2])*0.932615316/max(resolution.y,1.0);
    vec2 step_px=motion_pass==1 ? motion_rect.zw/motion_grid : vec2(1.0);
    vec3 dx=field*(nebula_orbit[0]-ray*dot(ray,nebula_orbit[0]));
    vec3 dy=field*(nebula_orbit[1]-ray*dot(ray,nebula_orbit[1]));
    vec2 du=cosmic_gradient(q,dx)*(step_px.x*pitch);
    vec2 dv=cosmic_gradient(q,dy)*(step_px.y*pitch);
    float pole=0.5*pitch*max(step_px.x,step_px.y);
    if (dot(q.xz,q.xz)<pole*pole) du.x=0.5;
    vec2 uv=cosmic_uv(q);
    vec3 sky=cosmic_map_radiance(textureGrad(sky_map,uv,du,dv).rgb);
    vec2 size=vec2(textureSize(sky_map,0));
    float span=max(length(du*size),length(dv*size));
    vec3 diffuse=cosmic_map_radiance(textureLod(sky_map,uv,log2(max(8.0,span))).rgb);
    vec3 stars=sky*(vec3(0.31,0.45,0.73)+sky*4.7)+cosmic_star_wings(uv,diffuse,span);
    return vec3(0.00026,0.00042,0.00086)+stars/(1.0+0.55*stars);
}

// The credit is sampled once, in physical pixels, after motion filtering.
// Wrap only at word gaps measured from the bundled atlas. The original
// title and all credit lines keep their lettering and opaque backing.
vec4 cosmic_nebula_credit(vec2 pixel, vec2 size, int target) {
    // At most six 17-pixel lines, plus a 20px inset and a 24px penumbra.
    if (!deep_sky_mapped || pixel.y>146.0) return vec4(0.0);
    vec4 line=DEEP_SKY_CREDIT_LAYOUT[target];
    vec3 split=DEEP_SKY_CREDIT_SPLITS[target];
    // Even the longest credit fits at native size in 320x240. Very
    // short previews reserve a 14px line height to keep the galaxy clear.
    bool compact=size.y<240.0;
    float limit=compact ? 14.0/17.0 : 1.0;
    float available=max(1.0,(size.x-(compact ? 16.0 : 32.0))/limit);
    float half_width=max(split.y,line.y-split.y);
    int parts=line.y<=available ? 1 : half_width<=available ? 2 : 3;
    int tail=line.z==0.0 ? 0 : line.z<=available ? 1 : 2;
    vec4 edges=parts==1 ? vec4(0.0,line.y,line.y,line.y) :
               parts==2 ? vec4(0.0,split.y,line.y,line.y) :
                          vec4(0.0,split.x,split.z,line.y);
    vec3 spans=edges.yzw-edges.xyz;
    float width=max(max(line.x,spans.x),max(spans.y,spans.z));
    width=max(width,tail==2 ? max(line.w,line.z-line.w) : line.z);
    float height=17.0*float(1+parts+tail);
    float scale=clamp(min((size.x-12.0)/width,(size.y-12.0)/height),0.01,limit);
    float bottom=floor(clamp((size.y-height*scale)*0.5,0.0,compact ? 5.0 : 20.0));
    vec2 p=(pixel-vec2(floor((size.x-width*scale)*0.5),bottom))/scale;
    p.y=height-p.y;
    // Black directly under every pixel of ink, fading smoothly outwards
    // in display space. Keep the much shorter title's backdrop local.
    vec2 d=max(vec2(0.0,17.0)-p,p-vec2(width,height));
    vec2 title=max(-p,p-vec2(line.x,17.0));
    vec2 reach=(compact ? vec2(30.0,9.0) : vec2(60.0,24.0))/scale;
    vec2 edge=max(d,vec2(0.0))/reach;
    vec2 header=max(title,vec2(0.0))/reach;
    float fade=smoothstep(0.0,1.0,sqrt(min(dot(edge,edge),dot(header,header))));
    if (fade>=1.0) return vec4(0.0);
    float opacity=1.0-fade*fade;
    if (d.x>0.0 || p.y<0.0 || p.y>=height)
        return vec4(0.0,0.0,0.0,opacity*nebula_blend);
    int row=int(floor(p.y/17.0));
    vec2 source=vec2(6.0+p.x,8.0+mod(p.y,17.0));
    vec2 band=vec2(0.0,line.x);
    if (row>parts) {
        source.y+=34.0;
        band=vec2(row==parts+1 ? 0.0 : line.w,row==parts+tail ? line.z : line.w);
    } else if (row>0) {
        source.y+=17.0;
        band=row==1 ? edges.xy : row==2 ? edges.yz : edges.zw;
    }
    vec3 ink=vec3(0.0);
    if (p.x<band.y-band.x) {
        source.x+=band.x;
        vec2 uv=DEEP_SKY_CREDIT_RECT[target].xy+source*DEEP_SKY_CREDIT_TEXEL;
        vec3 encoded=textureLod(deep_sky_map,uv,0.0).rgb;
        ink=encoded*(encoded*(encoded*0.305306011+0.682171111)+0.012522878);
    }
    return vec4(ink*0.65,opacity)*nebula_blend;
}

vec3 cosmic_nebula_volume(vec2 screen, int target, vec3 background) {
    // An off-axis frustum keeps the plane through the target fixed. Features
    // in front and behind move in opposite directions as the eye travels.
    // Ease the baseline inside the cloud to limit near-camera crossings.
    float camera_z=max(nebula_distance,0.7);
    vec2 eye=nebula_observer*(min(0.44,0.088*camera_z)*smoothstep(0.0,1.84,camera_z));
    vec3 origin=nebula_orbit*vec3(eye,camera_z);
    vec3 ray=normalize(nebula_orbit*vec3(screen*0.932615316-eye/camera_z,-1.0));
    return nebula_march(origin,ray,target,nebula_sky(ray,target,background),true);
}

// Off-screen fields are rejected once per camera. A zero mask (also
// the default for external shader probes) visits the entire catalogue.
uniform int omitted_fields;

// Volume centres use heliocentric XYZ and observed projected field sizes.
// WCS fixes north; model depth is independent of source distance uncertainty.
vec3 cosmic_deep_sky(vec3 world, vec3 world_dx, vec3 world_dy, vec3 background) {
    vec3 q=cosmic_galactic(world), dx=cosmic_galactic(world_dx), dy=cosmic_galactic(world_dy);
    float footprint=max(max(length(dx),length(dy)),1e-10);
    vec3 color=background;
    ivec2 targets = cosmic_target_range(DEEP_SKY_COUNT);
    for (int i=targets.x; i<targets.y; ++i) {
        if ((omitted_fields & (1 << i)) != 0) continue;
        vec3 position=DEEP_SKY_POSITION_LY[i];
        float distance_ly=length(position);
        vec3 direction=position/distance_ly;
        float depth=dot(q,direction);
        if (depth <= 0.0) continue;
        vec2 tangent=vec2(dot(q,DEEP_SKY_RIGHT[i]),-dot(q,DEEP_SKY_UP[i]));
        vec2 extent=2.0*DEEP_SKY_HALF_SIZE_LY[i]/distance_ly;
        vec2 uv=0.5+tangent/(extent*depth);
        if (deep_sky_mapped && all(greaterThanEqual(uv,vec2(0.0))) && all(lessThanEqual(uv,vec2(1.0)))) {
            float units=DEEP_SKY_HALF_SIZE_LY[i].y;
            vec3 local_origin=vec3(0.0,0.0,distance_ly/units);
            vec3 local_ray=vec3(tangent.x,-tangent.y,-depth);
            color=cosmic_nebula_integrate(local_origin,local_ray,i,color);
        }
        // Observed fields can be subpixel in a wide view. A quiet screen-sized
        // locator makes the real position discoverable without enlarging gas.
        if (deep_sky_locator_radius >= 0.0 && (cosmic_focus_target == 0 || nebula_blend < 1.0)) {
            float pixels=length(q-direction)/footprint;
            float radius=max(deep_sky_locator_radius,5.5);
            float ring=1.0-smoothstep(0.65,1.65,abs(pixels-radius));
            // Cover the nearest pixel centres even between samples on a
            // warm dust lane. Keep the angular ring and hit radius unchanged.
            float centre=1.0-smoothstep(0.70,1.70,pixels);
            color+=vec3(0.025,0.12,0.18)*(ring*0.65+centre*0.48)*(1.0-nebula_blend);
        }
    }
    return color;
}
