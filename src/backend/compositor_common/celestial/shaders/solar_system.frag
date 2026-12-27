#version 330 core
// Date-derived JPL approximation or legacy illustration. Display scales are
// deliberately compressed; body positions and mouse picking share one CPU frame.
out vec4 frag_color;
uniform vec2 resolution;
uniform vec2 canvas_origin;
uniform int ephemeris_enabled;
uniform vec3 body_centers[9];
uniform vec3 body_axes[9];
uniform vec3 ellipse_centers[8];
uniform vec3 ellipse_u[8];
uniform vec3 ellipse_v[8];
uniform int scientific_mode;
uniform int output_linear;
uniform int moons_enabled;
uniform vec3 moon_centers[6];
uniform int focus_enabled;
uniform int focused_body;
uniform float flight_overview;
uniform vec3 camera_eye;
uniform mat3 camera_basis;
uniform int camera_basis_enabled;
uniform float camera_focal;
uniform float orbit_phase[8];
uniform float surface_phase;
uniform float spin_phase[8];
uniform sampler2D mars_height_map;
uniform int mars_height_enabled;
uniform sampler2D earth_map;
uniform int earth_enabled;
uniform sampler2D cloud_map;
uniform int cloud_enabled;
uniform sampler2D sky_map;
uniform int sky_enabled;
uniform sampler2D mercury_map;
uniform int mercury_enabled;
uniform sampler2D venus_map;
uniform int venus_enabled;
uniform sampler2D mars_map;
uniform int mars_enabled;
uniform sampler2D jupiter_map;
uniform int jupiter_enabled;
uniform sampler2D saturn_map;
uniform int saturn_enabled;
uniform sampler2D uranus_map;
uniform int uranus_enabled;
uniform sampler2D neptune_map;
uniform sampler2D moon_map;
uniform int moon_enabled;
uniform int neptune_enabled;
const float PI=3.14159265359;
const float orbit[8]=float[8](2.5,3.6,4.8,6.0,7.5,9.3,11.0,12.7);
const float radius[9]=float[9](1.12,.23,.40,.46,.33,.90,.76,.58,.55);
// Major natural satellites: Moon(3), Io/Europa/Ganymede/Callisto(5), Titan(6).
const int moon_parent[6]=int[6](3,5,5,5,5,6);
const float moon_radius[6]=float[6](.115,.085,.075,.110,.100,.105);
// JWM_PLANET_SURFACE_INCLUDE
const float semimajor_au[8]=float[8](.3871,.7233,1.,1.5237,5.2029,9.537,19.189,30.069);
// Full right-hand-rule obliquities: >90 degrees naturally rotates retrograde.
const float obliquity[8]=float[8](.034,177.4,23.44,25.19,3.1,26.7,97.8,28.3);
vec3 body_axis(int body){
 if(ephemeris_enabled!=0)return normalize(body_axes[body]);
 if(body==0)return vec3(0.,1.,0.);
 int planet=clamp(body-1,0,7);
 float tilt=obliquity[planet]*PI/180.;
 // Each illustrative orbit is inclined in the yz plane; tilt relative to it.
 vec3 orbital_normal=normalize(vec3(0.,orbit[planet],-.025*float(body)));
 return vec3(sin(tilt),0.,0.)+cos(tilt)*orbital_normal;
}
float hash(vec3 p){p=fract(p*.1031);p+=dot(p,p.yzx+33.33);return fract((p.x+p.y)*p.z);}
float noise(vec3 p){
 vec3 i=floor(p),f=fract(p);f=f*f*(3.-2.*f);
 return mix(mix(mix(hash(i),hash(i+vec3(1,0,0)),f.x),mix(hash(i+vec3(0,1,0)),hash(i+vec3(1,1,0)),f.x),f.y),mix(mix(hash(i+vec3(0,0,1)),hash(i+vec3(1,0,1)),f.x),mix(hash(i+vec3(0,1,1)),hash(i+vec3(1,1,1)),f.x),f.y),f.z);
}
float fbm(vec3 p){float n=0.,weight=.55;for(int j=0;j<4;j++){n+=weight*noise(p);p=p*2.03+vec3(4.7,9.2,1.8);weight*=.48;}return n;}
// Spatial detail fades in only when its wavelength spans enough screen pixels.
// It is body-fixed and has no time input: approaching a planet reveals existing
// structure instead of adding boiling noise or a distant shimmer.
float detail_weight(float footprint,float frequency){return 1.-smoothstep(.10,.65,footprint*frequency);}
float surface_detail(vec3 q,float footprint){
 float detail=0.,weight=.55,frequency=32.;
 for(int octave=0;octave<5;octave++){
  float visible=detail_weight(footprint,frequency);
  if(visible<.001)break;
  detail+=weight*visible*(noise(q*frequency+vec3(4.7,9.2,1.8)*float(octave))-.5);
  weight*=.5;frequency*=2.03;
 }
 return detail;
}
float crater_detail(vec3 q,float footprint){
 float height=0.,frequency=9.,weight=.65;
 for(int octave=0;octave<3;octave++){
  float visible=detail_weight(footprint,frequency*5.);
  if(visible<.001)break;
  vec3 p=q*frequency,cell=floor(p);
  vec3 offset=vec3(hash(cell+3.),hash(cell+17.),hash(cell+41.))*.24-.12;
  float radius=.13+.11*hash(cell+71.);
  float distance=length(fract(p)-.5-offset)/radius;
  // Compact support inside each cell prevents a cell edge discontinuity.
  float bowl=-.55*(1.-smoothstep(.12,.94,distance));
  float rim=.28*exp(-pow((distance-.98)/.13,2.));
  float support=1.-smoothstep(1.05,1.25,distance);
  height+=weight*visible*(bowl+rim)*support;
  frequency*=3.;weight*=.48;
 }
 return height;
}
// Keep planet-only indices valid even for the Sun. NVIDIA's linker unrolls
// body loops and diagnoses index -1 despite the preceding early return.
vec3 center(int i){
 if(ephemeris_enabled!=0)return body_centers[i];
 if(i==0)return vec3(0);
 int planet=clamp(i-1,0,7);
 float a=orbit_phase[planet];
 return vec3(cos(a)*orbit[planet],sin(a)*.025*float(i),sin(a)*orbit[planet]);
}
vec3 spheroid_metric(vec3 v,vec3 axis,float ratio){
 return v+axis*((1./(ratio*ratio)-1.)*dot(v,axis));
}
// Complete the square at the closest point in the ellipsoid metric.
// Subtracting squared eye distances loses most of the limb precision
// for a small planet near the far end of an orbit.
vec2 spheroid_interval(vec3 ro,vec3 rd,vec3 c,float r,vec3 axis,float ratio,
                       out float along,out float impact2){
 vec3 q=ro-c,md=spheroid_metric(rd,axis,ratio);
 float inv_a=1./dot(rd,md);
 along=-dot(q,md)*inv_a;
 vec3 tangent=q+rd*along;
 impact2=dot(tangent,spheroid_metric(tangent,axis,ratio));
 float d=(r*r-impact2)*inv_a;
 if(d<0.)return vec2(1e5,-1e5);
 float half_chord=sqrt(max(d,0.));
 return vec2(along-half_chord,along+half_chord);
}
float body_intersection(int body,vec3 ro,vec3 rd,out float along,out float impact2){
 vec2 interval=spheroid_interval(ro,rd,center(body),radius[body],body_axis(body),polar_ratio[body],along,impact2);
 return interval.x>0.?interval.x:(interval.y>0.?interval.y:1e5);
}
// Decode image albedo once. Lighting, atmosphere and ring compositing remain
// linear until the single final filmic display transform.
vec3 solar_linear(vec3 encoded){
 vec3 e=clamp(encoded,0.,1.);
 return e*(e*(e*.305306011+.682171111)+.012522878);
}
// JWM_EARTH_LAYERS_INCLUDE
vec3 rotate_y(vec3 n,float a){float s=sin(a),c=cos(a);return vec3(c*n.x-s*n.z,n.y,s*n.x+c*n.z);}
vec3 solar_corona(vec3 origin,vec3 ray,vec3 sun_center,float sun_radius,
                 float visible_depth,float angular_pixel,bool scientific) {
    vec3 offset=sun_center-origin;
    float along=dot(offset,ray);
    // A foreground opaque object masks the envelope entirely. The caller
    // composites a nearer translucent ring after this pass using its alpha.
    if(along<=0.0 || visible_depth<=along || sun_radius<=0.0)return vec3(0.0);
    vec3 miss=cross(offset,ray);
    float impact2=dot(miss,miss)/(sun_radius*sun_radius);
    const float extent=solar_corona_extent;
    if(impact2>=extent*extent || impact2<1.0)return vec3(0.0);
    float impact=sqrt(impact2);
    float half_chord=sqrt(extent*extent-impact2)*sun_radius;
    float near_depth=max(0.0,along-half_chord);
    float far_depth=min(visible_depth,along+half_chord);
    if(far_depth<=near_depth)return vec3(0.0);
    float column=solar_corona_column((far_depth-along)/sun_radius,impact)
                -solar_corona_column((near_depth-along)/sun_radius,impact);
    vec3 radial=rotate_y((ray*along-offset)/(sun_radius*impact),surface_phase);
    return solar_corona_light(radial,impact,column,angular_pixel*along/sun_radius,scientific);
}

