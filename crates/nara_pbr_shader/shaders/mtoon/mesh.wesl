import package::core::math::unit;
import package::mtoon::bindings::{
    MTOON_HAS_OUTLINE_WIDTH_TEX, MTOON_OUTLINE_NONE, MTOON_OUTLINE_SCREEN,
    MTOON_SLOT_OUTLINE_WIDTH, mtoon,
};
@if(MTOON_OUTLINE) import package::mtoon::bindings::{outline_width_image, outline_width_sampler};
import package::mtoon::shading::{
    MToonSurface, mtoon_base_color, mtoon_sample_surface, mtoon_shade, mtoon_shade_outline,
    mtoon_uv_animation_phase,
};
import package::pbr::bindings::{
    STRAIGHT_BLEND_OUTPUT, USES_SCENE_COLOR, Vertex, draws, instance_draws, shadow_camera, view,
};
import package::pbr::fragment::{MaterialGradients, material_gradients, material_gradients_with_bias};
import package::pbr::vertex::{AuxVertex, Varyings, mesh_varyings};

@if(MTOON_OUTLINE)
fn mtoon_outline_vertex_uv(uv: vec4f) -> vec2f {
    let second = (mtoon.flags.x & (1u << MTOON_SLOT_OUTLINE_WIDTH)) != 0u;
    let raw = select(uv.xy, uv.zw, second);
    let os = mtoon.uv_offset_scale[MTOON_SLOT_OUTLINE_WIDTH];
    let rot = mtoon.uv_rotations[1].w;
    let s = sin(rot);
    let c = cos(rot);
    let scaled = raw * os.zw;
    return vec2f(c * scaled.x + s * scaled.y, -s * scaled.x + c * scaled.y) + os.xy;
}

@if(MTOON_OUTLINE)
fn mtoon_outline_varyings(
    base: Vertex,
    vertex_index: u32,
    draw_index: u32,
    aux: AuxVertex,
    has_aux: bool,
) -> Varyings {
    var v = mesh_varyings(
        base, vertex_index, draw_index, view.world_to_clip, view.camera_world_origin.xyz, aux, has_aux,
    );
    let mode = mtoon.flags.z & 3u;
    let outline_uv = mtoon_outline_vertex_uv(v.uv);
    let sampled_width = textureSampleLevel(outline_width_image, outline_width_sampler, outline_uv, 0.0).g;
    let width_scale = select(1.0, sampled_width, (mtoon.flags.y & MTOON_HAS_OUTLINE_WIDTH_TEX) != 0u);
    let width = max(mtoon.rim_outline_params.w * width_scale, 0.0);
    if mode == MTOON_OUTLINE_NONE || width <= 0.0 {
        v.position = vec4f(0.0, 0.0, 2.0, 1.0);
        return v;
    }
    let n = unit(v.normal, vec3f(0.0));
    var world_extrusion = width;
    if mode == MTOON_OUTLINE_SCREEN {
        let clip_w = clamp(v.position.w, 0.05, 100.0);
        let view_y_scale = max(
            length(vec3f(view.world_to_clip[0].y, view.world_to_clip[1].y, view.world_to_clip[2].y)),
            1e-4,
        );
        // Smoothly convert screen-height fraction to world meters for both perspective and ortho views.
        let world_per_screen_height = 2.0 * clip_w / view_y_scale;
        world_extrusion = min(width * world_per_screen_height, 0.5);
    }
    let offset = n * world_extrusion;
    v.relative += offset;
    v.world += offset;
    v.position = view.world_to_clip * vec4f(v.relative, 1.0);
    return v;
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance_draws[instance], view.world_to_clip, view.camera_world_origin.xyz, AuxVertex(), false);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect(base: Vertex, @location(8) draw_slot: u32, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, draw_slot, view.world_to_clip, view.camera_world_origin.xyz, AuxVertex(), false);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance_draws[instance], view.world_to_clip, view.camera_world_origin.xyz, aux, true);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) draw_slot: u32, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, draw_slot, view.world_to_clip, view.camera_world_origin.xyz, aux, true);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, AuxVertex(), false);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow_indirect(base: Vertex, @location(8) draw_slot: u32, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, draw_slot, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, AuxVertex(), false);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, aux, true);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) draw_slot: u32, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, draw_slot, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, aux, true);
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mtoon_outline_varyings(base, vertex_index, instance_draws[instance], AuxVertex(), false);
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect(base: Vertex, @location(8) draw_slot: u32, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    return mtoon_outline_varyings(base, vertex_index, draw_slot, AuxVertex(), false);
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mtoon_outline_varyings(base, vertex_index, instance_draws[instance], aux, true);
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) draw_slot: u32, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    return mtoon_outline_varyings(base, vertex_index, draw_slot, aux, true);
}

fn mtoon_coverage_threshold(pixel: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(floor(pixel), vec2f(0.06711056, 0.00583715))));
}

