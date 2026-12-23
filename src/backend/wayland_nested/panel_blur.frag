#version 100
//_DEFINES_
#ifdef EXTERNAL
#extension GL_OES_EGL_image_external : require
#endif
precision highp float;
#ifdef EXTERNAL
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif
uniform float alpha;
#ifdef DEBUG_FLAGS
uniform float tint;
#endif
varying vec2 v_coords;
uniform vec2 axis;
uniform vec4 shape;
uniform vec2 output_size;
uniform vec4 optics;

vec3 sample_band(vec2 uv, float offset) {
    // Do not let bilinear taps wrap to the opposite output edge.
    vec2 inset = 0.5 / output_size;
    return texture2D(tex, clamp(uv + axis * offset, inset, 1.0 - inset)).rgb;
}

void main() {
    // The blur passes use texture coordinates. The final card uses output
    // pixels for its rounded mask, independent of the host's GL origin.
    vec2 uv = v_coords;
    if (shape.z > 0.0) {
        vec2 half_size = shape.zw * 0.5;
        vec2 p = uv * output_size - shape.xy - half_size;
        float radius = min(axis.y, min(half_size.x, half_size.y));
        vec2 q = abs(p) - half_size + radius;
        float d = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - radius;
        float coverage = 1.0 - smoothstep(-1.0, 0.0, d);
        float bevel = smoothstep(-max(optics.z, 1.0), 0.0, d);
        uv += (p / half_size) * (bevel * optics.w) / output_size;
        vec2 inset = 0.5 / min(ceil(output_size * 0.25), vec2(1024.0));
        vec3 color = texture2D(tex, clamp(uv, inset, 1.0 - inset)).rgb;
        float luma = dot(color, vec3(0.2126, 0.7152, 0.0722));
        color = clamp(mix(vec3(luma), color, optics.x) * optics.y, 0.0, 1.0);
        gl_FragColor = vec4(color, 1.0) * (alpha * coverage);
        return;
    }
    // Symmetric bilinear taps on a reduced-size texture. The weights sum
    // to one, so even a bright uniform backdrop has no seams at the rim.
    vec3 rgb = sample_band(uv, 0.0) * 0.120;
    rgb += (sample_band(uv, 1.46) + sample_band(uv, -1.46)) * 0.216;
    rgb += (sample_band(uv, 3.42) + sample_band(uv, -3.42)) * 0.140;
    rgb += (sample_band(uv, 5.37) + sample_band(uv, -5.37)) * 0.061;
    rgb += (sample_band(uv, 7.33) + sample_band(uv, -7.33)) * 0.019;
    rgb += (sample_band(uv, 9.29) + sample_band(uv, -9.29)) * 0.004;
#ifdef DEBUG_FLAGS
    if (tint == 1.0) rgb = vec3(0.0, 0.2, 0.0) + rgb * 0.8;
#endif
    gl_FragColor = vec4(rgb, 1.0) * alpha;
}