// World-to-body rigid transform for mapped albedo and local terrain light.
vec3 surface_point(int body,vec3 n){
 vec3 axis=body_axis(body);
 vec3 x=normalize(cross(axis,vec3(0.,0.,1.)));
 vec3 z=cross(x,axis);
 return rotate_y(vec3(dot(n,x),dot(n,axis),dot(n,z)),spin_phase[clamp(body-1,0,7)]);
}
float ring_opacity(float r){
 return solar_ring_opacity(r/radius[6],.0001,1.);
}
float saturn_sun_angle(vec3 saturn){
 return .00465047/max(.1,semimajor_au[5]*length(saturn)/orbit[5]);
}
vec3 material(int body,vec3 n,vec3 normal_dx,vec3 normal_dy){
 vec3 q=surface_point(body,n); // Body-fixed clouds and surface, no boiling noise.
 float footprint=max(length(normal_dx),length(normal_dy));
 vec2 mapped_uv=planet_uv(q);
 vec2 mapped_dx=equirect_gradient(q,surface_point(body,normal_dx));
 vec2 mapped_dy=equirect_gradient(q,surface_point(body,normal_dy));
 // Observed maps take precedence over either optional display material.
 if(body==1&&mercury_enabled!=0)return textureGrad(mercury_map,mapped_uv,mapped_dx,mapped_dy).rgb;
 if(body==2&&venus_enabled!=0)return textureGrad(venus_map,mapped_uv,mapped_dx,mapped_dy).rgb;
 if(body==4&&mars_enabled!=0)return textureGrad(mars_map,mapped_uv,mapped_dx,mapped_dy).rgb;
 if(body==5&&jupiter_enabled!=0)return planet_mapped_color(body,jupiter_map,mapped_uv,mapped_dx,mapped_dy);
 if(body==6&&saturn_enabled!=0)return textureGrad(saturn_map,mapped_uv,mapped_dx,mapped_dy).rgb;
 if(body==7&&uranus_enabled!=0)return textureGrad(uranus_map,mapped_uv,mapped_dx,mapped_dy).rgb;
 if(body==8&&neptune_enabled!=0)return textureGrad(neptune_map,mapped_uv,mapped_dx,mapped_dy).rgb;
 // Use the globe viewer's neutral reflectance, zonal profile or
 // illustrative weather directly. Material returns encoded albedo.
 if(body==2||body>=5){
  vec3 clouds=planet_display_albedo(body,q,footprint,scientific_mode!=0);
  return pow(max(clouds,vec3(0.)),vec3(1./2.2));
 }
 if(scientific_mode!=0&&body!=3)
  return body==1?vec3(.44,.42,.40):vec3(.57,.30,.16);
 float detail=scientific_mode!=0?0.:surface_detail(q,footprint);
 float fine=body==1?fbm(q*12.):0.;
 if(body==1){float rocks=fbm(q*5.);float craters=crater_detail(q,footprint);return mix(vec3(.20,.18,.17),vec3(.55,.50,.43),rocks)*(.88+.18*fine+.27*detail+.45*craters);}
 if(body==3){
  vec3 base=earth_enabled!=0?textureGrad(earth_map,mapped_uv,mapped_dx,mapped_dy).rgb:scientific_mode!=0?vec3(.04,.16,.28):mix(vec3(.025,.13,.32),vec3(.13,.27,.10),smoothstep(.48,.57,fbm(q*5.)));
  // Clouds are intersected and lit above this surface, with their own shadow.
  return base*(1.+.06*detail);
 }
 // Mars without an observed map, in the illustrative presentation.
 float rock=fbm(q*4.),dust=fbm(q*13.),craters=crater_detail(q,footprint);
 return mix(vec3(.27,.10,.05),vec3(.71,.38,.19),rock)*(.82+.25*dust+.22*detail+.34*craters)
       +vec3(.2)*smoothstep(.88,.96,abs(q.y));
}
vec3 earth_clouds(vec3 direction,vec3 direction_dx,vec3 direction_dy){
 vec3 q=surface_point(3,direction);
 if(cloud_enabled!=0){
  vec2 uv=planet_uv(q);
  vec2 dx=equirect_gradient(q,surface_point(3,direction_dx));
  vec2 dy=equirect_gradient(q,surface_point(3,direction_dy));
  vec4 layers=textureGrad(cloud_map,uv,dx,dy);
  if(layers.g>0.)return cloud_material(layers.rgb);
 }
 float density=scientific_mode!=0?0.:smoothstep(.58,.74,fbm(q*vec3(8.,12.,8.)));
 return vec3(density,0.,0.);
}

