import package::core::math::unit;
import package::pbr::bindings::{DrawData, REFLECTED_SKIN, REFLECTED_TRANSFORM, Vertex, instance_draws, view};
import package::pbr::hooks::{VertexDisplaceInput, vertex_displace};
import package::pbr::mesh::{clip_alpha, clip_lod, coverage_surface};
import package::pbr::morph::morph_vertex;
import package::pbr::relative_space::relative_translation;
import package::pbr::motion_view::{nara_motion_surface_delta, nara_motion_view};
import package::pbr::vertex::{AuxVertex, Varyings, mesh_varyings, projection_eye};

@group(0) @binding(19) var<storage, read> nara_motion_draws: array<DrawData>;
@group(0) @binding(20) var<storage, read> nara_motion_joints: array<mat4x4f>;

struct nara_motion_varyings {
    @invariant @builtin(position) position: vec4f,
    @location(0) world: vec3f,
    @location(1) normal: vec3f,
    @location(2) tangent: vec4f,
    @location(3) uv: vec4f,
    @location(4) color: vec4f,
    @location(5) @interpolate(flat) draw_surface: vec2u,
    @location(6) relative: vec3f,
    @location(9) @interpolate(flat) instance_custom: vec4f,
    @location(10) @interpolate(flat) instance_color: vec4f,
    @location(11) @interpolate(flat) indirect_lod_fade: f32,
    @if(MOTION_SAMPLE) @location(7) @interpolate(perspective, sample) current_clip: vec4f,
    @else @location(7) current_clip: vec4f,
    @if(MOTION_SAMPLE) @location(8) @interpolate(perspective, sample) previous_clip: vec4f,
    @else @location(8) previous_clip: vec4f,
};

fn nara_motion_skin(vertex: Vertex, draw: DrawData) -> mat4x4f {
    // Match pbr::skin's normalized weights and single-pose reflection encoding.
    if (draw.flags & REFLECTED_SKIN) != 0u {
        return nara_motion_joints[draw.skin_offset];
    }
    var blend = mat4x4f();
    var weight_sum = 0.0;
    for (var index = 0u; index < 4u; index += 1u) {
        let joint = vertex.joint_indices[index];
        let weight = vertex.weights[index];
        if weight > 0.0 && joint < draw.skin_count {
            blend += nara_motion_joints[draw.skin_offset + joint] * weight;
            weight_sum += weight;
        }
    }
    if weight_sum > 0.0 {
        return blend * (1.0 / weight_sum);
    }
    return mat4x4f(
        vec4f(1.0, 0.0, 0.0, 0.0), vec4f(0.0, 1.0, 0.0, 0.0),
        vec4f(0.0, 0.0, 1.0, 0.0), vec4f(0.0, 0.0, 0.0, 1.0),
    );
}

struct nara_motion_local {
    @location(12) position: vec3f,
    @location(13) normal: vec3f,
    @location(14) tangent: vec4f,
};

