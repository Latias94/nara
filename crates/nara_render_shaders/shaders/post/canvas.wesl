import package::post::fullscreen::fullscreen_position;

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
    let size = textureDimensions(world_canvas);
    let span = physical_rect.zw - physical_rect.xy;
    let scaled = (input.position.xy - physical_rect.xy) * vec2f(size);
    // Correct reciprocal rounding at exact texel boundaries, including downscales.
    let lower = floor(scaled / span);
    let texel = lower + select(vec2f(0.0), vec2f(1.0), (lower + 1.0) * span <= scaled)
                      - select(vec2f(0.0), vec2f(1.0), lower * span > scaled);
    let pixel = clamp(vec2i(texel), vec2i(0), vec2i(size) - 1);
    return textureLoad(world_canvas, pixel, 0);
}

// Interpolate premultiplied texels in linear light, including at fractional fit scales.
@fragment
fn fs_linear(input: VertexOutput) -> @location(0) vec4f {
    let size = textureDimensions(world_canvas);
    let uv = (input.position.xy - physical_rect.xy) / (physical_rect.zw - physical_rect.xy);
    let p = uv * vec2f(size) - 0.5;
    let base = vec2i(floor(p));
    let last = vec2i(size) - 1;
    let lo = clamp(base, vec2i(0), last);
    let hi = clamp(base + 1, vec2i(0), last);
    let w = fract(p);
    let top = mix(textureLoad(world_canvas, lo, 0), textureLoad(world_canvas, vec2i(hi.x, lo.y), 0), w.x);
    let bottom = mix(textureLoad(world_canvas, vec2i(lo.x, hi.y), 0), textureLoad(world_canvas, hi, 0), w.x);
    return mix(top, bottom, w.y);
}

@fragment
fn fs_clear() -> @location(0) vec4<f32> {
    return clear_color;
}