vec3 earth_layers(vec3 color,vec3 encoded,vec3 point,vec3 normal,vec3 light,
                  vec3 ray,vec3 ray_dx,vec3 ray_dy,vec3 direction_dx,vec3 direction_dy,
                  out vec4 upper_cloud,out float cloud_shadow){
 upper_cloud=vec4(0.);
 cloud_shadow=0.;
 vec3 c=center(3),direction=normalize(point-c);
 float footprint=max(length(direction_dx),length(direction_dy));
 float nl=max(dot(normal,light),0.);
 if(nl>0.){
  cloud_shadow=earth_cloud_shadow(direction,light,direction_dx,direction_dy);
  color*=1.-.56*cloud_shadow;
  // The bundled Blue Marble map supplies an approximate ocean mask through
  // blue chroma; it is not a separate measured land/water classification map.
  float water=smoothstep(.008,.11,encoded.b-max(encoded.r,encoded.g)*.88);
  water*=1.-smoothstep(.5,1.35,encoded.r+encoded.g+encoded.b);
  color+=vec3(1.0,.985,.95)*earth_ocean_reflection(normal,light,-ray,footprint)
           *water*(1.-.94*cloud_shadow);
 }
 if(earth_enabled!=0 && cloud_enabled!=0 && dot(normal,light)<-.018){
  vec3 q=surface_point(3,direction);
  vec2 uv=planet_uv(q);
  vec2 dx=equirect_gradient(q,surface_point(3,direction_dx));
  vec2 dy=equirect_gradient(q,surface_point(3,direction_dy));
  color+=earth_mapped_lights(uv,dx,dy,dot(normal,light),dot(normal,-ray));
 }
 if(cloud_enabled!=0 || scientific_mode==0){
  color=earth_cloud_volume(color,direction,-ray,light,direction_dx,direction_dy,-ray_dx,-ray_dy,
                           body_axis(3),upper_cloud);
 }
 // The aurora emits above the cloud deck, as in the standalone globe.
 if(earth_enabled!=0){
  color+=earth_aurora(surface_point(3,direction),surface_point(3,light),
                      max(dot(normal,-ray),0.),scientific_mode!=0,footprint);
 }
 return color;
}

void atmosphere_parameters(int body,out float extent,out float scale_height,
                            out vec3 extinction,out vec3 tint){
 extent=.016;scale_height=.003;extinction=vec3(7.,15.,30.);tint=vec3(.28,.56,.9);
 if(body==2){extent=.020;scale_height=.004;extinction=vec3(16.,19.,24.);tint=vec3(.88,.77,.54);}
 if(body==3){extent=AIR_TOP;}
 if(body==4){extent=.018;scale_height=.003;extinction=vec3(3.,4.,6.);tint=vec3(.85,.40,.18);}
 if(body==5){extent=.010;scale_height=.0018;extinction=vec3(9.,14.,24.);tint=vec3(.74,.69,.59);}
 if(body==6){extent=.013;scale_height=.0022;extinction=vec3(9.,15.,25.);tint=vec3(.84,.76,.59);}
 if(body==7){tint=vec3(.48,.76,.82);}
}

vec3 aerial_perspective(vec3 color,vec3 ray,float visible_depth,float angular_pixel,int candidates,vec4 upper_cloud,float cloud_shadow){
 // Pick the nearest visible atmospheric envelope before doing any integration.
 // Each pixel pays at most SIX steps, including multi-body overview pixels.
 int atmosphere_body=-1;float first=1e5,last=0.;
 // Reuse the surface pass mask. Most sky rays miss every atmosphere.
 if(candidates==0)return color;
 for(int i=2;i<9;i++){
  if((candidates & (1<<i))==0)continue;
  float extent,h;vec3 beta,tint;
  atmosphere_parameters(i,extent,h,beta,tint);
  float outer_radius=radius[i]*(1.+extent);
  float outer_ratio=(polar_ratio[i]+extent)/(1.+extent);
  float along,impact2;
  vec2 interval=spheroid_interval(camera_eye,ray,center(i),outer_radius,body_axis(i),outer_ratio,along,impact2);
  float start=max(0.,interval.x),finish=min(visible_depth,interval.y);
  if(finish>start&&start<first){atmosphere_body=i;first=start;last=finish;}
 }
 if(atmosphere_body<0)return color;
 int body=atmosphere_body;
 if(body==3){
  // Use the same transfer as the orthographic globe. Compute the impact
  // from the perpendicular offset to avoid subtracting squared distances.
  vec3 c=center(3),light=normalize(-c),eye=(camera_eye-c)/radius[3];
  vec3 tangent=eye-ray*dot(ray,eye);
  float impact=length(tangent);
  bool ground=impact<1.;
  float z=sqrt(max(0.,1.-impact*impact));
  vec3 n=ground?tangent-ray*z:tangent/impact;
  float altitude=max(0.,impact-1.);
  if(!ground && (cloud_enabled!=0 || scientific_mode==0)){
   upper_cloud=cloud_limb(n,-ray,light,body_axis(3),altitude,
                          angular_pixel*max(0.,-dot(ray,eye)));
  }
  return earth_air(color,z,dot(n,light),dot(ray,light),altitude,ground,upper_cloud,ground?cloud_shadow:0.);
 }
 float extent,height;vec3 beta,tint;
 atmosphere_parameters(body,extent,height,beta,tint);
 // Keep the nadir view transparent. Density and exposure are conservative
 // display parameters; long grazing paths alone build the visible blue limb.
 beta*=.32;
 vec3 c=center(body),axis=body_axis(body);
 float r=radius[body],step_size=(last-first)/6.;
 vec3 transmission=vec3(1.),scattered=vec3(0.);
 for(int j=0;j<6;j++){
  vec3 point=camera_eye+ray*(first+(float(j)+.5)*step_size),q=(point-c)/r;
  vec3 mq=spheroid_metric(q,axis,polar_ratio[body]);
  float altitude=max(0.,sqrt(max(0.,dot(q,mq)))-1.);
  float density=exp(-altitude/height)*(1.-smoothstep(extent*.72,extent,altitude));
  vec3 light=normalize(-c),ml=spheroid_metric(light,axis,polar_ratio[body]);
  float a=dot(light,ml),b=dot(q,ml);
  float impact=sqrt(max(0.,dot(q,mq)-b*b/a));
  float softness=max(.0008,min(.015,angular_pixel*(first+float(j)*step_size)/r));
  float sunlight=b<0.?smoothstep(1.-softness,1.+softness,impact):1.;
  if(body==6){
   float denominator=dot(light,axis);
   if(abs(denominator)>.0001){
    float to_ring=-dot(q,axis)/denominator;
    if(to_ring>0.){
     float at_ring=length(q+light*to_ring);
     sunlight*=1.-solar_ring_opacity(at_ring,softness,denominator);
    }
   }
  }
  float mu=dot(normalize(mq),light);
  // Bounded Chapman-like slant path plus Rayleigh phase. This is a six-sample
  // display atmosphere, not a spectral multiple-scattering weather simulation.
  vec3 sun_transmission=exp(-beta*(density*height/max(.08,mu+.12)));
  float cosine=dot(ray,light),rayleigh=.75*(1.+cosine*cosine);
  float forward=pow(max(cosine,0.),16.);
  vec3 segment=exp(-beta*(density*step_size/r));
  vec3 illumination=(tint*rayleigh+vec3(1.,.86,.66)*forward*.32)*sunlight;
  scattered+=transmission*(1.-segment)*sun_transmission*illumination;
  transmission*=segment;
 }
 return color*transmission+scattered;
}