fn nara_motion_previous(base: Vertex, baked: bool, vertex_index: u32, current: Varyings, draw: DrawData, aux: AuxVertex, has_aux: bool) -> vec4f {
    if draw.skin_offset == 0xfffffffeu {
        return vec4f(0.0);
    }
    if draw.skin_offset == 0xffffffffu {
        // Newly visible meshes use their current deformed pose with the previous camera.
        return view.prev_world_to_clip * vec4f(current.relative, 1.0);
    }
    var local = base.position;
    var normal = base.normal;
    var local_tangent = base.tangent.xyz;
    var handedness = base.tangent.w;
    let rows = draw.world_from_local_rows;
    let model = transpose(mat4x4f(rows[0], rows[1], rows[2], vec4f(0.0, 0.0, 0.0, 1.0)));
    let material_origin = nara_motion_view.previous_material_origin.xyz;
    let translation_low = vec3f(draw.local_from_world_rows[0].w, draw.local_from_world_rows[1].w, draw.local_from_world_rows[2].w);
    let translation = relative_translation(model[3].xyz, material_origin, translation_low);
    var tangent = (model * vec4f(local_tangent, 0.0)).xyz;
    if !baked {
        let vertex = morph_vertex(base, vertex_index, draw.morph);
        let pose = nara_motion_skin(vertex, draw);
        local = (pose * vec4f(vertex.position, 1.0)).xyz;
        let a = cross(pose[1].xyz, pose[2].xyz);
        let b = cross(pose[2].xyz, pose[0].xyz);
        let c = cross(pose[0].xyz, pose[1].xyz);
        let skin_sign = select(1.0, -1.0, (draw.flags & REFLECTED_SKIN) != 0u);
        normal = (mat3x3f(a, b, c) * vertex.normal) * skin_sign;
        tangent = (model * pose * vec4f(vertex.tangent.xyz, 0.0)).xyz;
        local_tangent = (pose * vec4f(vertex.tangent.xyz, 0.0)).xyz;
        handedness *= skin_sign;
    }
    let world_offset = (model * vec4f(local, 0.0)).xyz;
    let relative = world_offset + translation;
    let model_sign = select(1.0, -1.0, (draw.flags & REFLECTED_TRANSFORM) != 0u);
    let wind_motion = nara_motion_view.previous_globals.wind_motion;
    let local_normal = unit(normal, vec3f(0.0));
    // History follows the submitted palette in binding 20. morph.w holds the submitted slot.
    var custom = vec4f(0.0);
    var tint = vec4f(1.0);
    let history = nara_motion_view.first_instance_and_reset.w;
    // Ordinary draws can follow the last displaced slot in this view.
    if history != 0u && history - 1u + draw.morph.w / 2u < arrayLength(&nara_motion_joints) {
        let pair = nara_motion_joints[history - 1u + draw.morph.w / 2u];
        let column = (draw.morph.w % 2u) * 2u;
        custom = pair[column];
        tint = pair[column + 1u];
    }
    let displaced = vertex_displace(VertexDisplaceInput(
        local, local_normal, vec4f(unit(local_tangent, vec3f(0.0)), handedness),
        relative, model[3].xyz + (translation_low + world_offset),
        unit((draw.local_from_world_rows * normal).xyz, vec3f(0.0)),
        vec4f(unit(tangent, vec3f(0.0)), handedness * model_sign),
        base.uv0, base.uv1, base.color, vertex_index, draw.morph.w,
        custom, tint, wind_motion.z, nara_motion_view.previous_globals.wind, wind_motion,
        nara_motion_view.previous_globals.wind_tile.xy + relative.xz / max(wind_motion.y, 0.001),
        select(vec4f(local_normal, 1.0), aux.normal_thickness, has_aux),
        aux.motion_accumulation, aux.cluster_flags,
        translation, model[0].xyz, model[1].xyz, model[2].xyz, false, true, projection_eye(nara_motion_view.previous_clip, translation),
    ));
    return nara_motion_view.previous_clip * vec4f(relative + displaced.world_offset, 1.0);
}

