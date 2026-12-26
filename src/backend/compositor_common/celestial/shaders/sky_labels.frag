#version 330 core
uniform sampler2D atlas;
in vec2 tex;
flat in vec4 ink;
out vec4 frag_color;
void main() {
    vec2 d = 1.8/vec2(textureSize(atlas,0));
    float a = texture(atlas,tex).a;
    float shadow = texture(atlas,tex+vec2(d.x,d.y)).a
                 + texture(atlas,tex+vec2(-d.x,d.y)).a
                 + texture(atlas,tex-vec2(d.x,d.y)).a
                 + texture(atlas,tex+vec2(d.x,-d.y)).a;
    // Premultiplied, with a dark halo only around the glyph strokes.
    frag_color = vec4(ink.rgb*a,a+(1.0-a)*min(0.88,shadow*0.42))*ink.a;
}