// JWM_COSMIC_SKY_INCLUDE
// J2000 ecliptic (renderer x, -z, y) -> ICRS -> Galactic catalogue.
// Preserve the fixed catalogue framing API used by the independent sky viewer.
vec3 solar_catalog_direction(vec3 world){
 vec3 e=vec3(world.x,-world.z,world.y);
 vec3 q=vec3(e.x,.9174820621*e.y-.3977771559*e.z,.3977771559*e.y+.9174820621*e.z);
 vec3 g=vec3(dot(vec3(-.0548755604,-.8734370902,-.4838350155),q),
             dot(vec3(-.8676661490,-.1980763734,.4559837762),q),
             dot(vec3(.4941094279,-.4448296300,.7469822445),q));
 return vec3(-.3746065934*g.y-.9271838546*g.z,.9271838546*g.y-.3746065934*g.z,g.x);
}
vec3 stars(vec3 ray,vec3 ray_dx,vec3 ray_dy,bool isolated){
 vec3 color=ephemeris_enabled!=0
  ?cosmic_sky(solar_catalog_direction(ray),solar_catalog_direction(ray_dx),solar_catalog_direction(ray_dy),sky_enabled!=0)
  :cosmic_sky(ray,ray_dx,ray_dy,sky_enabled!=0);
 // The shared catalogue keeps its independent Galaxy exposure. Sunlit planets
 // here need a darker sky; turning away reveals more of the distant catalogue.
 vec3 forward=camera_basis_enabled!=0?camera_basis[2]:normalize(-camera_eye);
 float sun_in_frame=(!isolated||focused_body==0)?smoothstep(.50,.90,dot(forward,normalize(-camera_eye))):0.;
 float exposure=mix(.46,.18,sun_in_frame);
 if(isolated&&focused_body==0)exposure=.07;
 // Subtle heliocentric zodiacal dust glow along the ecliptic plane.
 float sun_dot=dot(ray,normalize(-camera_eye));
 float ecliptic=exp(-ray.y*ray.y*28.0);
 float elongation=pow(max(0.0,0.5+0.5*sun_dot),3.5);
 vec3 zodiacal=vec3(0.016,0.014,0.011)*ecliptic*(0.18+0.82*elongation)*(scientific_mode!=0?0.35:0.85);
 if(isolated&&focused_body==0)zodiacal=vec3(0.0);
 return color*exposure+zodiacal;
}
vec3 solar_ray(vec2 pixel,out float inverse_length,out vec3 right,out vec3 up){
 float pixels=max(min(resolution.x,resolution.y),1.);
 vec2 uv=(pixel-.5*resolution)/pixels;
 vec3 forward;
 // A slightly wider lens keeps the full system in square/portrait outputs.
 float focal=resolution.x>=resolution.y*1.25?1.5:1.2*max(1.,resolution.x/max(resolution.y,1.));
 if(camera_basis_enabled!=0){right=camera_basis[0];up=camera_basis[1];forward=camera_basis[2];focal=max(camera_focal,.01);}
 else{forward=normalize(-camera_eye);right=normalize(cross(forward,vec3(0,1,0)));up=cross(right,forward);}
 vec3 view=forward*focal+right*uv.x+up*uv.y;
 inverse_length=inversesqrt(dot(view,view));
 return view*inverse_length;
}
// A tilted oblate spheroid fits inside its equatorial sphere. All atmospheric
// shells extend by at most 2%. For the silhouette classifier below, Cauchy-
// Schwarz in the spheroid metric bounds 'along' by length(offset)/ratio.
// Its extra division by ratio gives the conservative one-pixel margin here.
// Ring and coronal light have wider support and keep their independent tests.
bool body_candidate(int body,vec3 offset,vec3 ray,float angular_pixel){
 float ratio=polar_ratio[body];
 float distance2=dot(offset,offset);
 float bound=radius[body]*1.02+angular_pixel*sqrt(distance2)/(ratio*ratio);
 // Use the cross product rather than subtracting two nearly equal squares.
 // Leave roundoff headroom at grazing incidence.
 vec3 miss=cross(offset,ray);
 return dot(miss,miss)<=bound*bound+2e-5*distance2;
}
// If the projected minor axis fits under a few pixels the two sides
// coalesce and the implicit conic loses its gradient. Intersect the
// in-plane projection of the ray with the unit circle instead. Both
// crossings remain well defined even when the eye is in the orbit plane.
float grazing_guide(vec3 eye,vec3 ray,vec3 du,vec3 dv,float den,float height,
                    float normal_pixel,float angular_pixel){
 vec2 o=vec2(dot(eye,du),dot(eye,dv));
 vec2 d=vec2(dot(ray,du),dot(ray,dv));
 float a=dot(d,d);
 if(a<=1e-12||normal_pixel<=1e-12)return 0.;
 float mid=-dot(o,d)/a;
 vec2 closest=o+mid*d;
 float chord=1.-dot(closest,closest);
 // Round off the two endpoints over a pixel instead of cutting at the
 // discriminant. At tangency both crossings approach the same depth.
 float margin=max(.00001,abs(mid)*angular_pixel*sqrt(dot(du,du)+dot(dv,dv)));
 if(chord<=-margin)return 0.;
 float half_span=sqrt(max(0.,chord)/a);
 vec2 t=mid+vec2(-half_span,half_span);
 if(t.y<=0.)return 0.;
 vec2 distance=abs(den-height/max(t,vec2(1e-6)))/normal_pixel;
 float nearest=t.x>0.?min(distance.x,distance.y):distance.y;
 return max(0.,1.-nearest*nearest/1.8)*smoothstep(-margin,margin,chord);
}
// Filter each guide in framebuffer pixels. A fixed world-space band vanishes
// at grazing angles and changes thickness as the camera lens moves.
float orbit_coverage(vec3 ray,vec3 ray_dx,vec3 ray_dy,float angular_pixel,float pixels){
 float width=max(1.,pixels/1080.);
 float coverage=0.;
 for(int i=0;i<8;i++){
  // Match center() in both modes, including the small illustrative tilt.
  vec3 u=ephemeris_enabled!=0?ellipse_u[i]:vec3(orbit[i],0.,0.);
  vec3 v=ephemeris_enabled!=0?ellipse_v[i]:vec3(0.,.025*float(i+1),orbit[i]);
  vec3 eye=camera_eye-(ephemeris_enabled!=0?ellipse_centers[i]:vec3(0));
  // An edge-on conic approaches a double line. Reject rays outside the
  // orbit's bounding sphere so its filter cannot run past the two ends.
  float radius2=max(dot(u,u),dot(v,v));
  float bound=sqrt(radius2)+1.5*width*angular_pixel*length(eye);
  vec3 miss=cross(eye,ray);
  if(dot(miss,miss)>bound*bound)continue;
  vec3 normal=cross(u,v);
  float den=dot(ray,normal),height=-dot(eye,normal);
  vec3 du=u/dot(u,u),dv=v/dot(v,v);
  // Projected half-height in line widths, with the perspective factor
  // approximated at the orbit centre. Interpolate through the handoff.
  float span=width*angular_pixel;
  float pixel2=span*span*dot(normal,normal);
  if(den*height<=0.&&den*den>1.8*pixel2)continue;
  float small2=pixel2*dot(eye,eye)*dot(eye,eye);
  float projected2=height*height*radius2;
  float grazing=0.,weight=0.;
  if(projected2<36.*small2){
   weight=1.-smoothstep(4.*small2,36.*small2,projected2);
   float normal_pixel=width*length(vec2(dot(ray_dx,normal),dot(ray_dy,normal)));
   grazing=grazing_guide(eye,ray,du,dv,den,height,normal_pixel,angular_pixel);
  }
  if(den*height<=0.||weight>=1.){
   coverage=max(coverage,weight*grazing);
   continue;
  }
  // Evaluate the projected ellipse implicitly. Multiplying the intersection
  // point by den avoids dividing by a near-zero ray/plane cosine. The ellipse
  // basis is orthogonal, so the two dual vectors give unit-circle coordinates.
  vec3 point=eye*den+ray*height;
  vec2 q=vec2(dot(point,du),dot(point,dv));
  float f=dot(q,q)-den*den;
  vec3 radial=q.x*du+q.y*dv;
  vec3 gradient=2.*(height*radial+normal*(dot(eye,radial)-den));
  vec2 slope=vec2(dot(gradient,ray_dx),dot(gradient,ray_dy));
  float support2=1.8*width*width*dot(slope,slope);
  if(f*f<support2||weight>0.){
   float resolved=f*f<support2?1.-f*f/support2:0.;
   coverage=max(coverage,mix(resolved,grazing,weight));
  }
 }
 return coverage*coverage;
}
// Soft penumbra shadow cast by a major moon onto its parent planet
// (solar eclipses on Earth, Galilean shadow transits on Jupiter, Titan on Saturn).
float moon_shadow_on_planet(int body,vec3 p,vec3 light){
 if(moons_enabled==0||(body!=3&&body!=5&&body!=6))return 1.0;
 float shadow=1.0;
 for(int m=0;m<6;m++){
  if(moon_parent[m]!=body)continue;
  vec3 to_moon=moon_centers[m]-p;
  float along=dot(to_moon,light);
  if(along<=0.0)continue;
  vec3 miss=cross(to_moon,light);
  float dist=length(miss);
  float mr=moon_radius[m];
  float penumbra=max(mr*0.24,along*0.012);
  shadow*=smoothstep(mr-penumbra,mr+penumbra,dist);
 }
 return mix(0.14,1.0,shadow);
}

