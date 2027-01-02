struct LayerParams {
    tint: vec4f,
    flags: vec4f, // x > 0.5 => sample layer_normal, else flat tangent normal (0.5, 0.5, 1.0)
}

@group(0) @binding(0) var<storage, read> layer_params: array<LayerParams>;
@group(1) @binding(0) var layer_albedo: texture_2d<f32>;
@group(1) @binding(1) var layer_normal: texture_2d<f32>;
@group(1) @binding(2) var layer_sampler: sampler;

struct VertexOut {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) @interpolate(flat) index: u32,
}

@vertex fn vs_fullscreen(
    @builtin(vertex_index) vertex: u32,
    @builtin(instance_index) instance: u32,
) -> VertexOut {
    let pos = array<vec2f, 3>(
        vec2f(-1.0, -1.0),
        vec2f(3.0, -1.0),
        vec2f(-1.0, 3.0),
    )[vertex];
    let uv = vec2f(pos.x * 0.5 + 0.5, 0.5 - pos.y * 0.5);
    return VertexOut(vec4f(pos, 0.0, 1.0), uv, instance);
}

@fragment fn fs_albedo(v: VertexOut) -> @location(0) vec4f {
    let p = layer_params[v.index];
    let c = textureSampleLevel(layer_albedo, layer_sampler, v.uv, 0.0);
    return vec4f(c.rgb * p.tint.rgb, c.a * p.tint.a);
}

@fragment fn fs_normal(v: VertexOut) -> @location(0) vec4f {
    let p = layer_params[v.index];
    let alpha = textureSampleLevel(layer_albedo, layer_sampler, v.uv, 0.0).a * p.tint.a;
    if alpha <= 0.0 {
        discard;
    }
    var n = vec3f(0.5, 0.5, 1.0);
    if p.flags.x > 0.5 {
        n = textureSampleLevel(layer_normal, layer_sampler, v.uv, 0.0).rgb;
    }
    return vec4f(n, alpha);
}
