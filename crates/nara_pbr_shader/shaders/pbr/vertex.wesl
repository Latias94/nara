import package::core::math::{unit};
import package::pbr::bindings::{
    REFLECTED_SKIN, REFLECTED_TRANSFORM, Vertex, appearances, draws, view,
    SURFACE_MASK, SHADING_LOD_LEVEL, SHADING_SHADOW_CASCADES, SHADING_CLUSTER_DENSITY,
    cascade_color_with_near, density_color, debug_form,
};
@if(PBR_LIT) import package::pbr::bindings::cluster_words;
@if(PBR_LIT) import package::pbr::cluster_grid::{cluster_cell, cluster_table_start};
import package::pbr::relative_space::{relative_eye, relative_translation};
import package::pbr::hooks::{VertexDisplaceInput, vertex_displace};
import package::pbr::morph::morph_vertex;
import package::pbr::skin::{skin};

fn camera_eye_relative() -> vec4f {
    return relative_eye(view.clip_to_world);
}

fn toward_camera(relative: vec3f) -> vec3f {
    return select(-view.forward.xyz, camera_eye_relative().xyz - relative, view.eye.w != 0.0);
}

// Inverse rows carry translation residuals in w. Only xyz transforms directions.
fn local_direction(draw_index: u32, direction: vec3f) -> vec3f {
    let rows = draws[draw_index].local_from_world_rows;
    let inverse = transpose(mat3x3f(rows[0].xyz, rows[1].xyz, rows[2].xyz));
    return unit(inverse * unit(direction, vec3f(0.0, 0.0, 1.0)), vec3f(0.0, 0.0, 1.0));
}

// Solve clip.x = clip.y = clip.w = 0 for a perspective eye. The
// translation is already relative to the projection origin in both frames.
fn projection_eye(projection: mat4x4f, translation: vec3f) -> vec4f {
    let rows = transpose(projection);
    let a = rows[0];
    let b = rows[1];
    let c = rows[3];
    let axis = cross(a.xyz, b.xyz);
    let det = dot(axis, c.xyz);
    if det == 0.0 {
        return vec4f(unit(select(-axis, axis, dot(axis, rows[2].xyz) > 0.0), vec3f(0.0,0.0,1.0)), 0.0);
    }
    let eye = -(cross(b.xyz, c.xyz)*a.w + cross(c.xyz, a.xyz)*b.w + axis*c.w) / det;
    return vec4f(eye - translation, 1.0);
}

struct AuxVertex {
    @location(9) normal_thickness: vec4f,
    @location(10) motion_accumulation: vec4f,
    @location(11) cluster_flags: vec2u,
};

struct Varyings {
    @invariant @builtin(position) position: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv: vec4<f32>,
    @location(4) color: vec4<f32>,
    @location(5) @interpolate(flat) draw_surface: vec2u,
    @location(6) relative: vec3f, // Camera-relative for hooks, projection-relative otherwise.
    // A custom storage binding can fill the eighth fragment slot. Fetch both values in the vertex stage.
    @location(9) @interpolate(flat) instance_custom: vec4f,
    @location(10) @interpolate(flat) instance_color: vec4f,
    @location(11) @interpolate(flat) indirect_lod_fade: f32,
};

// The low 24 bits remain a one-based override (zero inherits the draw surface).
fn indirect_surface(base: u32, packed: u32) -> u32 {
    let index = packed & SURFACE_MASK;
    let surface = select(base, index - 1u, index != 0u);
    return surface | select(0u, packed & ~SURFACE_MASK, view.reflection_view.z == SHADING_LOD_LEVEL);
}

fn debug_color(input: Varyings, normal: vec3f, indirect_bits: u32) -> vec3f {
    let mode = view.reflection_view.z;
    if mode == SHADING_SHADOW_CASCADES {
        let depth = dot(vec4f(input.relative, 1.0), view.shadow_depth_axis);
        return cascade_color_with_near(view.shadow_splits, view.camera_world_origin.w, depth) * debug_form(normal);
    }
    if mode == SHADING_CLUSTER_DENSITY {
        var count = 0u;
        @if(PBR_LIT) if view.counts.x > view.counts.w || view.decal_view.x != 0u {
            let cell = cluster_cell(input.position.xy, input.relative, view.cluster);
            if view.counts.x > view.counts.w {
                count = cluster_words[cell + 1u] - cluster_words[cell];
            }
            if view.decal_view.x != 0u {
                let index = cluster_table_start(view.decal_view.x) + cell;
                count += cluster_words[index + 1u] - cluster_words[index];
            }
        }
        return density_color(count);
    }
    let draw = draws[input.draw_surface.x];
    let lod_debug_bits = select((draw.flags >> 7u) & 7u, indirect_bits, indirect_bits != 0u);
    let palette = array<vec3f, 4>(vec3f(0.04, 0.92, 0.12), vec3f(0.98, 0.90, 0.04),
        vec3f(1.0, 0.31, 0.02), vec3f(0.98, 0.035, 0.025));
    let color = select(palette[lod_debug_bits & 3u], vec3f(0.95, 0.15, 0.90), (lod_debug_bits & 4u) != 0u);
    let fading = input.indirect_lod_fade != 0.0 || bitcast<f32>(draw.morph.w) != 0.0;
    let stripe = fract((input.position.x + input.position.y) / 10.0) < 0.4;
    return color * debug_form(normal) * select(1.0, 0.72, fading && stripe);
}

