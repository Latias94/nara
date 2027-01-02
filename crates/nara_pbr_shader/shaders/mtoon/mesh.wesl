import package::pbr::mesh_output::{
    blend_output, clip_lod, clip_lod_only, outline_color, xray_silhouette_color,
};
import package::core::math::unit;
import package::mtoon::bindings::{
    MTOON_HAS_OUTLINE_WIDTH_TEX, MTOON_OUTLINE_NONE, MTOON_OUTLINE_SCREEN,
    MTOON_SLOT_OUTLINE_WIDTH, mtoon,
};
@if(MTOON_OUTLINE) import package::mtoon::bindings::{outline_width_image, outline_width_sampler};
import package::mtoon::shading::{
    SurfaceOverrideOutput, mtoon_sample_surface_output, mtoon_shade, mtoon_shade_outline, mtoon_uv_animation,
};
import package::pbr::bindings::{
    SURFACE_MASK, USES_SCENE_COLOR, Vertex, draws, instance_draws, shadow_camera, surfaces, view,
};
import package::pbr::fragment::{MaterialGradients, material_gradients_with_bias};

import package::pbr::numeric::hdr_output;
import package::pbr::vertex::{AuxVertex, Varyings, mesh_varyings, mesh_varyings_with_wind, indirect_surface};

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
        base, vertex_index, draw_index, view.world_to_clip, view.camera_world_origin.xyz, aux, has_aux, false,
    );
    let mode = mtoon.flags.z & 3u;
    let outline_uv = mtoon_outline_vertex_uv(v.uv);
    let sampled_width = textureSampleLevel(outline_width_image, outline_width_sampler, outline_uv, 0.0).g;
    let width_scale = select(1.0, sampled_width, (mtoon.flags.y & MTOON_HAS_OUTLINE_WIDTH_TEX) != 0u);
    // Only collapse uniformly at the material level so triangles with per-vertex zero width taper cleanly.
    if mode == MTOON_OUTLINE_NONE || mtoon.rim_outline_params.w <= 0.0 {
        v.position = vec4f(0.0, 0.0, 2.0, 1.0);
        return v;
    }
    let width = max(mtoon.rim_outline_params.w * width_scale, 0.0);
    if width <= 0.0 {
        return v;
    }
    let n = unit(v.normal, vec3f(0.0));
    if mode == MTOON_OUTLINE_SCREEN {
        if v.position.w <= 0.0 {
            return v;
        }
        let cam_fwd = unit(view.forward.xyz, vec3f(0.0, 0.0, -1.0));
        let raw_right = vec3f(view.world_to_clip[0].x, view.world_to_clip[1].x, view.world_to_clip[2].x);
        let raw_up = vec3f(view.world_to_clip[0].y, view.world_to_clip[1].y, view.world_to_clip[2].y);
        let proj_right = raw_right - cam_fwd * dot(raw_right, cam_fwd);
        let proj_up = raw_up - cam_fwd * dot(raw_up, cam_fwd);
        let view_x_scale = max(length(proj_right), 1e-4);
        let view_y_scale = max(length(proj_up), 1e-4);
        let aspect = max(view_y_scale / view_x_scale, 1e-6);
        let cam_right = proj_right / view_x_scale;
        let cam_up = proj_up / view_y_scale;
        let n_screen = vec2f(dot(cam_right, n), dot(cam_up, n));
        let n_len = length(n_screen);
        if n_len > 1e-5 {
            let screen_dir = n_screen / n_len;
            // Proportional screen-height extrusion in clip space (2.0 NDC vertically, 2.0 / aspect horizontally).
            let ndc_offset = vec2f(
                screen_dir.x * (2.0 * width / aspect),
                screen_dir.y * (2.0 * width),
            );
            let clip_w = v.position.w;
            v.position.x += ndc_offset.x * clip_w;
            v.position.y += ndc_offset.y * clip_w;
        }
        return v;
    }
    let offset = n * width;
    v.relative += offset;
    v.world += offset;
    v.position = view.world_to_clip * vec4f(v.relative, 1.0);
    return v;
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance_draws[instance], view.world_to_clip, view.camera_world_origin.xyz, AuxVertex(), false, false);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect(base: Vertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings(base, vertex_index, slot_data.x, view.world_to_clip, view.camera_world_origin.xyz, AuxVertex(), false, false);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance_draws[instance], view.world_to_clip, view.camera_world_origin.xyz, aux, true, false);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings(base, vertex_index, slot_data.x, view.world_to_clip, view.camera_world_origin.xyz, aux, true, false);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, AuxVertex(), false, true);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow_indirect(base: Vertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings_with_wind(base, vertex_index, slot_data.x, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, AuxVertex(), false, true, (slot_data.y & 1u) != 0u);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, aux, true, true);
}

