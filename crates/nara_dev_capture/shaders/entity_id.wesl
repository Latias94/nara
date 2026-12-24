// A nonzero token identifies the winning draw until CPU readback resolves it
// to a stable entity ID. Mask and blend cutoffs apply to every attachment.
struct Varyings {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) normal: vec3f,
    @location(2) tint: vec4f,
    @location(3) @interpolate(flat) cutoff: f32,
    @location(4) @interpolate(flat) id: u32,
    @location(5) @interpolate(flat) flags: u32,
}
struct Outputs {
    @location(0) color: vec4f,
    @location(1) normal: vec4f,
    @location(2) id: u32,
}
@group(0) @binding(0) var base_color: texture_2d<f32>;
@group(0) @binding(1) var base_sampler: sampler;

@vertex
fn vs(@location(0) position: vec4f, @location(1) uv: vec2f,
      @location(2) normal: vec3f, @location(3) tint: vec4f,
      @location(4) cutoff: f32, @location(5) id: u32, @location(6) flags: u32) -> Varyings {
    return Varyings(position, uv, normal, tint, cutoff, id, flags);
}

@fragment
fn fs(v: Varyings, @builtin(front_facing) front: bool) -> Outputs {
    let texel = textureSample(base_color, base_sampler, v.uv);
    let alpha = texel.a * v.tint.a;
    if (alpha < v.cutoff || (!front && (v.flags & 1u) != 0u)) { discard; }
    let opacity = select(1.0, alpha, (v.flags & 2u) != 0u);
    let straight = select(texel.rgb, texel.rgb / max(texel.a, 0.00001), (v.flags & 4u) != 0u);
    // Both source-over and additive pipelines consume alpha-weighted RGB.
    let color = vec4f(straight * v.tint.rgb * opacity, opacity);
    let normal = normalize(v.normal) * 0.5 + 0.5;
    return Outputs(color, vec4f(normal, 1.0), v.id);
}
