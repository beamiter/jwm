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

uniform float nebula_blend;

// At high magnification the projected star kernels can become tens of
// pixels wide. Reconstruct a cubic B-spline from four bilinear samples,
// rounding off texel edges without moving or inventing any star.
vec3 cosmic_magnified_map(vec2 uv, vec2 size) {
    vec2 p=uv*size-0.5, cell=floor(p), f=p-cell, g=1.0-f;
    vec2 w0=g*g*g/6.0, w3=f*f*f/6.0;
    vec2 w1=2.0/3.0-f*f*(1.0-0.5*f);
    vec2 w2=2.0/3.0-g*g*(1.0-0.5*g);
    vec2 a=(cell-0.5+w1/(w0+w1))/size;
    vec2 b=(cell+1.5+w3/(w2+w3))/size;
    vec2 w=w2+w3;
    vec3 lo=mix(textureLod(sky_map,a,0.0).rgb,
                textureLod(sky_map,vec2(b.x,a.y),0.0).rgb,w.x);
    vec3 hi=mix(textureLod(sky_map,vec2(a.x,b.y),0.0).rgb,
                textureLod(sky_map,b,0.0).rgb,w.x);
    return mix(lo,hi,w.y);
}

vec3 cosmic_map_radiance(vec3 e) {
    return 0.50*e*(e*(e*0.305306011+0.682171111)+0.012522878);
}

// The observer is inside the disc, at x = -0.58 in schematic model units.
// Separate young, cooler arm populations and old, warmer central stars. The
// simple density and dust model is illustrative, not inferred 3D positions.
vec4 cosmic_galaxy_volume(vec3 q) {
    // Integrate a tilted, triaxial bulge along the closest approach to the
    // bar in its stretched metric. Smoothly reject the rear hemisphere.
    vec3 origin=vec3(-0.58*4.5,0.0,-0.58*6.0);
    vec3 dir=vec3(4.5*q.x-2.4*q.z,14.0*q.y,6.0*q.x+11.25*q.z);
    float t=max(0.0,-dot(origin,dir)/dot(dir,dir));
    vec3 closest=origin+t*dir;
    float core=exp2(-dot(closest,closest))*smoothstep(0.0,0.2,t);
    float disc=0.0, young=0.0, transmission=1.0;
    // Stratify more densely near the observer, where high-latitude rays
    // rapidly leave the galactic plane. Evaluate the four-arm harmonic in
    // Cartesian coordinates so there is no longitude seam or atan(0,0).
    for (int i=0; i<5; ++i) {
        float s=float(i)+0.5;
        vec3 p=vec3(-0.58,0.0,0.0)+q*(s*(0.116+s*0.042));
        float r2=dot(p.xz,p.xz);
        float layer=exp2(-p.y*p.y*310.0-r2*3.8);
        vec2 second=vec2(p.x*p.x-p.z*p.z,2.0*p.x*p.z);
        vec2 fourth=vec2(second.x*second.x-second.y*second.y,2.0*second.x*second.y);
        float phase=4.2*log2(r2+0.025);
        float wave=dot(fourth,vec2(cos(phase),sin(phase)))/((r2+0.02)*(r2+0.02));
        float arm=0.5+0.5*wave;
        float density=transmission*layer*(0.116+s*0.084);
        disc+=density;
        young+=density*arm*arm;
        transmission*=1.0-0.3*layer*layer*(1.0-arm);
    }
    vec3 light=vec3(0.016,0.020,0.047)*disc+vec3(0.044,0.074,0.18)*young;
    light+=vec3(0.38,0.175,0.032)*core;
    return vec4(light,transmission);
}

// A coarser mip separates the diffuse catalogue light from compact peaks.
// The actual dark lanes attenuate model light. The constellation mask is
// applied afterwards, so a blue guide cannot become a bright star.
vec3 cosmic_galaxy_exposure(vec4 volume, vec2 uv, vec2 size, float pitch, vec3 rgb) {
    float lod=max(2.8,log2(max(1.0,pitch))+1.0);
    vec3 diffuse=cosmic_map_radiance(textureLod(sky_map,uv,lod).rgb);
    float zoom=1.0-smoothstep(0.18,0.42,pitch);
    if (zoom>0.0) rgb=mix(rgb,cosmic_magnified_map(uv,size),zoom);
    vec3 base=cosmic_map_radiance(rgb);
    float brightness=dot(base,vec3(0.28,0.58,0.14));
    float local=dot(diffuse,vec3(0.28,0.58,0.14));
    float clarity=brightness/(brightness+0.027);
    float window=smoothstep(0.0,0.012,local);
    float clear=0.006+2.16*clarity*window;
    vec3 stars=max(vec3(0.0),base-diffuse);
    float peak=smoothstep(0.0005,0.025,brightness-local);
    vec3 gas=volume.rgb*clear*mix(volume.a,1.0,clarity);
    vec3 tint=mix(vec3(0.64,1.3,2.75),vec3(1.68,1.95,2.38),clarity);
    vec3 color=base*tint+stars*peak*(3.85+1.45*zoom)+gas;
    return color/(1.0+0.8*color);
}

