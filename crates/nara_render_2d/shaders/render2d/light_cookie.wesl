@group(0) @binding(0) var source: texture_2d<f32>;

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> Vertex {
    let corner = array<vec2f, 3>(vec2f(0, 0), vec2f(2, 0), vec2f(0, 2))[index];
    return Vertex(vec4f(corner * vec2f(2, -2) + vec2f(-1, 1), 0, 1), corner);
}

fn copy_padded(input: Vertex) -> vec4f {
    // Fullscreen UV spans the padded destination viewport. Clamp its one-pixel border
    // before resampling the source so resized tiles still replicate their edge texels.
    let padded = round(1.0 / abs(vec2f(dpdx(input.uv.x), dpdy(input.uv.y))));
    let interior = padded - 2.0;
    let cell = clamp(floor(input.uv * padded) - 1.0, vec2f(0.0), interior - 1.0);
    let extent = vec2f(textureDimensions(source));
    let position = clamp((cell + 0.5) * extent / interior - 0.5, vec2f(0.0), extent - 1.0);
    let low = vec2i(floor(position));
    let high = min(low + 1, vec2i(extent) - 1);
    let weight = fract(position);
    let top = mix(textureLoad(source, low, 0), textureLoad(source, vec2i(high.x, low.y), 0), weight.x);
    let bottom = mix(textureLoad(source, vec2i(low.x, high.y), 0), textureLoad(source, high, 0), weight.x);
    return mix(top, bottom, weight.y);
}

@fragment
fn fs_straight(input: Vertex) -> @location(0) vec4f {
    return copy_padded(input);
}

@fragment
fn fs_premultiplied(input: Vertex) -> @location(0) vec4f {
    let color = copy_padded(input);
    let rgb = select(vec3f(0.0), color.rgb / max(color.a, 1e-10), color.a > 0.0);
    return vec4f(rgb, color.a);
}