@if(!MTOON_OUTLINE)
@vertex
fn vs_shadow_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings_with_wind(base, vertex_index, slot_data.x, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, aux, true, true, (slot_data.y & 1u) != 0u);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mtoon_outline_varyings(base, vertex_index, instance_draws[instance], AuxVertex(), false);
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect(base: Vertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mtoon_outline_varyings(base, vertex_index, slot_data.x, AuxVertex(), false);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mtoon_outline_varyings(base, vertex_index, instance_draws[instance], aux, true);
}

@if(MTOON_OUTLINE)
@vertex
fn vs_mesh_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mtoon_outline_varyings(base, vertex_index, slot_data.x, aux, true);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

// Shared pass replay interface matching PBR so OIT, transparent, normal, MRT, and motion
// replay fragments compose directly with MTOON shaders without depending on SurfaceData.
fn animated_gradients(input: Varyings, bias: f32) -> MaterialGradients {
    var g = material_gradients_with_bias(input, bias);
    let anim = mtoon_uv_animation(input, g);
    g.uv_animation = vec3f(anim.phase, anim.dx, anim.dy);
    return g;
}

fn material_gradients(input: Varyings) -> MaterialGradients {
    return animated_gradients(input, view.environment.w);
}

fn material_varyings(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool) -> Varyings {
    return input;
}

fn material_surface(
    input: Varyings,
    raw_uv: vec4f,
    surface_index: u32,
    g: MaterialGradients,
    front: bool,
) -> SurfaceOverrideOutput {
    return mtoon_sample_surface_output(input, g, front);
}

fn lit_material_surface(input: Varyings, raw_uv: vec4f, surface_index: u32, g: MaterialGradients, front: bool) -> SurfaceOverrideOutput {
    let surface = material_surface(input, raw_uv, surface_index, g, front);
    return surface;
}

// Opaque color and MRT replay share this final write. Blending needs the raw
// radiance until after alpha and any additional volume fog have been applied.
fn shade(input: Varyings, raw_uv: vec4f, surface_index: u32, surface: SurfaceOverrideOutput,
    g: MaterialGradients, front: bool, opaque_depth: bool) -> vec3f {
    return hdr_output(shade_radiance(input, raw_uv, surface_index, surface, g, front, opaque_depth));
}

fn shade_radiance(
    input: Varyings,
    raw_uv: vec4f,
    surface_index: u32,
    surface: SurfaceOverrideOutput,
    g: MaterialGradients,
    front: bool,
    opaque_depth: bool,
) -> vec3f {
    @if(MTOON_OUTLINE) return mtoon_shade_outline(input, raw_uv, surface, g, opaque_depth);
    @if(!MTOON_OUTLINE) return mtoon_shade(input, raw_uv, surface, g, opaque_depth);
}

fn clip_alpha(surface: SurfaceOverrideOutput) {
    if surface.base_color.a < surface.alpha_cutoff {
        discard;
    }
}