// Linear-light output. Each caller applies its own existing display transfer.
// Single atlas sample outside Milky Way mode. No per-star traversal.
vec3 cosmic_sky_background(vec3 world, vec3 world_dx, vec3 world_dy, bool mapped, bool observed) {
    vec3 q = cosmic_galactic(world);
    vec3 dx = cosmic_galactic(world_dx), dy = cosmic_galactic(world_dy);
    float footprint = max(length(dx),length(dy));
    vec3 color;
    bool galaxy=observed && nebula_blend<1.0;
    vec4 disc=vec4(0.0);
    if (galaxy) disc=cosmic_galaxy_volume(q);
    if (mapped) {
        vec2 uv = cosmic_uv(q);
        vec2 uv_dx = cosmic_gradient(q,dx), uv_dy = cosmic_gradient(q,dy);
        // A finite polar footprint selects a coarse mip instead of magnifying
        // the arbitrary longitude exactly on the pole. Constant polar texels
        // cannot flicker as the camera crosses through it.
        if (dot(q.xz,q.xz) < footprint*footprint*0.25) {
            uv_dx.x = 0.5; uv_dy.x = 0.5;
        }
        vec4 sample_value = textureGrad(sky_map,uv,uv_dx,uv_dy);
        vec3 sky=cosmic_map_radiance(sample_value.rgb);
        if (galaxy) {
            vec2 size=vec2(textureSize(sky_map,0));
            float pitch=max(length(uv_dx*size),length(uv_dy*size));
            vec3 layer=cosmic_galaxy_exposure(disc,uv,size,pitch,sample_value.rgb);
            sky=mix(layer,sky,nebula_blend);
        }
        color=vec3(0.00035,0.00055,0.0010)+sky;
        float figures = clamp(1.0-sample_value.a,0.0,1.0);
        if (observed) {
            // NASA's inverse-alpha stroke is an independent channel. Narrow
            // fields resolve actual stars instead of magnifying the guides.
            float fade = smoothstep(0.00010,0.00064,footprint)*(1.0-nebula_blend);
            if (!hide_figures && figures>0.01 && fade>0.0) {
                // The original strokes are about three atlas texels wide.
                // A soft inset on the native mask preserves fine, connected
                // lines without letting a magnified stroke hide its stars.
                vec2 texel = 1.18 / vec2(textureSize(sky_map,0));
                vec2 x = vec2(texel.x,0.0), y = vec2(0.0,texel.y);
                float border = max(max(textureLod(sky_map,uv-x,0.0).a,textureLod(sky_map,uv+x,0.0).a),
                                   max(textureLod(sky_map,uv-y,0.0).a,textureLod(sky_map,uv+y,0.0).a));
                float inset = 1.0-smoothstep(0.00095,0.0025,footprint);
                float core = mix(1.0,1.0-0.97*border,inset);
                color += vec3(0.016,0.052,0.091)*figures*figures*core*fade;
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

// Continuous model-space gas, dust and ionization. These are illustrative
// three-dimensional structures, not a recovered gas distribution. The source
// images only supply a colour palette; no photograph is extruded along an axis.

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
    v=(v^(v>>13u))*3266489917u;
    return vec4(v>>8u)/16777216.0;
}

float nebula_noise(vec3 p) {
    uint key=nebula_cell(p);
    vec3 t=fract(p);
    t=t*t*(3.0-2.0*t);
    vec4 corners=mix(nebula_random(key),nebula_random(key+NEBULA_STRIDE.z),t.z);
    vec2 row=mix(corners.xz,corners.yw,t.x);
    return mix(row.x,row.y,t.y);
}

float nebula_ridge(float x) {
    return exp(-x*x);
}

// x and y carry emitting and absorbing density. z is the excitation of the
// gas and w is a fine filament mask. All distances here are model units.
vec4 cosmic_nebula_field(vec3 q, int target) {
    vec3 seed=vec3(float(target)*7.13+3.0,19.3,float(target)*3.71);
    vec3 warp=q+0.09*sin(q.yzx*5.0+seed)+0.045*sin(q.zxy*9.0+seed.yzx);
    float coarse=nebula_noise(warp*3.9+seed);
    float middle=nebula_noise(warp*10.7+seed.zxy);
    float fine=nebula_noise(warp*30.3+seed.yzx);
    float turbulence=0.55*coarse+0.30*middle+0.15*fine-0.5;
    float filaments=nebula_ridge((middle+0.23*fine-0.61)*10.0);
    float r2=dot(q,q);
    float boundary=1.0-smoothstep(0.48,1.0,r2);
    float gas,dust,ionization;

    if (target==4 || target==5) {
        // Stellar bulge and spiral density waves. Displaced dust lanes trace
        // the inside of each arm instead of filling all the inter-arm sky.
        float radius=length(q.xy);
        float z=q.z-0.037*sin(q.x*4.0+q.y*2.0);
        float disc=exp(-z*z/(0.0045+radius*radius*0.011)-radius*radius*2.1);
        float angle=radius>1e-5 ? atan(q.y,q.x) : 0.0;
        float phase=angle*(target==4 ? 2.0 : 3.0)-log(1.0+radius*4.0)*10.8;
        phase+=turbulence*(target==4 ? 2.5 : 5.0);
        float arms=smoothstep(-0.45,1.0,cos(phase));
        float bulge=exp(-radius*radius*(target==4 ? 34.0 : 80.0)-z*z*70.0);
        float knots=smoothstep(0.02,0.24,turbulence);
        gas=disc*(0.18+arms*(0.86+knots*5.8+filaments*0.92))+bulge*(3.4+2.1*bulge);
        dust=disc*smoothstep(0.60,1.0,cos(phase-1.15))*middle*3.9;
        ionization=exp(-radius*radius*16.0);
    } else if (target==9 || target==11) {
        // Helix has a corrugated, tilted equator surrounding an ionized
        // cavity. Bubble has a nearly spherical wind front and denser cap.
        float radius=sqrt(r2);
        float shell=radius-0.65+turbulence*(target==9 ? 0.19 : 0.071);
        float rim=nebula_ridge(shell*(target==9 ? 12.0 : 29.0));
        float equator=nebula_ridge((q.z+0.28*q.y)*3.2);
        float interior=exp(-r2*4.8);
        if (target==9) {
            float halo=nebula_ridge((shell-0.15)*29.0);
            // Radially aligned knots remain tied to the shell through an orbit.
            float knots=nebula_noise(q*(22.0/max(0.25,radius))+seed);
            gas=(rim*(0.075+equator*2.4)+halo*0.4)*(0.16+fine+filaments)*knots*1.9+0.20*interior;
            ionization=1.0-smoothstep(-0.24,0.018,shell);
        } else {
            float cap=smoothstep(0.12,0.56,q.y-0.43*q.x+turbulence);
            gas=rim*(0.35+middle+cap*3.1)+0.12*interior+cap*max(0.0,0.33+3.9*turbulence);
            ionization=1.0-smoothstep(-0.01,0.11,shell);
        }
        dust=rim*smoothstep(0.60,0.78,middle)*0.85;
    } else if (target==7 || target==8) {
        // Two shocks at different depths. A crescent of swept gas in the
        // Veil gives way to a web around the inner Crab synchrotron glow.
        float radius=length(q*vec3(1.0,0.91,1.12));
        float shock=radius-0.69+turbulence*0.35;
        float rim=nebula_ridge(shock*20.0);
        float strands=nebula_ridge((shock+0.095)*33.0);
        float arc=target==7 ? smoothstep(-0.46,0.57,q.x+q.z*0.65+0.16*q.y) : 1.0;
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
                float x=offset*0.24+(0.32+offset*0.09)*q.y;
                x+=0.088*(coarse-0.5)+0.034*(middle-0.5);
                vec2 section=(q.xz-vec2(x,offset*0.17))/vec2(0.106+0.024*offset,0.23);
                float tip=max(q.y-0.25-offset*0.12+0.10*turbulence,0.0)*8.0;
                float radius=sqrt(dot(section,section)+tip*tip)+1.52*turbulence+0.65*q.y;
                pillars+=1.0-smoothstep(0.77,1.16,radius);
                gas+=nebula_ridge((radius-1.09)*7.4)*smoothstep(-0.64,0.26,q.y)*2.0;
            }
            gas=(gas+mist*(0.18+cloud*0.78))*(1.0-clamp(pillars,0.0,1.0));
            dust=dust*0.37+pillars*(18.0+6.0*coarse);
            ionization=smoothstep(-0.44,0.51,q.y+0.23*q.x+turbulence);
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
            gas=(gas*0.52+curtain*(0.37+1.35*cloud))*(1.0-pillar);
            gas+=nebula_ridge((edge-1.04)*9.0)*smoothstep(-0.43,0.23,q.y);
            dust+=pillar*12.0;
            ionization=smoothstep(0.02,0.80,q.y+turbulence);
        } else if (target==6) {
            float radius=sqrt(r2)+turbulence*0.38;
            // Rosette's central stars have cleared an expanding cavity.
            float ring=nebula_ridge((radius-0.65)*7.8);
            gas=gas*(0.08+3.6*ring)*(0.36+0.64*nebula_ridge(q.z*2.3));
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
            if (target==0) gas+=0.7*ionization*ionization;
        }
    }
    if (target<4 || target==6 || target==10) {
        boundary*=1.0-smoothstep(0.35,0.90,r2+0.86*turbulence+0.13*warp.y);
    }
    return vec4(gas*boundary,dust*boundary,ionization,filaments);
}

// Resolve embedded point sources analytically across the ray. Sampling the
// core with the density step size instead would make small lights pop as the
// camera turns. Each centre stays inside the middle of its 1/7-wide cell:
// even the longest possible step in scaled space (2/32) sees its own centre.
// The assigned depth fraction also attenuates each source by foreground dust.
float nebula_stars(vec3 q, vec3 extent, vec3 ray, float step_size, float pixel,
                   float extinction, int target) {
    vec3 grid=q*7.0;
    vec4 random=nebula_random(nebula_cell(grid)+uint(target)*733u);
    if (random.w<0.60) return 0.0;
    vec3 offset=0.28+0.44*random.xyz-fract(grid);
    vec3 displacement=offset*(extent/7.0);
    float along=dot(displacement,ray);
    if (along < -0.5*step_size || along >= 0.5*step_size) return 0.0;
    vec3 separation=displacement-ray*along;
    float distance2=dot(separation,separation);
    float intensity=(random.w-0.60)*2.5;
    intensity*=intensity;
    float width=0.0011+0.0032*intensity;
    float width2=width*width+pixel*pixel*0.35;
    if (distance2>width2*10.0) return 0.0;
    vec3 source=q+offset/7.0;
    float envelope=1.0-smoothstep(0.42,0.92,dot(source,source));
    if (target==4 || target==5) envelope*=exp(-source.z*source.z*68.0);
    float norm=distance2/width2;
    float core=exp(-norm)+0.086*exp(-norm*0.29);
    core*=width*width/width2;
    core*=1.0-smoothstep(6.0,10.0,norm);
    float transmission=exp(-extinction*(along+0.5*step_size));
    return core*envelope*transmission*intensity*intensity;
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

// Integrate a soft ellipsoidal volume with independent gas emission and dust
// extinction. Stable, ray-aligned steps need no frame-dependent jitter, so the
// wallpaper rests without grain flicker when the pointer stops moving.
vec3 nebula_march(vec3 origin, vec3 ray, int target, vec3 background, bool embedded_sources) {
    float ratio=clamp(DEEP_SKY_HALF_SIZE_LY[target].x/DEEP_SKY_HALF_SIZE_LY[target].y,0.12,6.0);
    vec3 extent=vec3(ratio,1.0,0.78);
    vec3 scaled_origin=origin/extent, scaled_ray=ray/extent;
    float speed2=dot(scaled_ray,scaled_ray);
    // Closest-approach form avoids subtracting the squares of catalogue
    // distances when rendering a physically tiny nebula in the overview.
    float closest_t=-dot(scaled_origin,scaled_ray)/speed2;
    vec3 closest=scaled_origin+scaled_ray*closest_t;
    float half_interval2=(1.0-dot(closest,closest))/speed2;
    if (half_interval2 <= 0.0) return background;
    float half_interval=sqrt(half_interval2);
    float near_t=max(0.0,closest_t-half_interval), far_t=closest_t+half_interval;
    if (far_t <= near_t) return background;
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
        if (target==9 || target==11) cool_phase=vec3(0.020,0.17,0.18);
        if (target==4 || target==5) warm_phase=vec3(0.20,0.14,0.075);
        warm=mix(warm_phase,warm,0.28);
        cool=mix(cool_phase,cool,0.28);
    }
    float step_size=(far_t-near_t)/32.0;
    float transmission=1.0;
    vec3 emission=vec3(0.0);
    // Convert the 50-degree camera to a model-space pixel footprint once.
    float angular_pixel=0.932615316/max(resolution.y,1.0);
    for (int sample_index=0; sample_index<32; ++sample_index) {
        float depth=near_t+(float(sample_index)+0.5)*step_size;
        vec3 q=closest+scaled_ray*(depth-closest_t);
        vec4 field=cosmic_nebula_field(q,target);
        float extinction=field.x*1.6+field.y*2.8;
        float opacity=1.0-exp(-extinction*step_size);
        vec3 tint=mix(warm,cool,smoothstep(0.15,0.82,field.z));
        tint=mix(tint,middle,field.w*0.23);
        // Blue light from embedded young stars scatters off the gas, while
        // colder foreground dust absorbs it independently of source colour.
        vec3 illumination=vec3(1.07)+field.z*vec3(1.35,2.00,2.95);
        if (target==4 || target==5) {
            tint=mix(cool,warm,smoothstep(0.04,0.55,field.z));
            illumination=mix(vec3(1.45,1.7,2.55),vec3(3.6,2.75,1.85),field.z);
        }
        // Bound filament contrast while retaining a smooth background glow.
        illumination*=0.64+field.w*((target==4 || target==5) ? 0.63 : 1.14);
        float albedo=field.x/max(extinction,0.0001);
        vec3 light=tint*illumination*albedo*5.7;
        emission+=transmission*opacity*light;
        if (deep_sky_mapped && embedded_sources) {
            float pixel=depth*angular_pixel;
            float star=nebula_stars(q,extent,ray,step_size,pixel,extinction,target);
            emission+=transmission*vec3(3.8,4.2,5.8)*star;
        }
        transmission*=1.0-opacity;
        if (transmission < 0.012) break;
    }
    // A soft shoulder protects bright star cores before the shared display transfer.
    return emission/(1.0+emission)+background*transmission;
}

vec3 cosmic_nebula_integrate(vec3 origin, vec3 ray, int target, vec3 background) {
    // The angular field bounds are rectangular, but the emitting volume is
    // not. Misses must preserve the full surrounding catalogue brightness.
    return nebula_march(origin,ray,target,background,false);
}

vec3 cosmic_nebula_volume(vec2 screen, int target, vec3 background) {
    vec3 origin=nebula_orbit*vec3(0.0,0.0,max(nebula_distance,0.7));
    vec3 ray=normalize(nebula_orbit*vec3(screen*0.932615316,-1.0));
    return nebula_march(origin,ray,target,background*0.15,true);
}

// Preserve the original baked image credit as a readable, camera-independent
// strip; letters never become luminous streaks inside the gas model.
vec3 cosmic_nebula_credit(vec2 pixel, vec2 size, int target, vec3 color) {
    if (!deep_sky_mapped) return color;
    vec4 rect=DEEP_SKY_CREDIT_RECT[target];
    vec2 native_size=rect.zw*vec2(textureSize(deep_sky_map,0));
    float scale=min(1.0,size.x*0.88/native_size.x);
    vec2 credit_size=native_size*scale;
    vec2 local=(pixel-vec2((size.x-credit_size.x)*0.5,12.0))/credit_size;
    if (all(greaterThanEqual(local,vec2(0.0))) && all(lessThanEqual(local,vec2(1.0)))) {
        vec3 encoded=textureLod(deep_sky_map,rect.xy+vec2(local.x,1.0-local.y)*rect.zw,0.0).rgb;
        vec3 linear=encoded*(encoded*(encoded*0.305306011+0.682171111)+0.012522878);
        return mix(color,linear*0.65,nebula_blend);
    }
    return color;
}

// Volume centres use heliocentric XYZ and observed projected field sizes.
// WCS fixes north; model depth is independent of source distance uncertainty.
vec3 cosmic_deep_sky(vec3 world, vec3 world_dx, vec3 world_dy, vec3 background) {
    vec3 q=cosmic_galactic(world), dx=cosmic_galactic(world_dx), dy=cosmic_galactic(world_dy);
    float footprint=max(max(length(dx),length(dy)),1e-10);
    vec3 color=background;
    ivec2 targets = cosmic_target_range(DEEP_SKY_COUNT);
    for (int i=targets.x; i<targets.y; ++i) {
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
            float centre=1.0-smoothstep(0.6,1.4,pixels);
            color+=vec3(0.025,0.12,0.18)*(ring*0.65+centre*0.4)*(1.0-nebula_blend);
        }
    }
    return color;
}
