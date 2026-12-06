@group(0) @binding(0) var color: texture_2d<f32>;
@group(0) @binding(1) var depth: texture_depth_2d;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let points = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return vec4f(points[index], 0.0, 1.0);
}

@fragment
fn fs_color(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureLoad(color, vec2i(position.xy), 0);
}

@fragment
fn fs_depth(@builtin(position) position: vec4f) -> @location(0) u32 {
    // Bit-preserving readback from the Depth32Float graph attachment.
    return bitcast<u32>(textureLoad(depth, vec2i(position.xy), 0));
}

@fragment
fn fs_normal(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let normal = textureLoad(color, vec2i(position.xy), 0);
    return select(vec4f(0.0), vec4f(normal.xyz * 0.5 + 0.5, 1.0), normal.w > 0.0);
}
