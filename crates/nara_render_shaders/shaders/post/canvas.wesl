import package::post::fullscreen::{fullscreen_position, canvas_pixel, canvas_linear};

@group(0) @binding(0) var world_canvas: texture_2d<f32>;
@group(0) @binding(1) var<uniform> physical_rect: vec4<f32>;
@group(0) @binding(2) var<uniform> clear_color: vec4<f32>;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let position = fullscreen_position(index);
    var output: VertexOutput;
    output.position = vec4(position, 0.0, 1.0);
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureLoad(world_canvas, canvas_pixel(input.position.xy, physical_rect, textureDimensions(world_canvas)), 0);
}

@fragment
fn fs_linear(input: VertexOutput) -> @location(0) vec4f {
    return canvas_linear(world_canvas,input.position.xy, physical_rect);
}

@fragment
fn fs_clear() -> @location(0) vec4<f32> {
    return clear_color;
}
