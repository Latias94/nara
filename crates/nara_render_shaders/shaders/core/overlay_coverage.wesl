import package::post::fullscreen::fullscreen_position;
@group(0) @binding(0) var overlay: texture_2d<f32>;
struct Coverage {
    @location(0) color: vec4f,
    @location(1) reactive: f32,
}
@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}
@fragment
fn fs_coverage(@builtin(position) pos: vec4f) -> Coverage {
    let color = textureLoad(overlay, vec2i(pos.xy), 0);
    return Coverage(color, clamp(color.a, 0.0, 1.0));
}