fn mesh_varyings(base: Vertex, vertex_index: u32, draw_index: u32, projection: mat4x4f, origin: vec3f, aux: AuxVertex, has_aux: bool, is_shadow_pass: bool) -> Varyings {
    return mesh_varyings_with_wind(base, vertex_index, draw_index, projection, origin, aux, has_aux, is_shadow_pass, false);
}

fn mesh_varyings_with_wind(base: Vertex, vertex_index: u32, draw_index: u32, projection: mat4x4f, origin: vec3f, aux: AuxVertex, has_aux: bool, is_shadow_pass: bool, freeze_wind: bool) -> Varyings {
    let draw = draws[draw_index];
    let appearance = appearances[draw_index];
    let vertex = morph_vertex(base, vertex_index, draw.morph);
    let pose = skin(vertex, draw);
    let local = pose * vec4(vertex.position, 1.0);
    let rows = draw.world_from_local_rows;
    let world_from_local = transpose(mat4x4f(rows[0], rows[1], rows[2], vec4f(0.0, 0.0, 0.0, 1.0)));
    // Rebase the translation before adding local vertices, preserving small triangles at large origins.
    let translation_low = vec3f(draw.local_from_world_rows[0].w, draw.local_from_world_rows[1].w, draw.local_from_world_rows[2].w);
    let translation = relative_translation(world_from_local[3].xyz, origin, translation_low);
    let world_offset = (world_from_local * vec4(local.xyz, 0.0)).xyz;
    let relative = world_offset + translation;
    // Use the camera basis for the hook inputs in every pass, even if the shadow
    // projection uses a different origin.
    @if(MATERIAL_HOOKS) let center = relative_translation(
        world_from_local[3].xyz, view.camera_world_origin.xyz, translation_low);
    @if(!MATERIAL_HOOKS) let center = translation;
    let camera_relative = world_offset + center;
    // Only the absolute material input rounds to world precision.
    let world = world_from_local[3].xyz + (translation_low + world_offset);
    let tangent = (world_from_local * pose * vec4(vertex.tangent.xyz, 0.0)).xyz;
    // Cofactors follow the deformed triangle winding. Compensate for the pipeline's
    // front-face flip when the draw shares one reflected pose, then orient per fragment.
    let a = cross(pose[1].xyz, pose[2].xyz);
    let b = cross(pose[2].xyz, pose[0].xyz);
    let c = cross(pose[0].xyz, pose[1].xyz);
    let skin_sign = select(1.0, -1.0, (draw.flags & REFLECTED_SKIN) != 0u);
    let local_normal = (mat3x3(a, b, c) * vertex.normal) * skin_sign;
    let normal = draw.local_from_world_rows * local_normal;
    let world_sign = select(1.0, -1.0, (draw.flags & REFLECTED_TRANSFORM) != 0u);
    let world_normal = unit(normal.xyz, vec3f(0.0));
    let world_tangent = vec4f(unit(tangent, vec3f(0.0)), vertex.tangent.w * world_sign * skin_sign);
    // Stock and custom pipelines use the same position computation with an identity hook by default.
    let local_tangent = unit((pose * vec4f(vertex.tangent.xyz, 0.0)).xyz, vec3f(0.0));
    let local_unit_normal = unit(local_normal, vec3f(0.0));
    let hook_time = select(view.globals.wind_motion.z, 0.0, freeze_wind);
    let hook_wind = select(view.globals.wind, vec4f(view.globals.wind.xy, 0.0, 0.0), freeze_wind);
    let hook_wind_motion = select(view.globals.wind_motion, vec4f(0.0, view.globals.wind_motion.y, 0.0, 0.0), freeze_wind);
    let hook_wind_uv = select(view.globals.wind_tile.xy + camera_relative.xz / max(view.globals.wind_motion.y, 0.001), vec2f(0.0), freeze_wind);
    let displaced = vertex_displace(VertexDisplaceInput(
        local.xyz, local_unit_normal, vec4f(local_tangent, vertex.tangent.w * skin_sign),
        camera_relative, world, world_normal, world_tangent, vertex.uv0, vertex.uv1, vertex.color, vertex_index, draw_index,
        appearance.custom, appearance.instance_color, hook_time, hook_wind, hook_wind_motion, hook_wind_uv,
        select(vec4f(local_unit_normal, 1.0), aux.normal_thickness, has_aux),
        aux.motion_accumulation, aux.cluster_flags,
        center, world_from_local[0].xyz, world_from_local[1].xyz, world_from_local[2].xyz, is_shadow_pass, false, projection_eye(projection, translation),
    ));
    let displaced_relative = relative + displaced.world_offset;
    @if(MATERIAL_HOOKS) let varying_relative = camera_relative + displaced.world_offset;
    @if(!MATERIAL_HOOKS) let varying_relative = displaced_relative;
    return Varyings(
        projection * vec4f(displaced_relative, 1.0), world + displaced.world_offset, displaced.world_normal,
        displaced.world_tangent, vec4f(vertex.uv0, vertex.uv1), vertex.color, vec2u(draw_index, draw.surface_index), varying_relative, appearance.custom, appearance.instance_color, 0.0,
    );
}