fn coverage_surface(input: Varyings, front: bool) -> SurfaceOverrideOutput {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let g = material_gradients(input);
    return material_surface(material_varyings(input, surface_index, g, front), input.uv, surface_index, g, front);
}

fn opaque_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    return vec4f(shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
}

fn masked_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    clip_alpha(surface);
    return vec4f(shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
}

fn blended_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = material_surface(mapped, input.uv, surface_index, g, front);
    let alpha = surface.base_color.a;
    return vec4f(shade_radiance(mapped, input.uv, surface_index, surface, g, front, false) * alpha, alpha);
}

fn blended_color_lod(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = material_surface(mapped, input.uv, surface_index, g, front);
    clip_lod(input);
    let alpha = surface.base_color.a;
    return vec4f(shade_radiance(mapped, input.uv, surface_index, surface, g, front, false) * alpha, alpha);
}

fn nara_blend_output(input: Varyings, color: vec4f) -> vec4f {
    return blend_output(color, mtoon.flags.w);
}

@fragment
fn fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return opaque_color(input, front, g);
}

@fragment
fn fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return masked_color(input, front, g);
}

@fragment
fn fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return nara_blend_output(input, blended_color(input, front, g));
}

@fragment
fn fs_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    clip_lod(input);
    return opaque_color(input, front, g);
}

@fragment
fn fs_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    clip_lod(input);
    return masked_color(input, front, g);
}

@fragment
fn fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return nara_blend_output(input, blended_color_lod(input, front, g));
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_shadow_mask(input: Varyings, @builtin(front_facing) front: bool) {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let g = animated_gradients(input, 0.0);
    let surface = material_surface(material_varyings(input, surface_index, g, front), input.uv, surface_index, g, front);
    clip_alpha(surface);
    clip_lod_only(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_shadow_lod(input: Varyings) {
    clip_lod_only(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_depth_mask(input: Varyings, @builtin(front_facing) front: bool) {
    clip_alpha(coverage_surface(input, front));
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_depth_lod(input: Varyings) {
    clip_lod(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_depth_mask_lod(input: Varyings, @builtin(front_facing) front: bool) {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_wireframe() -> @location(0) vec4f {
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_wireframe_lod(input: Varyings) -> @location(0) vec4f {
    clip_lod(input);
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline(input: Varyings) -> @location(0) vec4f {
    return outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_lod(input: Varyings) -> @location(0) vec4f {
    clip_lod(input);
    return outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    return outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
    return outline_color(input, 1.0);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return outline_color(input, coverage_surface(input, front).base_color.a);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_outline_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let alpha = coverage_surface(input, front).base_color.a;
    clip_lod(input);
    return outline_color(input, alpha);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_xray(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return xray_silhouette_color(input, front);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_xray_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_lod(input);
    return xray_silhouette_color(input, front);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_xray_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    return xray_silhouette_color(input, front);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_xray_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
    return xray_silhouette_color(input, front);
}

@if(!MTOON_OUTLINE)
fn bloom_mask_value(input: Varyings) -> f32 {
    return saturate(surfaces[input.draw_surface.y & SURFACE_MASK].attenuation.w);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_bloom_mask(input: Varyings) -> @location(0) f32 {
    return bloom_mask_value(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_bloom_mask_lod(input: Varyings) -> @location(0) f32 {
    clip_lod(input);
    return bloom_mask_value(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_bloom_mask_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    clip_alpha(coverage_surface(input, front));
    return bloom_mask_value(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_bloom_mask_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
    return bloom_mask_value(input);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_bloom_mask_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let alpha = saturate(coverage_surface(input, front).base_color.a);
    return mix(1.0, bloom_mask_value(input), alpha);
}

@if(!MTOON_OUTLINE)
@fragment
fn fs_bloom_mask_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let alpha = saturate(coverage_surface(input, front).base_color.a);
    clip_lod(input);
    return mix(1.0, bloom_mask_value(input), alpha);
}
