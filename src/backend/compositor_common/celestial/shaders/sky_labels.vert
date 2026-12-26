#version 330 core
// One instanced strip per visible name. Coordinates are in the shared canvas,
// so a repair or a second monitor never reflows the labels.
uniform vec4 labels[24]; // canvas x, y, atlas tile, opacity
uniform vec2 canvas_origin;
uniform vec2 screen;
uniform vec2 tile_size;
uniform sampler2D atlas;
uniform float scale;
uniform int field_count;
out vec2 tex;
flat out vec4 ink;
void main() {
    vec4 label = labels[gl_InstanceID];
    vec2 corner = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    vec2 pixel = canvas_origin + label.xy + (corner - 0.5)*tile_size*scale;
    gl_Position = vec4(2.0*pixel/screen - 1.0, 0.0, 1.0);
    vec2 grid = vec2(textureSize(atlas,0))/tile_size;
    vec2 tile = vec2(mod(label.z,grid.x),floor(label.z/grid.x));
    tex = (tile+vec2(corner.x,1.0-corner.y))/grid;
    vec3 tint = int(label.z)<field_count ? vec3(0.56,0.88,1.0) : vec3(0.83,0.88,1.0);
    ink = vec4(tint,label.w);
}
