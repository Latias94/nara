import package::core::color::linear_to_srgb;
import package::post::fullscreen::fullscreen_position;

@group(0) @binding(0) var source: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment
fn fs_present(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = textureLoad(source, vec2i(position.xy), 0);
    return vec4f(linear_to_srgb(color.rgb), color.a);
}
