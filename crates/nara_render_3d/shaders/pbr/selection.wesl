import package::core::math::unit;
import package::pbr::bindings::{SHARP_BILINEAR, USE_VERTEX_COLORS, VERTEX_ALPHA_AS_AO};
import package::pbr::fragment::{TextureCoordinates, sample_material, sharp_bilinear_uv};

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

struct Cutout { u: vec4f, v: vec4f, alpha_cutoff: vec2f, uv1: u32, flags: u32, model: mat4x4f, phase_u: vec4f, phase_v: vec4f }
struct MaskVertex {
    @builtin(position) clip: vec4f,
    @location(0) coverage: f32,
    @location(1) uv: vec2f,
    @location(2) alpha_cutoff: vec2f,
    @location(3) @interpolate(flat) flags: u32,
}
@group(1) @binding(0) var<storage, read> cutouts: array<Cutout>;
@group(1) @binding(1) var base_image: texture_2d<f32>;
@group(1) @binding(2) var base_sampler: sampler;

fn coverage_alpha(mask: Cutout, color: vec4f) -> f32 {
    let use_alpha = (mask.flags & (USE_VERTEX_COLORS | VERTEX_ALPHA_AS_AO)) == USE_VERTEX_COLORS;
    return mask.alpha_cutoff.x * select(1.0, color.a, use_alpha);
}

@vertex fn vs_mask(@location(0) position: vec3f, @location(3) uv0: vec2f,
                   @location(4) uv1: vec2f, @location(5) color: vec4f,
                   @location(6) ids: vec4u, @location(7) weights: vec4f,
                   @builtin(instance_index) index: u32) -> MaskVertex {
    let draw = draws[index];
    let vertex = transform_vertex(draw, position, ids, weights);
    let mask = cutouts[draw.skin.w - 1u];
    let raw_uv = vec3f(select(uv0, uv1, mask.uv1 != 0u), 1.0);
    let uv = vec2f(dot(mask.u.xyz, raw_uv), dot(mask.v.xyz, raw_uv));
    let alpha = coverage_alpha(mask, color);
    return MaskVertex(vertex.clip, vertex.coverage, uv, vec2f(alpha, mask.alpha_cutoff.y), mask.flags);
}

fn sample_alpha(uv: vec2f, dx: vec2f, dy: vec2f, flags: u32) -> f32 {
    var coord = TextureCoordinates(uv, dx, dy, 0.0, 1.0);
    if (flags & SHARP_BILINEAR) != 0u {
        coord.uv = sharp_bilinear_uv(coord, vec2f(textureDimensions(base_image, 0)));
    }
    return sample_material(base_image, base_sampler, coord).a;
}

@fragment fn fs_mask(vertex: MaskVertex) -> @location(0) vec4f {
    let dx = dpdx(vertex.uv);
    let dy = dpdy(vertex.uv);
    let alpha = vertex.alpha_cutoff.x * sample_alpha(vertex.uv, dx, dy, vertex.flags);
    if alpha < vertex.alpha_cutoff.y {
        discard;
    }
    return vec4f(vertex.coverage, 0.0, 0.0, 1.0);
}

struct ProjectedVertex {
    @builtin(position) clip: vec4f,
    @location(0) coverage: f32,
    @location(1) relative: vec3f,
    @location(7) @interpolate(flat) phase_u: vec3f,
    @location(8) @interpolate(flat) phase_v: vec3f,
    @location(2) normal: vec3f,
    @location(3) alpha_cutoff: vec2f,
    @location(4) @interpolate(flat) u: vec4f,
    @location(5) @interpolate(flat) v: vec4f,
    @location(6) @interpolate(flat) flags: u32,
}

// Match the stock skin's normalized blend and bind-pose fallback.
fn mask_pose(draw: Draw, ids: vec4u, weights: vec4f) -> mat4x4f {
    var blend = mat4x4f();
    var total = 0.0;
    for (var i = 0u; i < 4u; i++) {
        if weights[i] > 0.0 && ids[i] < draw.skin.y {
            blend += joints[draw.skin.x + ids[i]] * weights[i];
            total += weights[i];
        }
    }
    if total > 0.0 {
        return blend * (1.0 / total);
    }
    return mat4x4f(vec4f(1, 0, 0, 0), vec4f(0, 1, 0, 0),
                   vec4f(0, 0, 1, 0), vec4f(0, 0, 0, 1));
}

@vertex fn vs_projected(@location(0) position: vec3f, @location(1) normal: vec3f,
                        @location(5) color: vec4f, @location(6) ids: vec4u,
                        @location(7) weights: vec4f,
                        @builtin(instance_index) index: u32) -> ProjectedVertex {
    let draw = draws[index];
    let mask = cutouts[draw.skin.w - 1u];
    let pose = mask_pose(draw, ids, weights);
    let local = pose * vec4f(position, 1.0);
    let model = mask.model * pose;
    // Cofactors are proportional to inverse-transpose. Reflection signs
    // cancel in the absolute projection weights, including for skinned draws.
    let cofactors = mat3x3f(cross(model[1].xyz, model[2].xyz),
                            cross(model[2].xyz, model[0].xyz),
                            cross(model[0].xyz, model[1].xyz));
    let alpha = coverage_alpha(mask, color);
    return ProjectedVertex(draw.clip * local, f32(draw.skin.z), (mask.model * vec4f(local.xyz, 0.0)).xyz,
                           mask.phase_u.xyz, mask.phase_v.xyz,
                           unit(cofactors * normal, vec3f(0.0)), vec2f(alpha, mask.alpha_cutoff.y),
                           mask.u, mask.v, mask.flags);
}

fn project(vertex: ProjectedVertex, p: vec3f, axis: u32, offset: f32) -> vec2f {
    let pair = vec2f(p[(axis + 1u) % 3u], p[(axis + 2u) % 3u]);
    let uv = pair * vertex.u.w;
    return vec2f(dot(vertex.u.xy, uv), dot(vertex.v.xy, uv))
        + vec2f(vertex.phase_u[axis], vertex.phase_v[axis]) * offset;
}

@fragment fn fs_projected(vertex: ProjectedVertex) -> @location(0) vec4f {
    let dx = dpdx(vertex.relative);
    let dy = dpdy(vertex.relative);
    let geometric = unit(cross(dy, dx), vec3f(0.0, 1.0, 0.0));
    let n = unit(vertex.normal, geometric);
    let w = pow(abs(n), vec3f(vertex.v.w));
    let weights = w / dot(w, vec3f(1.0));
    var alpha = 0.0;
    for (var axis = 0u; axis < 3u; axis++) {
        let uv = project(vertex, vertex.relative, axis, 1.0);
        let gx = project(vertex, dx, axis, 0.0);
        let gy = project(vertex, dy, axis, 0.0);
        alpha += weights[axis] * sample_alpha(uv, gx, gy, vertex.flags);
    }
    if alpha * vertex.alpha_cutoff.x < vertex.alpha_cutoff.y {
        discard;
    }
    return vec4f(vertex.coverage, 0.0, 0.0, 1.0);
}