// Parent planet shadow on one of its satellites, with subtle copper-red
// atmospheric refraction during Earth's lunar eclipse.
vec3 planet_shadow_on_moon(int m,vec3 p,vec3 light){
 int parent=clamp(moon_parent[m],1,8);
 vec3 to_parent=center(parent)-p;
 float along=dot(to_parent,light);
 if(along<=0.0)return vec3(1.0);
 vec3 axis=body_axis(parent);
 float ratio=polar_ratio[parent];
 vec3 perp=to_parent-light*along;
 float metric_r=sqrt(max(0.0,dot(perp,spheroid_metric(perp,axis,ratio))));
 float pr=radius[parent];
 float penumbra=max(pr*0.09,along*0.010);
 float vis=smoothstep(pr-penumbra,pr+penumbra,metric_r);
 vec3 umbra=m==0?vec3(0.075,0.022,0.008):vec3(0.006);
 return mix(umbra,vec3(1.0),vis);
}

// Illustrative relief. Project a nearby cell centre onto the tangent plane,
// so the sunward walls of craters brighten as the terminator crosses them.
// The support fits inside one cell, even with the random centre offset.
float moon_impacts(vec3 q,vec3 sun,float footprint,vec3 seed){
 float relief=0.,frequency=6.5;
 vec3 tangent_sun=sun-q*dot(q,sun);
 for(int i=0;i<3;i++){
  float weight=detail_weight(footprint,frequency*4.);
  if(weight<=0.)break;
  vec3 p=q*frequency+seed,cell=floor(p);
  vec3 offset=vec3(hash(cell),hash(cell+21.),hash(cell+87.))*.16-.08;
  vec3 delta=fract(p)-.5-offset;
  float height=dot(delta,q);
  float size=hash(cell+47.);
  float crater_radius=.095+.175*size*size;
  float r=length(delta-q*height)/crater_radius;
  float depth=1.-smoothstep(.10,.24,abs(height));
  float bowl=1.-smoothstep(.52,.98,r);
  float rim=1.-smoothstep(.0,.24,abs(r-1.));
  float slope=dot(delta,tangent_sun)/crater_radius;
  relief+=weight*depth*(.39*rim-.20*bowl-.86*slope*(bowl-.5*rim));
  frequency*=2.83;
 }
 return max(.28,1.+relief);
}

