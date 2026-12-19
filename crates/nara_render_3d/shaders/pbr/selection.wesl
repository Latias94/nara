struct Draw { clip: mat4x4f, skin: vec4u }
struct Vertex { @builtin(position) clip: vec4f, @location(0) coverage: f32 }
@group(0) @binding(0) var<storage, read> draws: array<Draw>;
@group(0) @binding(1) var<storage, read> joints: array<mat4x4f>;

fn transform_vertex(draw: Draw, position: vec3f, ids: vec4u, weights: vec4f) -> Vertex {
    let bind = vec4f(position, 1.0);
    var p = bind;
    if draw.skin.y > 0u {
        for (var i = 0u; i < 4u; i++) {
            if ids[i] < draw.skin.y {
                p += weights[i] * (joints[draw.skin.x + ids[i]] * bind - bind);
            }
        }
    }
    return Vertex(draw.clip * p, f32(draw.skin.z));
}

@vertex fn vs(@location(0) position: vec3f, @location(6) ids: vec4u,
              @location(7) weights: vec4f, @builtin(instance_index) index: u32) -> Vertex {
    return transform_vertex(draws[index], position, ids, weights);
}

@fragment fn fs(vertex: Vertex) -> @location(0) vec4f {
    return vec4f(vertex.coverage, 0.0, 0.0, 1.0);
}

struct Cutout { u: vec4f, v: vec4f, factors: vec4f }
struct MaskVertex {
    @builtin(position) clip: vec4f,
    @location(0) coverage: f32,
    @location(1) uv: vec2f,
    @location(2) alpha_cutoff: vec2f,
}
@group(1) @binding(0) var<storage, read> cutouts: array<Cutout>;
@group(1) @binding(1) var base_image: texture_2d<f32>;
@group(1) @binding(2) var base_sampler: sampler;

@vertex fn vs_mask(@location(0) position: vec3f, @location(3) uv0: vec2f,
                   @location(4) uv1: vec2f, @location(5) color: vec4f,
                   @location(6) ids: vec4u, @location(7) weights: vec4f,
                   @builtin(instance_index) index: u32) -> MaskVertex {
    let draw = draws[index];
    let vertex = transform_vertex(draw, position, ids, weights);
    let mask = cutouts[draw.skin.w - 1u];
    let raw_uv = vec3f(select(uv0, uv1, mask.factors.z > 0.0), 1.0);
    let uv = vec2f(dot(mask.u.xyz, raw_uv), dot(mask.v.xyz, raw_uv));
    let alpha = mask.factors.x * select(1.0, color.a, mask.factors.w > 0.0);
    return MaskVertex(vertex.clip, vertex.coverage, uv, vec2f(alpha, mask.factors.y));
}

@fragment fn fs_mask(vertex: MaskVertex) -> @location(0) vec4f {
    let alpha = vertex.alpha_cutoff.x * textureSample(base_image, base_sampler, vertex.uv).a;
    if alpha < vertex.alpha_cutoff.y {
        discard;
    }
    return vec4f(vertex.coverage, 0.0, 0.0, 1.0);
}