@vertex
fn nara_motion_vs(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> nara_motion_varyings {
    return nara_motion_vertex(base, base, false, vertex_index, instance_draws[instance], instance, 0.0, AuxVertex(), false);
}

@vertex
fn nara_motion_vs_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> nara_motion_varyings {
    return nara_motion_vertex(base, base, false, vertex_index, instance_draws[instance], instance, 0.0, aux, true);
}

// Replay is appended to both PBR and MToon bases. Keep the optional surface
// override independent from the LOD byte used by color + velocity MRT.
fn nara_motion_indirect_surface(base: u32, packed: u32) -> u32 {
    let index = packed & 0x00ffffffu;
    let surface = select(base, index - 1u, index != 0u);
    return surface | select(0u, packed & 0xff000000u, view.reflection_view.z == 7u);
}

@vertex
fn nara_motion_vs_indirect(base: Vertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> nara_motion_varyings {
    var out = nara_motion_vertex(base, base, false, vertex_index, slot_data.x, slot_data.y, bitcast<f32>(slot_data.z), AuxVertex(), false);
    out.draw_surface.y = nara_motion_indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@vertex
fn nara_motion_vs_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> nara_motion_varyings {
    var out = nara_motion_vertex(base, base, false, vertex_index, slot_data.x, slot_data.y, bitcast<f32>(slot_data.z), aux, true);
    out.draw_surface.y = nara_motion_indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

fn nara_motion_prior(base: Vertex, prior: nara_motion_local) -> Vertex {
    var vertex = base;
    vertex.position = prior.position;
    vertex.normal = prior.normal;
    vertex.tangent = prior.tangent;
    return vertex;
}

@vertex
fn nara_motion_vs_deformed(base: Vertex, prior: nara_motion_local, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> nara_motion_varyings {
    return nara_motion_vertex(base, nara_motion_prior(base, prior), false, vertex_index, instance_draws[instance], instance, 0.0, AuxVertex(), false);
}

@vertex
fn nara_motion_vs_history(base: Vertex, prior: nara_motion_local, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> nara_motion_varyings {
    return nara_motion_vertex(base, nara_motion_prior(base, prior), true, vertex_index, instance_draws[instance], instance, 0.0, AuxVertex(), false);
}

@vertex
fn nara_motion_vs_aux_deformed(base: Vertex, aux: AuxVertex, prior: nara_motion_local, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> nara_motion_varyings {
    return nara_motion_vertex(base, nara_motion_prior(base, prior), false, vertex_index, instance_draws[instance], instance, 0.0, aux, true);
}

@vertex
fn nara_motion_vs_aux_history(base: Vertex, aux: AuxVertex, prior: nara_motion_local, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> nara_motion_varyings {
    return nara_motion_vertex(base, nara_motion_prior(base, prior), true, vertex_index, instance_draws[instance], instance, 0.0, aux, true);
}

fn nara_motion_vertex(base: Vertex, prior: Vertex, baked: bool, vertex_index: u32, draw_slot: u32, instance: u32, indirect_lod_fade: f32, aux: AuxVertex, has_aux: bool) -> nara_motion_varyings {
    let current = mesh_varyings(base, vertex_index, draw_slot, view.world_to_clip, view.camera_world_origin.xyz, aux, has_aux, false);
    var previous_clip = vec4f(0.0);
    if nara_motion_view.first_instance_and_reset.y == 0u {
        let previous = nara_motion_draws[instance - nara_motion_view.first_instance_and_reset.x];
        previous_clip = nara_motion_previous(prior, baked, vertex_index, current, previous, aux, has_aux);
    }
    return nara_motion_varyings(
        current.position, current.world, current.normal, current.tangent, current.uv,
        current.color, current.draw_surface, current.relative, current.instance_custom, current.instance_color,
        indirect_lod_fade,
        nara_motion_view.current_clip * vec4f(current.relative, 1.0),
        previous_clip,
    );
}

fn nara_motion_coverage(input: nara_motion_varyings) -> Varyings {
    return Varyings(input.position, input.world, input.normal, input.tangent, input.uv,
        input.color, input.draw_surface, input.relative, input.instance_custom, input.instance_color,
        input.indirect_lod_fade);
}

fn nara_motion_velocity(input: nara_motion_varyings) -> vec2f {
    return nara_motion_surface_delta(input.current_clip.xy / input.current_clip.w, input.previous_clip);
}

@fragment
fn nara_motion_fs_opaque(input: nara_motion_varyings) -> @location(0) vec4f {
    return vec4f(nara_motion_velocity(input), 0.0, 0.0);
}

@fragment
fn nara_motion_fs_mask(input: nara_motion_varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(nara_motion_coverage(input), front));
    return vec4f(nara_motion_velocity(input), 0.0, 0.0);
}

@fragment
fn nara_motion_fs_opaque_lod(input: nara_motion_varyings) -> @location(0) vec4f {
    clip_lod(nara_motion_coverage(input));
    return vec4f(nara_motion_velocity(input), 0.0, 0.0);
}

@fragment
fn nara_motion_fs_mask_lod(input: nara_motion_varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let coverage = nara_motion_coverage(input);
    clip_alpha(coverage_surface(coverage, front));
    clip_lod(coverage);
    return vec4f(nara_motion_velocity(input), 0.0, 0.0);
}