// Lock the LROC map and illustrative materials with one meridian facing the
// parent rather than the camera. The Moon's inclined orbit uses its own pole.
vec3 moon_material(int m,vec3 n,vec3 light,float footprint,vec3 base){
 float resolved=detail_weight(footprint,4.);
 if(resolved<=0.)return base;
 int parent=moon_parent[m];
 vec3 pole=m==0?vec3(.089676,.995971,0.):body_axis(parent);
 vec3 z=normalize(center(parent)-moon_centers[m]);
 vec3 x=normalize(cross(pole,z));
 mat3 local=transpose(mat3(x,cross(z,x),z));
 vec3 q=local*n;
 if(m==0&&moon_enabled!=0){
  // LROC is centred on the near side (+Z towards Earth). Explicit LOD
  // avoids sampling across the longitude seam in a divergent hit branch.
  float texels=float(textureSize(moon_map,0).y)/PI;
  float lod=log2(max(1.,footprint*texels/max(.20,length(q.xz))));
  vec3 observed=solar_linear(textureLod(moon_map,planet_uv(q),lod).rgb);
  // Match the display mosaic's mean to the reference lunar albedo.
  return mix(base,.28*observed,resolved);
 }
 // Titan's optically thick haze hides surface relief.
 if(m==5){
  float band=q.y+.035*noise(4.*q);
  vec3 haze=mix(vec3(.53,.29,.085),vec3(.38,.25,.13),smoothstep(.20,.80,abs(band)));
  haze+=vec3(.016,.022,.024)*sin(21.*band)*detail_weight(footprint,9.);
  return mix(base,haze,resolved);
 }
 float terrain=0.,frequency=m==1?5.:3.5,amplitude=.57;
 vec3 seed=vec3(9.7,2.4,6.1)+float(m)*vec3(7.5,3.8,1.3);
 for(int i=0;i<5;i++){
  float weight=detail_weight(footprint,frequency);
  if(weight<=0.)break;
  terrain+=amplitude*weight*(noise(q*frequency+seed)-.5);
  amplitude*=.71;
  frequency*=2.34;
 }
 vec3 albedo;
 if(m==1){
  // Io: sulphur deposits, rust-coloured plains and dark vents.
  float ash=noise(q*21.)-.5;
  float vent=smoothstep(.24,.43,ash-.33*terrain)*detail_weight(footprint,39.);
  albedo=mix(vec3(.42,.18,.045),vec3(.78,.68,.39),smoothstep(-.24,.23,terrain));
  albedo*=1.-.92*vent;
 }else if(m==2){
  // Europa: intersecting fracture traces in pale ice.
  vec3 bend=sin(q.yzx*4.+q.zxy*2.);
  vec3 arcs=abs(sin(vec3(dot(q,vec3(9.,3.,5.)),dot(q,vec3(-7.,12.,6.)),
                         dot(q,vec3(6.,12.,-17.)))+1.9*bend+1.25*terrain));
  float line=1.-smoothstep(.0,.17,min(arcs.x,min(arcs.y,arcs.z)));
  albedo=mix(vec3(.57,.53,.48),vec3(.25,.135,.066),line*detail_weight(footprint,39.));
 }else{
  // Basaltic plains on the Moon, patchy ice on Ganymede and Callisto.
  float bright=smoothstep(-.15,.06,terrain);
  albedo=base*mix(.55,1.20,bright);
  if(m==3){
   float grooves=sin(dot(q,vec3(57.,-84.,31.))+terrain*10.);
   albedo+=vec3(.11,.14,.17)*smoothstep(.68,.95,abs(q.y));
   albedo*=1.+.09*grooves*bright*detail_weight(footprint,26.);
  }
  float impact=moon_impacts(q,local*light,footprint,seed);
  albedo*=m==4?impact*impact:impact;
 }
 return mix(base,albedo*(1.+.84*terrain),resolved);
}

vec3 shade_moon(int m,vec3 p,vec3 n,vec3 ray,float pixel_span){
 vec3 light=normalize(-p);
 float mu=max(0.0,dot(n,light));
 float view_cos=clamp(dot(n,-ray),0.0,1.0);
 // Distinct reference linear albedos: Moon, Io, Europa, Ganymede, Callisto, Titan.
 vec3 albedo=vec3(0.14,0.138,0.134);
 if(m==1)albedo=vec3(0.56,0.44,0.14);
 else if(m==2)albedo=vec3(0.52,0.50,0.45);
 else if(m==3)albedo=vec3(0.24,0.21,0.18);
 else if(m==4)albedo=vec3(0.12,0.11,0.10);
 else if(m==5)albedo=vec3(0.46,0.30,0.12);
 if(scientific_mode==0){
  // Analytic projected footprint, bounded at grazing angles. Screen-space
  // derivatives would be undefined across divergent satellite hit branches.
  float footprint=pixel_span/max(view_cos,sqrt(pixel_span));
  albedo=moon_material(m,n,light,footprint,albedo);
 }
 float diffuse=m==5?mu:rocky_light(mu,view_cos,vec2(0.42,0.07));
 vec3 eclipse=planet_shadow_on_moon(m,p,light);
 float ambient=scientific_mode!=0?0.002:0.015;
 vec3 color=albedo*(ambient+1.45*diffuse*eclipse);
 if(m==5){
  // Titan's dense golden nitrogen-methane haze limb.
  float limb=pow(1.0-view_cos,2.6)*smoothstep(-0.15,0.35,dot(n,light));
  color+=vec3(0.42,0.24,0.07)*limb*eclipse;
 }
 return color;
}

