import package::post::fullscreen::fullscreen_position;
import package::post::sanitize::sanitize_post_color;

@group(0) @binding(0) var source: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment
fn fs_downsample(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let size = textureDimensions(source);
    let ratio = vec2f(size) / vec2f(max(size >> vec2u(1), vec2u(1)));
    let begin = floor(position.xy) * ratio;
    let end = min(begin + ratio, vec2f(size));
    var sum = vec4f(0.0);
    var weight_sum = 0.0;
    for (var y = i32(floor(begin.y)); y < i32(ceil(end.y)); y += 1) {
        let wy = min(end.y, f32(y + 1)) - max(begin.y, f32(y));
        for (var x = i32(floor(begin.x)); x < i32(ceil(end.x)); x += 1) {
            let wx = min(end.x, f32(x + 1)) - max(begin.x, f32(x));
            let weight = wx * wy;
            sum += sanitize_post_color(textureLoad(source, vec2i(x, y), 0), 0.0) * weight;
            weight_sum += weight;
        }
    }
    return sum / max(weight_sum, 1e-6);
}