fn mtoon_clip_lod(input: Varyings) {
    let draw = draws[input.draw_index];
    let t = bitcast<f32>(draw.morph.w);
    if t != 0.0 && ((mtoon_coverage_threshold(input.position.xy) < abs(t)) == (t > 0.0)) {
        discard;
    }
    let pixel = vec2u(input.position.xy);
    var h = pixel.x * 0x9e3779b9u + pixel.y * 0x85ebca6bu;
    h = (h ^ (h >> 16u)) * 0x7feb352du;
    h = (h ^ (h >> 15u)) * 0x846ca68bu;
    let loss = draw.flags >> 16u;
    if ((h ^ (h >> 16u)) % 65535u) < loss {
        discard;
    }
}

fn mtoon_clip_alpha(surface: MToonSurface) {
    if surface.base_color.a < surface.alpha_cutoff {
        discard;
    }
}

fn mtoon_blend_output(color: vec4f) -> vec4f {
    if (mtoon.flags.w & STRAIGHT_BLEND_OUTPUT) != 0u && color.a > 0.0 {
        return vec4f(color.rgb / color.a, color.a);
    }
    return color;
}

fn mtoon_shade_pass(input: Varyings, surface: MToonSurface, g: MaterialGradients, opaque_depth: bool) -> vec3f {
    @if(MTOON_OUTLINE) return mtoon_shade_outline(input, surface, g, opaque_depth);
    @if(!MTOON_OUTLINE) return mtoon_shade(input, surface, g, opaque_depth);
}

fn mtoon_opaque_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_index];
    let surface = mtoon_sample_surface(input, g, front);
    return vec4f(mtoon_shade_pass(input, surface, g, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
}

fn mtoon_masked_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_index];
    let surface = mtoon_sample_surface(input, g, front);
    mtoon_clip_alpha(surface);
    return vec4f(mtoon_shade_pass(input, surface, g, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
}

fn mtoon_blended_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let surface = mtoon_sample_surface(input, g, front);
    let alpha = surface.base_color.a;
    return vec4f(mtoon_shade_pass(input, surface, g, false) * alpha, alpha);
}

@fragment
fn fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return mtoon_opaque_color(input, front, g);
}

@fragment
fn fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return mtoon_masked_color(input, front, g);
}

@fragment
fn fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return mtoon_blend_output(mtoon_blended_color(input, front, g));
}

@fragment
fn fs_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    mtoon_clip_lod(input);
    return mtoon_opaque_color(input, front, g);
}

@fragment
fn fs_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    mtoon_clip_lod(input);
    return mtoon_masked_color(input, front, g);
}

@fragment
fn fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    mtoon_clip_lod(input);
    return mtoon_blend_output(mtoon_blended_color(input, front, g));
}

@if(!MTOON_OUTLINE)
fn mtoon_mask_alpha(input: Varyings, g: MaterialGradients) -> f32 {
    let phase = mtoon_uv_animation_phase(input, g);
    return mtoon_base_color(input, g, phase).a;
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_shadow_mask(input: Varyings) {
    let g = material_gradients_with_bias(input, 0.0);
    if mtoon_mask_alpha(input, g) < mtoon.shading_params.w {
        discard;
    }
    mtoon_clip_lod(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_depth_mask(input: Varyings) {
    let g = material_gradients(input);
    if mtoon_mask_alpha(input, g) < mtoon.shading_params.w {
        discard;
    }
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_depth_lod(input: Varyings) {
    mtoon_clip_lod(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_depth_mask_lod(input: Varyings) {
    let g = material_gradients(input);
    if mtoon_mask_alpha(input, g) < mtoon.shading_params.w {
        discard;
    }
    mtoon_clip_lod(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_wireframe() -> @location(0) vec4f {
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_wireframe_lod(input: Varyings) -> @location(0) vec4f {
    mtoon_clip_lod(input);
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@if(!MTOON_OUTLINE)
fn mtoon_selection_outline_color(input: Varyings, coverage: f32) -> vec4f {
    let packed = draws[input.draw_index].outline_color;
    let color = unpack4x8unorm(select(packed, view.reflection_view.w, packed == 1u));
    let opacity = color.a * coverage;
    return vec4f(color.rgb * opacity, opacity);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline(input: Varyings) -> @location(0) vec4f {
    return mtoon_selection_outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_lod(input: Varyings) -> @location(0) vec4f {
    mtoon_clip_lod(input);
    return mtoon_selection_outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_mask(input: Varyings) -> @location(0) vec4f {
    let g = material_gradients(input);
    if mtoon_mask_alpha(input, g) < mtoon.shading_params.w {
        discard;
    }
    return mtoon_selection_outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_mask_lod(input: Varyings) -> @location(0) vec4f {
    let g = material_gradients(input);
    if mtoon_mask_alpha(input, g) < mtoon.shading_params.w {
        discard;
    }
    mtoon_clip_lod(input);
    return mtoon_selection_outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_blend(input: Varyings) -> @location(0) vec4f {
    let g = material_gradients(input);
    return mtoon_selection_outline_color(input, mtoon_mask_alpha(input, g));
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_blend_lod(input: Varyings) -> @location(0) vec4f {
    let g = material_gradients(input);
    let alpha = mtoon_mask_alpha(input, g);
    mtoon_clip_lod(input);
    return mtoon_selection_outline_color(input, alpha);
}