// A smooth cubic approximation to the one-pixel projected coverage.
// A negative cut selects the centre ray. A zero normal keeps four fixed
// rays for small or overlapping silhouettes.
struct LimbFilter { vec2 normal; float cut; };
const float limb_width=.6455; // sqrt(5/12), matching a box pixel's variance.
vec3 shade(vec2 pixel,bool classify,bool isolated,out LimbFilter edge){
 edge=LimbFilter(vec2(0.),-1.);
 vec3 ring_normal=body_axis(6);
 float pixels=max(min(resolution.x,resolution.y),1.);
 float inverse_length;vec3 right,up;
 vec3 ray=solar_ray(pixel,inverse_length,right,up);
 float angular_pixel=inverse_length/pixels;
 vec3 ray_dx=(right-ray*dot(ray,right))*angular_pixel;
 vec3 ray_dy=(up-ray*dot(ray,up))*angular_pixel;
 float nearest=1e5;int body=-1;
 int candidates=0;
 int first=isolated?clamp(focused_body,0,8):0;
 int last=isolated?first+1:9;
 for(int i=first;i<last;i++){
  if(!body_candidate(i,camera_eye-center(i),ray,angular_pixel))continue;
  if(i>=2)candidates|=1<<i;
  float along,impact2;
  float t=body_intersection(i,camera_eye,ray,along,impact2);
  if(t<nearest){nearest=t;body=i;}
  if(!classify)continue;
  float footprint=along*angular_pixel/polar_ratio[i];
  float surface_residual=impact2-radius[i]*radius[i];
  if(along<=0.||abs(surface_residual)>=2.*radius[i]*footprint+footprint*footprint)continue;
  edge=LimbFilter(vec2(0.),0.);
  if(isolated&&radius[i]>4.*footprint){
   // The closest-point derivative along the ray vanishes. Differentiate
   // just the angular change of the ray to find the image-space normal.
   vec3 tangent=(camera_eye-center(i))+ray*along;
   vec3 gradient=2.*along*spheroid_metric(tangent,body_axis(i),polar_ratio[i]);
   vec2 slope=vec2(dot(gradient,ray_dx),dot(gradient,ray_dy));
   float width=max(length(slope),1e-8);
   float cut=.5-.5*surface_residual/(limb_width*width);
   if(cut>0.&&cut<1.)edge=LimbFilter(slope/width,cut);
   else edge.cut=-1.;
  }
 }
 if(edge.cut>=0.)return vec3(0);
 // Major moons around Earth, Jupiter and Saturn (bounded by parent visibility).
 int hit_moon=-1;
 if(moons_enabled!=0){
  for(int m=0;m<6;m++){
   int parent=moon_parent[m];
   if(isolated&&focused_body!=parent)continue;
   vec3 offset=camera_eye-moon_centers[m];
   float mr=moon_radius[m];
   vec3 miss=cross(offset,ray);
   if(dot(miss,miss)>mr*mr)continue;
   float b=dot(offset,ray);
   float disc=b*b-(dot(offset,offset)-mr*mr);
   if(disc<0.)continue;
   float t=-b-sqrt(disc);
   if(t>0.&&t<nearest){nearest=t;hit_moon=m;body=-1;}
  }
 }
 // A projected pixel interval resolves both ring edges and radial strata.
 // Include fractional coverage even when the centre falls outside the ice.
 float ring_t=1e5,ring_footprint=0.;vec3 ring_point=vec3(0.);
 int ring_body=-1;
 vec3 sat=center(6);float ring_denom=dot(ray,ring_normal);
 if((!isolated||focused_body==6)&&abs(ring_denom)>.0001){
  float t=dot(sat-camera_eye,ring_normal)/ring_denom;
  if(t>0.&&t<nearest){
   vec3 point=camera_eye+ray*t-sat;
   float r=length(point)/radius[6];
   float margin=.65*t*angular_pixel/(radius[6]*abs(ring_denom));
   if(r>=1.24-margin&&r<=2.269+margin){
    vec3 radial=point/max(length(point),.00001);
    vec3 gradient=radial-ring_normal*(dot(radial,ray)/ring_denom);
    ring_footprint=t*length(vec2(dot(gradient,ray_dx),dot(gradient,ray_dy)))/radius[6];
    ring_t=t;ring_point=point/radius[6];ring_body=6;
   }
  }
 }
 // Uranus's tilted dark ring system (1.62..2.03 equatorial radii).
 vec3 ura=center(7),ura_normal=body_axis(7);float ura_denom=dot(ray,ura_normal);
 if((!isolated||focused_body==7)&&abs(ura_denom)>.0001){
  float t=dot(ura-camera_eye,ura_normal)/ura_denom;
  if(t>0.&&t<nearest&&t<ring_t){
   vec3 point=camera_eye+ray*t-ura;
   float r=length(point)/radius[7];
   float margin=.65*t*angular_pixel/(radius[7]*abs(ura_denom));
   if(r>=1.62-margin&&r<=2.03+margin){
    vec3 radial=point/max(length(point),.00001);
    vec3 gradient=radial-ura_normal*(dot(radial,ray)/ura_denom);
    ring_footprint=t*length(vec2(dot(gradient,ray_dx),dot(gradient,ray_dy)))/radius[7];
    ring_t=t;ring_point=point/radius[7];ring_body=7;
   }
  }
 }
 vec4 upper_cloud=vec4(0.);
 float cloud_shadow=0.;
 vec3 color=(body<0&&hit_moon<0)?stars(ray,ray_dx,ray_dy,isolated):vec3(0);
 if(body<0&&hit_moon<0&&!isolated)
  color+=vec3(.026,.050,.081)*orbit_coverage(ray,ray_dx,ray_dy,angular_pixel,pixels);
 if(hit_moon>=0){
  vec3 mp=camera_eye+ray*nearest;
  vec3 mn=normalize(mp-moon_centers[clamp(hit_moon,0,5)]);
  color=shade_moon(hit_moon,mp,mn,ray,nearest*angular_pixel/moon_radius[clamp(hit_moon,0,5)]);
 }
 if(body>=0){
  vec3 c=center(body),p=camera_eye+ray*nearest,offset=p-c;
  vec3 n=normalize(spheroid_metric(offset,body_axis(body),polar_ratio[body]));
  vec3 direction=normalize(offset),direction_dx,direction_dy;
  // Differentiate the implicit ellipsoid, then normalize POSITION for mapped
  // planetocentric latitude. The geometric light normal must not move cloud bands.
  float incidence=dot(n,ray);
  float limit=sqrt(min(1.,nearest*angular_pixel/radius[body]));
  incidence=incidence<0.?min(incidence,-limit):max(incidence,limit);
  vec3 dpdx=(ray_dx-ray*(dot(n,ray_dx)/incidence))*nearest;
  vec3 dpdy=(ray_dy-ray*(dot(n,ray_dy)/incidence))*nearest;
  direction_dx=(dpdx-direction*dot(direction,dpdx))/length(offset);
  direction_dy=(dpdy-direction*dot(direction,dpdy))/length(offset);
  float footprint=max(length(direction_dx),length(direction_dy));
  float view_cos=max(dot(n,-ray),0.);
  if(body==0){
   color=solar_photosphere(rotate_y(direction,surface_phase),view_cos,footprint,scientific_mode!=0)
          *(isolated?.52:1.);
  } else {
   // Sunlight is effectively parallel over each body. Using the enlarged
   // display radius to vary it would create a fictitious nearby point light.
   vec3 light=normalize(-c);float cosine=dot(n,light),diffuse=max(0.,cosine);
   if(body==4&&mars_enabled!=0&&mars_height_enabled!=0){
    vec3 q=surface_point(4,direction),sun=surface_point(4,light);
    vec2 dx=equirect_gradient(q,surface_point(4,direction_dx));
    vec2 dy=equirect_gradient(q,surface_point(4,direction_dy));
    diffuse=mars_light(mars_height_map,q,sun,surface_point(4,-ray),planet_uv(q),dx,dy,vec2(.40,.06));
   }else if(body==1||body==4){
    diffuse=rocky_light(diffuse,view_cos,vec2(.40,.06));
   }
   float ring_shadow=1.;
   if(body==6)
    ring_shadow=solar_ring_shadow(offset/radius[6],dpdx/radius[6],dpdy/radius[6],
                                  ring_normal,light,saturn_sun_angle(c));
   ring_shadow*=moon_shadow_on_planet(body,p,light);
   vec3 albedo=material(body,direction,direction_dx,direction_dy);
   float ambient=scientific_mode!=0?.0012:.018;
   vec3 base=solar_linear(albedo);
   if(body==2||body>=5){
    // Reduce exposure as an illuminated cloud deck fills the frame. Use
    // the angular radius at the eye, shared by every pixel on the planet.
    float extent=radius[body]/max(length(camera_eye-c),radius[body]);
    float exposure=mix(1.40,0.92,smoothstep(.035,.14,extent));
    color=base*ambient+exposure*planet_cloud_light(body,base,diffuse,view_cos)*ring_shadow;
   }
   else color=base*(ambient+1.40*diffuse*ring_shadow);
   if(body==3)color=earth_layers(color,albedo,p,n,light,ray,ray_dx,ray_dy,direction_dx,direction_dy,upper_cloud,cloud_shadow);
  }
 }
 if(!isolated||focused_body==0){
  color+=solar_corona(camera_eye,ray,center(0),radius[0],nearest,angular_pixel,scientific_mode!=0);
  color+=solar_imaging_glow(camera_eye,ray,center(0),radius[0],nearest,angular_pixel,scientific_mode!=0);
 }
 color=aerial_perspective(color,ray,nearest,angular_pixel,candidates,upper_cloud,cloud_shadow);
 // The same radial optical-depth model transmits the background and shadows
 // Saturn. Reflection and transmission differ on the lit and unlit ring faces.
 if(ring_t<nearest){
  vec4 ring=ring_body==7
   ?uranus_ring_scatter(ring_point,ura_normal,-ray,normalize(-ura),
                        ring_footprint,.00465047/19.189,scientific_mode!=0,polar_ratio[7])
   :solar_ring_scatter(ring_point,ring_normal,-ray,normalize(-sat),
                       ring_footprint,saturn_sun_angle(sat),scientific_mode!=0,polar_ratio[6]);
  color=mix(color,ring.rgb,ring.a);
 }
 return color;
}
vec3 tone(vec3 x){return clamp((x*(2.51*x+.03))/(x*(2.43*x+.59)+.14),0.,1.);}
// A single filtered ray on each side of the silhouette, at the centroid
// of the covered and uncovered parts of the projected cubic filter. Their
// weights sum to the smooth coverage and its complement in linear light.
vec2 limb_sample(LimbFilter edge,int index,out float weight){
 if(dot(edge.normal,edge.normal)<.5){
  weight=.25;
  return vec2(float(index&1),float(index>>1))*.5-.25;
 }
 float t=index==0?edge.cut:1.-edge.cut;
 weight=t*t*(3.-2.*t);
 float along=3.*limb_width*(1.-t)*(1.-t)/(3.-2.*t);
 return edge.normal*(index==0?-along:along);
}
vec3 solar_view(vec2 pixel,bool isolated){
 vec3 color=vec3(0);
 LimbFilter edge=LimbFilter(vec2(0.),-1.);
 int rays=1;
 for(int i=0;i<rays;++i){
  float weight=1.;
  vec2 offset=vec2(0.);
  if(i>0)offset=limb_sample(edge,i-1,weight);
  LimbFilter next;
  vec3 sample_color=shade(pixel+offset,i==0,isolated,next);
  if(i==0 && next.cut>=0.){edge=next;rays=dot(edge.normal,edge.normal)<.5?5:3;}
  color+=sample_color*weight;
 }
 return output_linear!=0?solar_hdr_tone(color):tone(color);
}
void main(){
 vec2 pixel=gl_FragCoord.xy-canvas_origin;
 // During a flight both exposures follow the *current* eye, orientation
 // and ephemeris. Fade in display-linear light after resolving occlusions
 // and antialiasing each view. One layer for all settled cameras.
 float overview=focus_enabled==0?1.:clamp(flight_overview,0.,1.);
 int layers=overview>0.&&overview<1.?2:1;
 vec3 display=vec3(0.);
 for(int layer=0;layer<layers;++layer){
  bool isolated=layer==0&&overview<1.;
  display+=solar_view(pixel,isolated)*(isolated?1.-overview:overview);
 }
 frag_color=vec4(output_linear!=0?display:pow(display,vec3(1./2.2)),1.);
}
