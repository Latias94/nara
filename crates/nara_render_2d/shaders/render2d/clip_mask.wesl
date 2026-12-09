struct Mask {
    x_axis: vec2<f32>,
    y_axis: vec2<f32>,
    translation: vec2<f32>,
    half_size: vec2<f32>,
    radius: f32,
    mode: u32,
    padding: vec2<u32>,
};

@group(0) @binding(0) var<uniform> mask: Mask;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let positions = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4(positions[index], 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) {
    let local = mat2x2(mask.x_axis, mask.y_axis) * position.xy + mask.translation;
    let q = abs(local) - (mask.half_size - mask.radius);
    let distance = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - mask.radius;
    if (distance <= 0.0) != (mask.mode == 2u) {
        discard;
    }
}
