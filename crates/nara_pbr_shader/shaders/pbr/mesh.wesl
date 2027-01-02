import package::pbr::mesh_output::{
    blend_output, clip_lod, clip_lod_only, coverage_threshold, outline_color, xray_silhouette_color,
};
@if(PBR_LIT) import package::pbr::decals::apply_clustered_decals;
@if(PBR_LIT) import package::pbr::view_lighting::shadow_rotation;
@if(PBR_LIT) import package::pbr::view_lighting::cloud_shadow_visibility;
@if(PBR_LIT) import package::pbr::bindings::DIRECTIONAL;
@if(PBR_LIT && VIEW_CLOUD_SHADOW) import package::pbr::bindings::cloud_shadow_map;
@if(PBR_LIT) import package::pbr::reflections::ibl_sampler;
import package::pbr::vertex::toward_camera;
@if(CUSTOM_SHADOW_COVERAGE || (MATERIAL_HOOKS && PBR_LIT)) import package::pbr::vertex::local_direction;
@if(MATERIAL_HOOKS && PBR_LIT) import package::pbr::hooks::{ShadowReceiverInput, shadow_receiver_offset};
@if(CUSTOM_SHADOW_COVERAGE) import package::pbr::relative_space::relative_translation;
import package::core::math::unit;
import package::pbr::bindings::{
    SURFACE_MASK, SHADING_SHADOW_CASCADES, SHADING_AMBIENT_OCCLUSION, SHADING_NORMALS, SHADING_UNLIT, USES_SCENE_COLOR, Vertex,
    draws, instance_draws, shadow_camera, surfaces, view,
};
@if(PBR_LIT) import package::pbr::bindings::{MATERIAL_UNLIT, NO_SHADOW_RECEIVER, lights};
@if(PBR_LIT) import package::pbr::area_light::{AREA, AREA_SAMPLE_COUNT, area_light_sample, area_light_specular, area_sample_bounds};
@if(PBR_LIT) import package::pbr::brdf::{BrdfTerms, brdf_terms, direct_brdf, material_f0};
@if(PBR_FULL) import package::pbr::brdf::fresnel;
@if(PBR_FULL) import package::pbr::charlie::{CharlieSmith, charlie_lambda, charlie_smith};
@if(PBR_LIT) import package::pbr::clusters::{cluster_lights, clustered_light_index};
import package::pbr::fog::apply_fog;
import package::pbr::fragment::{
    MaterialGradients, material_gradients, material_gradients_with_bias, material_surface,
};
@if(PBR_FULL) import package::pbr::fragment::parallax_varyings;
@if(PBR_LIT) import package::pbr::fragment::{geometric_normal, toward_light_relative, punctual_light_relative};
@if(PBR_FULL) import package::pbr::fragment::facing_normal;
import package::pbr::hooks::SurfaceOverrideOutput;
import package::pbr::numeric::{hdr_output, surface_ior};
@if(CUSTOM_SHADOW_COVERAGE) import package::pbr::hooks::{ShadowCoverageInput, shadow_coverage};
@if(CUSTOM_SHADOW_COVERAGE) import package::pbr::fragment::{TRIPLANAR, base_color, coverage_value};
@if(CUSTOM_SHADOW_COVERAGE && !PBR_LIT) import package::pbr::fragment::geometric_normal;
@if(CUSTOM_SHADOW_COVERAGE && !PBR_FULL) import package::pbr::fragment::facing_normal;
@if(MATERIAL_HOOKS) import package::pbr::hooks::{LightingCustomInput, clamp_scene_color_uv, lighting_custom};
@if(MATERIAL_HOOKS) import package::pbr::hooks::{DirectLightingInput, direct_light_custom, IndirectLightingInput, indirect_light_custom};
@if(PBR_LIT) import package::pbr::gi::{HAS_LIGHTMAP, diffuse_gi, has_spatial_irradiance, mixed_shadow_visibility};
@if(PBR_LIT) import package::pbr::ibl::{EnvironmentSpecular, diffuse_environment, brdf_lookup, specular_environment};
@if(PBR_FULL) import package::pbr::ibl::environment_radiance;
@if(!CUSTOM_MATERIAL) import package::pbr::ibl::environment;
@if(PBR_FULL) import package::pbr::layers::{CoatLayer, SheenLayer, coat_layer, direct_sheen, sheen_layer};
@if(PBR_LIT) import package::pbr::light_cookie::light_cookie;
@if(PBR_FULL) import package::pbr::tier2::{AnisotropicLobe, SubsurfaceLobe, anisotropic_lobe, anisotropic_reflection, direct_tier2, subsurface_lobe, tier2_specular_environment};
@if(PBR_TRANSMISSION) import package::pbr::transmission::{transmit_scene, transmission_amount};
@if(PBR_TRANSMISSION && MATERIAL_HOOKS) import package::pbr::transmission::transmission_uv;
@if(PBR_TRANSMISSION) import package::pbr::surface_view::nara_surface_medium;
@if(PBR_FULL && !CUSTOM_MATERIAL && !PBR_TRANSMISSION) import package::pbr::transmission::transmission_amount;
@if(PBR_LIT) import package::pbr::reflections::probe_data;
@if(PBR_LIT) import package::pbr::shadows::{directional_shadow, local_shadow};
import package::pbr::vertex::{AuxVertex, Varyings, mesh_varyings, mesh_varyings_with_wind, indirect_surface, debug_color};

// The authored ABI validates without pipeline overrides. GPU variants default to full lighting.
@if(PBR_FULL && !COOK_MATERIAL_ABI) @id(0) override nara_spec_tier2: bool = true;
@if(PBR_FULL && COOK_MATERIAL_ABI) const nara_spec_tier2 = true;
@if(PBR_LIT && !COOK_MATERIAL_ABI) @id(1) override nara_spec_area_lights: bool = true;
@if(PBR_LIT && COOK_MATERIAL_ABI) const nara_spec_area_lights = true;
@if(PBR_LIT && !COOK_MATERIAL_ABI) @id(2) override nara_spec_local_shadows: bool = true;
@if(PBR_LIT && COOK_MATERIAL_ABI) const nara_spec_local_shadows = true;
@if(PBR_LIT && !COOK_MATERIAL_ABI) @id(3) override nara_spec_cookies: bool = true;
@if(PBR_LIT && COOK_MATERIAL_ABI) const nara_spec_cookies = true;
@if(PBR_LIT && !COOK_MATERIAL_ABI) @id(4) override nara_spec_directional_shadow: bool = true;
@if(PBR_LIT && COOK_MATERIAL_ABI) const nara_spec_directional_shadow = true;
@if(PBR_LIT && !COOK_MATERIAL_ABI) @id(5) override nara_spec_gi: bool = true;
@if(PBR_LIT && COOK_MATERIAL_ABI) const nara_spec_gi = true;
@if(PBR_LIT && !COOK_MATERIAL_ABI) @id(7) override nara_spec_fog: bool = true;
@if(PBR_LIT && COOK_MATERIAL_ABI) const nara_spec_fog = true;

fn material_varyings(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool) -> Varyings {
    @if(PBR_FULL) if nara_spec_tier2 {
        return parallax_varyings(input, surface_index & SURFACE_MASK, g, front,
            toward_camera(input.relative));
    }
    return input;
}

fn lit_material_surface(input: Varyings, raw_uv: vec4f, surface_index: u32, g: MaterialGradients, front: bool) -> SurfaceOverrideOutput {
    let index = surface_index & SURFACE_MASK;
    let surface = material_surface(input, raw_uv, index, g, front);
    if view.reflection_view.z >= SHADING_SHADOW_CASCADES { return surface; }
    @if(PBR_LIT) if (surfaces[index].flags.w & MATERIAL_UNLIT) == 0u {
        return apply_clustered_decals(input, g, surface);
    }
    return surface;
}

fn mesh_fog(shaded: vec3f, relative: vec3f) -> vec3f {
    @if(PBR_LIT) if !nara_spec_fog { return shaded * view.fog.near_center.w; }
    return apply_fog(shaded, relative);
}

@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance_draws[instance], view.world_to_clip, view.camera_world_origin.xyz, AuxVertex(), false, false);
}

@vertex
fn vs_mesh_indirect(base: Vertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings(base, vertex_index, slot_data.x, view.world_to_clip, view.camera_world_origin.xyz, AuxVertex(), false, false);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@vertex
fn vs_shadow(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, AuxVertex(), false, true);
}

@vertex
fn vs_shadow_indirect(base: Vertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings_with_wind(base, vertex_index, slot_data.x, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, AuxVertex(), false, true, (slot_data.y & 1u) != 0u);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

// Auxiliary vertex entry points share the same hooks and fragment stages as the base stream.
@vertex
fn vs_mesh_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance_draws[instance], view.world_to_clip, view.camera_world_origin.xyz, aux, true, false);
}

@vertex
fn vs_mesh_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings(base, vertex_index, slot_data.x, view.world_to_clip, view.camera_world_origin.xyz, aux, true, false);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@vertex
fn vs_shadow_aux(base: Vertex, aux: AuxVertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, aux, true, true);
}

@vertex
fn vs_shadow_indirect_aux(base: Vertex, aux: AuxVertex, @location(8) slot_data: vec4u, @builtin(vertex_index) vertex_index: u32) -> Varyings {
    var out = mesh_varyings_with_wind(base, vertex_index, slot_data.x, shadow_camera.relative_to_clip, shadow_camera.world_origin.xyz, aux, true, true, (slot_data.y & 1u) != 0u);
    out.indirect_lod_fade = bitcast<f32>(slot_data.z);
    out.draw_surface.y = indirect_surface(out.draw_surface.y, slot_data.w);
    return out;
}

@if(PBR_LIT && (!PBR_TRANSMISSION || CUSTOM_MATERIAL))
@group(0) @binding(14) var screen_indirect_ao: texture_2d<f32>;

@if(PBR_LIT)
@group(0) @binding(25) var sscs_mask: texture_storage_2d<r32float, read>;

@if(PBR_LIT)
fn contact_visibility(pixel: vec2f) -> f32 {
    let maximum = textureDimensions(sscs_mask) - vec2u(1u);
    return textureLoad(sscs_mask, vec2i(min(vec2u(pixel), maximum))).r;
}

@if(PBR_LIT)
fn specular_occlusion(no_v: f32, visibility: f32, roughness: f32) -> f32 {
    let base = max(no_v + visibility, 0.0001);
    let alpha = roughness * roughness;
    return clamp(pow(base, exp2(-16.0 * alpha - 1.0)) - 1.0 + visibility, 0.0, 1.0);
}

fn load_screen_indirect_ao(pixel: vec2f, opaque_depth: bool) -> vec4f {
    // Resolved opaque depth does not describe translucent surfaces.
    @if(PBR_LIT && (!PBR_TRANSMISSION || CUSTOM_MATERIAL)) if opaque_depth {
        let maximum = textureDimensions(screen_indirect_ao) - vec2u(1u);
        return textureLoad(screen_indirect_ao, vec2i(min(vec2u(pixel), maximum)), 0);
    }
    return vec4f(0.0, 0.0, 0.0, 1.0);
}

@if(MATERIAL_HOOKS)
fn nara_screen_indirect(input: LightingCustomInput) -> vec3f {
    return input.screen_lighting.rgb;
}

@if(MATERIAL_HOOKS)
fn nara_ambient_occlusion(input: LightingCustomInput) -> f32 {
    return input.screen_lighting.a;
}

@if(MATERIAL_HOOKS)
fn evaluate_lighting_hook(input: Varyings, raw_uv: vec4f, surface: SurfaceOverrideOutput, v: vec3f,
    shaded: vec3f, uv: vec2f, opaque_depth: bool, screen: vec4f,
) -> vec3f {
    // The hook can sample lighting on the opaque surface behind this fragment.
    var hook_screen = screen;
    if !opaque_depth {
        hook_screen = load_screen_indirect_ao(input.position.xy, true);
    }
    return lighting_custom(LightingCustomInput(
        input.world, surface.world_normal, v, raw_uv.xy, raw_uv.zw, surface.base_color.rgb,
        surface.base_color.a, shaded, surface.roughness, surface.metallic, surface.ao, surface.emissive, uv,
        view.globals.wind_motion.z, input.instance_custom, input.instance_color, hook_screen,
    ));
}

// Opaque color and MRT replay share this final write. Blending needs the raw
// radiance until after alpha and any additional volume fog have been applied.
fn shade(input: Varyings, raw_uv: vec4f, surface_index: u32, surface: SurfaceOverrideOutput,
    g: MaterialGradients, front: bool, opaque_depth: bool) -> vec3f {
    return hdr_output(shade_radiance(input, raw_uv, surface_index, surface, g, front, opaque_depth));
}

fn shade_radiance(input: Varyings, raw_uv: vec4f, surface_index: u32, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool, opaque_depth: bool) -> vec3f {
    let shading = view.reflection_view.z;
    if shading >= SHADING_SHADOW_CASCADES {
        return debug_color(input, surface.world_normal, input.draw_surface.y >> 24u);
    }
    if shading == SHADING_UNLIT {
        return surface.base_color.rgb;
    }
    if shading == SHADING_AMBIENT_OCCLUSION {
        return vec3f(clamp(surface.ao * load_screen_indirect_ao(input.position.xy, opaque_depth).a, 0.0, 1.0));
    }
    if shading == SHADING_NORMALS {
        return clamp(surface.world_normal * 0.5 + vec3f(0.5), vec3f(0.0), vec3f(1.0));
    }

    let screen = load_screen_indirect_ao(input.position.xy, opaque_depth);
    let v = unit(toward_camera(input.relative), surface.world_normal);
    @if(PBR_LIT) var shaded = surface.base_color.rgb;
    @if(PBR_LIT) if (surfaces[surface_index].flags.w & MATERIAL_UNLIT) == 0u {
        let lit = shade_lit(input, raw_uv, surface_index, surface, g, front, v, screen, opaque_depth);
        @if(PBR_TRANSMISSION) if nara_spec_tier2 && surfaces[surface_index].transmission.x > 0.0 {
            return lit;
        }
        shaded = lit;
    }
    @if(!PBR_LIT) var shaded = surface.base_color.rgb + surface.emissive;
    @if(MATERIAL_HOOKS) {
        let uv = clamp_scene_color_uv(input.position.xy * view.attachment_inverse_size.xy);
        shaded = evaluate_lighting_hook(input, raw_uv, surface, v, shaded, uv, opaque_depth, screen);
    }
    return mesh_fog(shaded, input.relative);
}

@if(PBR_LIT)
fn shade_lit(input: Varyings, raw_uv: vec4f, surface_index: u32, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool, v: vec3f, screen: vec4f, opaque_depth: bool) -> vec3f {
    let visibility = screen.a;
    let geometric = geometric_normal(g);
    let base = surface.base_color.rgb;
    let metal = surface.metallic;
    let rough = surface.roughness;
    let ao = surface.ao;
    let n = surface.world_normal;
    let f0 = material_f0(base, metal, surface_ior(surfaces[surface_index].transmission.y));
    var transmitted = 0.0;
    @if(PBR_FULL) var anisotropy: AnisotropicLobe;
    @if(PBR_FULL) var subsurface: SubsurfaceLobe;
    @if(PBR_FULL) var coat: CoatLayer;
    @if(PBR_FULL) var sheen: SheenLayer;
    @if(PBR_FULL) if nara_spec_tier2 {
        @if(PBR_TRANSMISSION) transmitted = transmission_amount(input, surface_index, g);
        anisotropy = anisotropic_lobe(input, surface_index, g, front, n, rough);
        subsurface = subsurface_lobe(input, surface_index, g);
        coat = coat_layer(input, surface_index, g, front, facing_normal(input, front, geometric));
        sheen = sheen_layer(input, surface_index, g);
    }
    @if(PBR_FULL) let has_sheen = any(sheen.color > vec3f(0.0));
    let no_v = clamp(dot(n, v), 0.0, 1.0);
    @if(PBR_FULL) let sheen_strength = clamp(max(sheen.color.r, max(sheen.color.g, sheen.color.b)), 0.0, 1.0);
    @if(PBR_FULL) var sheen_view_albedo = 0.0;
    @if(PBR_FULL) var sheen_light = vec3f(0.0);
    @if(PBR_FULL) if nara_spec_tier2 && has_sheen {
        sheen_view_albedo = brdf_lookup(no_v, sheen.roughness).z;
        sheen_light = sheen.color * view.ambient.rgb * (sheen_view_albedo * ao * visibility);
    }
    var diffuse_light = view.ambient.rgb * base * ((1.0 - metal) * (1.0 - transmitted) * visibility);
    @if(PBR_FULL) var coat_light = vec3f(0.0);
    let draw = draws[input.draw_surface.x];
    let has_lightmap = (draw.lightmap_meta.y & HAS_LIGHTMAP) != 0u;
    let has_diffuse = view.counts.y != 0u || (nara_spec_gi && (has_lightmap || has_spatial_irradiance())) || any(screen.rgb > vec3f(0.0));
    let has_specular = view.counts.y != 0u || probe_data.header.reflection_count != 0u;
    var ks = vec3f(0.0);
    var specular_light = vec3f(0.0);
    @if(MATERIAL_HOOKS) {
        @if(INDIRECT_LIGHT_HOOK) var specular_radiance = vec3f(0.0);
    }
    if has_specular {
        var specular: EnvironmentSpecular;
        @if(PBR_FULL) if nara_spec_tier2 {
            let reflection = anisotropic_reflection(n, v, rough, anisotropy);
            specular = tier2_specular_environment(reflection, n, v, rough, f0, input.position.xy, input.relative);
        } else {
            specular = specular_environment(n, v, rough, f0, input.position.xy, input.relative);
        }
        @if(!PBR_FULL) specular = specular_environment(n, v, rough, f0, input.position.xy, input.relative);
        ks = clamp(specular.reflectance, vec3(0.0), vec3(1.0));
        specular_light = specular.radiance * ks * specular_occlusion(no_v, visibility, rough);
        @if(MATERIAL_HOOKS) {
            @if(INDIRECT_LIGHT_HOOK) specular_radiance = specular.radiance;
        }
        @if(PBR_FULL) if nara_spec_tier2 && coat.amount > 0.0 {
            let reflected = specular_environment(coat.normal, v, coat.roughness, vec3f(0.04), input.position.xy, input.relative);
            let coat_no_v = clamp(dot(coat.normal, v), 0.0, 1.0);
            coat_light += reflected.radiance * reflected.reflectance * (ao * specular_occlusion(coat_no_v, visibility, coat.roughness));
        }
        @if(PBR_FULL) if nara_spec_tier2 && has_sheen {
            let spread = max(0.45, sheen.roughness);
            let radiance = environment_radiance(n, v, spread, input.position.xy, input.relative);
            sheen_light += sheen.color * radiance * (sheen_view_albedo * ao * specular_occlusion(no_v, visibility, spread));
        }
    } else if has_diffuse {
        let brdf = brdf_lookup(no_v, rough).xy;
        ks = clamp(f0 * brdf.x + brdf.y, vec3f(0.0), vec3f(1.0));
    }
    @if(MATERIAL_HOOKS) {
        @if(INDIRECT_LIGHT_HOOK) var diffuse_irradiance = view.ambient.rgb;
    }
    if has_diffuse {
        var irradiance = screen.rgb;
        if nara_spec_gi {
            irradiance += diffuse_gi(draw, raw_uv.xy, raw_uv.zw, input.relative, n, input.position.xy);
        } else if view.counts.y != 0u {
            irradiance += diffuse_environment(n);
        }
        diffuse_light += irradiance * base * (vec3f(1.0) - ks) * ((1.0 - metal) * (1.0 - transmitted) * visibility);
        @if(MATERIAL_HOOKS) {
            @if(INDIRECT_LIGHT_HOOK) diffuse_irradiance += irradiance;
        }
    }
    @if(PBR_FULL) let sheen_scale = 1.0 - sheen_strength * sheen_view_albedo;
    @else let sheen_scale = 1.0;
    @if(MATERIAL_HOOKS) {
        @if(INDIRECT_LIGHT_HOOK) {
            let indirect = indirect_light_custom(IndirectLightingInput(
                diffuse_irradiance, specular_radiance, ao, screen, n, v, base, metal, rough,
                input.instance_custom, input.instance_color, view.globals.wind_motion.z, diffuse_light * ao, specular_light * ao,
            ));
            var outgoing = (indirect.diffuse + indirect.specular) * sheen_scale;
        }
        @else var outgoing = (diffuse_light + specular_light) * (ao * sheen_scale);
    }
    @else var outgoing = (diffuse_light + specular_light) * (ao * sheen_scale);
    let receives_shadows = (draw.flags & NO_SHADOW_RECEIVER) == 0u;
    let rotation = shadow_rotation(input.position.xy);
    let local_range = cluster_lights(input.position.xy, input.relative);
    let light_count = view.counts.w + local_range.y - local_range.x;
    @if(PBR_FULL) var sheen_smith: CharlieSmith;
    @if(PBR_FULL) var sheen_lambda = 0.0;
    @if(PBR_FULL) if nara_spec_tier2 && has_sheen && no_v > 0.0 && light_count != 0u {
        sheen_smith = charlie_smith(sheen.roughness);
        sheen_lambda = charlie_lambda(no_v, sheen_smith);
    }
    @if(PBR_LIT && VIEW_CLOUD_SHADOW) let cloud_visibility = cloud_shadow_visibility(
        cloud_shadow_map, ibl_sampler, view.cloud_shadow_bounds, input.relative.xz,
    );
    for (var visit = 0u; visit < light_count; visit += 1u) {
        let index = clustered_light_index(visit, local_range.x);
        let light = lights[index];
        let rectangle = nara_spec_area_lights && light.kind == AREA;
        var incident: vec4f;
        if rectangle {
            incident = vec4f(unit(light.position_range.xyz - input.relative, n), 0.0);
        } else {
            incident = punctual_light_relative(light, input.relative);
            if incident.w == 0.0 {
                continue;
            }
        }
        var cookie = vec3f(1.0);
        if nara_spec_cookies { cookie = light_cookie(light, input.relative); }
        var shadow = 1.0;
        var needs_shadow = receives_shadows;
        var skip_backfacing_shadow = false;
        @if(!MATERIAL_HOOKS) {
            skip_backfacing_shadow = true;
        }
        @if(MATERIAL_HOOKS) {
            @if(!DIRECT_LIGHT_HOOK) {
                skip_backfacing_shadow = true;
            }
        }
        if needs_shadow && skip_backfacing_shadow && !rectangle {
            var lit_face = dot(n, incident.xyz) > 0.0;
            @if(PBR_FULL) {
                lit_face = lit_face
                    || subsurface.amount > 0.0
                    || (coat.amount > 0.0 && dot(coat.normal, incident.xyz) > 0.0);
            }
            if !lit_face {
                needs_shadow = false;
            }
        }
        if needs_shadow {
            let primary = view.counts.z == index + 1u;
            var receiver = input.relative;
            var receiver_normal = geometric;
            var receiver_gradients = g;
            @if(MATERIAL_HOOKS) if (nara_spec_directional_shadow && primary)
                || (nara_spec_local_shadows && light.shadow_base != 0u) {
                let rows = draw.world_from_local_rows;
                let offset = shadow_receiver_offset(ShadowReceiverInput(
                    input.relative, n, local_direction(input.draw_surface.x, v), incident.xyz,
                    raw_uv.xy, raw_uv.zw, g.uv_dx.xy, g.uv_dy.xy,
                    transpose(mat3x3f(rows[0].xyz, rows[1].xyz, rows[2].xyz)),
                ));
                receiver += offset;
                // A reconstructed receiver supplies its own bias. The raster triangle
                // describes neither its geometric normal nor its light-space slope.
                if any(offset != vec3f(0.0)) {
                    receiver_normal = vec3f(0.0);
                    receiver_gradients.dx = vec3f(0.0);
                    receiver_gradients.dy = vec3f(0.0);
                }
            }
            if nara_spec_directional_shadow && primary {
                shadow = directional_shadow(receiver, receiver_normal, incident.xyz, rotation, light.shadow_filter.xyz, receiver_gradients);
            } else if nara_spec_local_shadows && light.shadow_base != 0u {
                shadow = local_shadow(light, receiver, receiver_normal, incident.xyz, rotation, receiver_gradients);
            }
            if nara_spec_gi {
                shadow = min(shadow, mixed_shadow_visibility(draw, raw_uv.xy, raw_uv.zw, light.shadowmask_key));
            }
            if nara_spec_directional_shadow && primary && opaque_depth {
                shadow *= contact_visibility(input.position.xy);
            }
            @if(PBR_LIT && VIEW_CLOUD_SHADOW) if light.kind == DIRECTIONAL
                && all(abs(light.direction_outer.xyz - view.cloud_shadow_direction.xyz) <= vec3f(1e-5)) {
                shadow *= cloud_visibility;
            }
        }
        var area_bounds = vec4f(0.0);
        if rectangle {
            area_bounds = area_sample_bounds(light, input.relative);
            @if(PBR_FULL) if nara_spec_tier2 && coat.amount > 0.0 {
                let l = area_light_specular(light, input.relative, coat.normal, v, coat.roughness);
                if l.w > 0.0 {
                    coat_light += direct_brdf(vec3f(0.0), vec3f(0.04), 1.0, coat.roughness, coat.normal, v, l.xyz)
                        * (light.radiance * (l.w * shadow) * cookie);
                }
            }
        }
        let samples = select(1u, AREA_SAMPLE_COUNT + 1u, rectangle);
        @if(MATERIAL_HOOKS) {
            @if(DIRECT_LIGHT_HOOK) {
                var direct_diffuse = vec3f(0.0);
                var direct_specular = vec3f(0.0);
                var incident_weight = 0.0;
                var contributes = false;
            }
        }
        for (var node = 0u; node < samples; node += 1u) {
            let rectangle_specular = rectangle && node == AREA_SAMPLE_COUNT;
            var l = incident;
            if rectangle_specular {
                l = area_light_specular(light, input.relative, n, v, rough);
            } else if rectangle {
                l = area_light_sample(light, input.relative, area_bounds, node);
            }
            if l.w == 0.0 {
                continue;
            }
            let radiance = light.radiance * (l.w * shadow) * cookie;
            var base_scale = 1.0;
            @if(PBR_FULL) if nara_spec_tier2 && has_sheen {
                let no_l = dot(n, l.xyz);
                if no_l > 0.0 {
                    let sheen_light_albedo = brdf_lookup(no_l, sheen.roughness).z;
                    base_scale = 1.0 - sheen_strength * max(sheen_view_albedo, sheen_light_albedo);
                    if no_v > 0.0 && !rectangle_specular {
                        sheen_light += direct_sheen(sheen, n, v, l.xyz, vec2f(no_l, no_v), sheen_lambda, sheen_smith) * radiance;
                    }
                }
            }
            var brdf: BrdfTerms;
            @if(PBR_FULL) if nara_spec_tier2 {
                brdf = direct_tier2(base, f0, metal, rough, n, v, l.xyz, transmitted, anisotropy, subsurface);
            } else {
                brdf = brdf_terms(base, f0, metal, rough, n, v, l.xyz);
            }
            @if(!PBR_FULL) brdf = brdf_terms(base, f0, metal, rough, n, v, l.xyz);
            let diffuse = select(brdf.diffuse, vec3f(0.0), rectangle_specular);
            let specular = select(brdf.specular, vec3f(0.0), rectangle && !rectangle_specular);
            let base_radiance = radiance * base_scale;
            @if(MATERIAL_HOOKS) {
                @if(DIRECT_LIGHT_HOOK) {
                    contributes = true;
                    if !rectangle_specular {
                        incident_weight += l.w;
                    }
                    direct_diffuse += diffuse * base_radiance;
                    direct_specular += specular * base_radiance;
                }
                @else outgoing += (diffuse + specular) * base_radiance;
            }
            @else outgoing += (diffuse + specular) * base_radiance;
            @if(PBR_FULL) if nara_spec_tier2 && coat.amount > 0.0 && !rectangle {
                coat_light += direct_brdf(vec3f(0.0), vec3f(0.04), 1.0, coat.roughness, coat.normal, v, l.xyz) * radiance;
            }
        }
        @if(MATERIAL_HOOKS) {
            @if(DIRECT_LIGHT_HOOK) if contributes {
                let direction = select(n, incident.xyz, any(incident.xyz != vec3f(0.0)));
                let direct = direct_light_custom(DirectLightingInput(
                    input.world, n, geometric, v, direction, light.radiance * incident_weight * cookie,
                    shadow, light.kind, base, metal, rough, ao, raw_uv.xy, raw_uv.zw, input.color,
                    view.globals.wind_motion.z, input.instance_custom, input.instance_color, direct_diffuse, direct_specular,
                ));
                outgoing += direct.diffuse + direct.specular;
            }
        }
    }
    outgoing += surface.emissive;
    @if(PBR_FULL) var coat_weight = 1.0;
    @if(PBR_FULL) if nara_spec_tier2 {
        let coat_fresnel = fresnel(vec3f(0.04), clamp(dot(coat.normal, v), 0.0, 1.0)).r;
        coat_weight = 1.0 - coat.amount * coat_fresnel;
        outgoing = (outgoing + sheen_light) * coat_weight + coat_light * coat.amount;
    }
    @if(PBR_TRANSMISSION) if nara_spec_tier2 && surfaces[surface_index].transmission.x > 0.0 {
        @if(MATERIAL_HOOKS) {
            let uv = transmission_uv(input.position.xy * view.attachment_inverse_size.xy);
            outgoing = evaluate_lighting_hook(input, raw_uv, surface, v, outgoing, uv, opaque_depth, screen);
        }
        let fog = nara_surface_medium(input);
        let scatter = fog.scatter * view.fog.near_center.w;
        var color = mesh_fog(outgoing, input.relative) * fog.transmission + scatter;
        if transmitted > 0.0 && metal < 1.0 {
            let front_scattering = mesh_fog(vec3f(0.0), input.relative) * fog.transmission + scatter;
            color += transmit_scene(input, surface_index, g, geometric, n, v, rough, base, f0, front_scattering)
                * (transmitted * (1.0 - metal) * (1.0 - sheen_strength * sheen_view_albedo) * coat_weight);
        }
        return color;
    }
    return outgoing;
}

fn opaque_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    return vec4(shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
}

fn opaque_color_lod(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    clip_lod(input);
    return vec4(shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
}

fn masked_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    clip_alpha(surface);
    let shaded = shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u);
    return vec4(shaded, 1.0);
}

fn masked_color_lod(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    clip_alpha(surface);
    clip_lod(input);
    let shaded = shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u);
    return vec4(shaded, 1.0);
}

fn blended_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = material_surface(mapped, input.uv, surface_index, g, front);
    let alpha = surface.base_color.a;
    return vec4(shade_radiance(mapped, input.uv, surface_index, surface, g, front, false) * alpha, alpha);
}

fn blended_color_lod(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = material_surface(mapped, input.uv, surface_index, g, front);
    clip_lod(input);
    let alpha = surface.base_color.a;
    return vec4(shade_radiance(mapped, input.uv, surface_index, surface, g, front, false) * alpha, alpha);
}

fn nara_blend_output(input: Varyings, color: vec4f) -> vec4f {
    return blend_output(color, surfaces[input.draw_surface.y & SURFACE_MASK].flags.w);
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
    return opaque_color_lod(input, front, g);
}

@fragment
fn fs_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return masked_color_lod(input, front, g);
}

@fragment
fn fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return nara_blend_output(input, blended_color_lod(input, front, g));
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

@if(CUSTOM_SHADOW_COVERAGE)
fn clip_custom_coverage(mapped: Varyings, raw_uv: vec4f, surface_index: u32, g: MaterialGradients, front: bool, direction: vec3f, is_shadow_pass: bool) {
    // Only triplanar base color needs the facing normal. Never sample a normal map here.
    var facing = vec3f(0.0);
    if (surfaces[surface_index].flags.w & TRIPLANAR) != 0u {
        facing = facing_normal(mapped, front, geometric_normal(g));
    }
    let base_alpha = base_color(mapped, surface_index, g, facing).a;
    let cutoff = surfaces[surface_index].emissive_cutoff.w;
    let alpha = shadow_coverage(ShadowCoverageInput(
        mapped.world, mapped.relative, raw_uv.xy, raw_uv.zw, mapped.color, base_alpha, cutoff, front,
        view.globals.wind_motion.z, mapped.instance_custom, mapped.instance_color,
        local_direction(mapped.draw_surface.x, direction), is_shadow_pass,
    ));
    if coverage_value(alpha, 0.0) < coverage_value(cutoff, 1.0) {
        discard;
    }
}

@if(CUSTOM_SHADOW_COVERAGE)
fn clip_depth_coverage(input: Varyings, front: bool) {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let g = material_gradients(input);
    clip_custom_coverage(material_varyings(input, surface_index, g, front), input.uv, surface_index, g, front,
        toward_camera(input.relative), false);
}

@fragment
fn fs_shadow_mask(input: Varyings, @builtin(front_facing) front: bool) {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let g = material_gradients_with_bias(input, 0.0);
    // Local shadow cameras use the raster origin. Directional shadows may use a
    // cached projection origin, but their light vector is independent of position.
    @if(PBR_FULL) let mapped = parallax_varyings(input, surface_index, g, front,
        shadow_camera.light_source.xyz - input.relative * shadow_camera.light_source.w);
    @if(!PBR_FULL) let mapped = input;
    // Transmissive shadows also need the authored metallic value for attenuation.
    @if(CUSTOM_SHADOW_COVERAGE && !PBR_TRANSMISSION) {
        var direction = shadow_camera.light_source.xyz;
        if shadow_camera.light_source.w == 1.0 {
            let draw = draws[input.draw_surface.x];
            let rows = draw.world_from_local_rows;
            let low = draw.local_from_world_rows;
            let center = relative_translation(vec3f(rows[0].w, rows[1].w, rows[2].w),
                shadow_camera.world_origin.xyz, vec3f(low[0].w, low[1].w, low[2].w));
            direction = unit(direction - center, vec3f(0.0, 0.0, 1.0));
        }
        clip_custom_coverage(mapped, input.uv, surface_index, g, front, direction, true);
    }
    @if(!CUSTOM_SHADOW_COVERAGE || PBR_TRANSMISSION) let surface = material_surface(mapped, input.uv, surface_index, g, front);
    @if(!CUSTOM_SHADOW_COVERAGE || PBR_TRANSMISSION) clip_alpha(surface);
    @if(PBR_TRANSMISSION || (PBR_FULL && !CUSTOM_MATERIAL)) if surfaces[surface_index].transmission.x > 0.0 && (surfaces[surface_index].flags.w & MATERIAL_UNLIT) == 0u {
        let transmitted = transmission_amount(mapped, surface_index, g) * (1.0 - surface.metallic);
        if coverage_threshold(input.position.xy) < transmitted {
            discard;
        }
    }
    clip_lod_only(input);
}

@fragment
fn fs_shadow_lod(input: Varyings) {
    clip_lod_only(input);
}

@fragment
fn fs_depth_mask(input: Varyings, @builtin(front_facing) front: bool) {
    @if(CUSTOM_SHADOW_COVERAGE) clip_depth_coverage(input, front);
    @if(!CUSTOM_SHADOW_COVERAGE) clip_alpha(coverage_surface(input, front));
}

@fragment
fn fs_wireframe() -> @location(0) vec4f {
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@fragment
fn fs_outline(input: Varyings) -> @location(0) vec4f {
    return outline_color(input, 1.0);
}

@fragment
fn fs_outline_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    return outline_color(input, 1.0);
}

@fragment
fn fs_outline_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return outline_color(input, coverage_surface(input, front).base_color.a);
}

@fragment
fn fs_depth_lod(input: Varyings) {
    clip_lod(input);
}

@fragment
fn fs_depth_mask_lod(input: Varyings, @builtin(front_facing) front: bool) {
    @if(CUSTOM_SHADOW_COVERAGE) clip_depth_coverage(input, front);
    @if(!CUSTOM_SHADOW_COVERAGE) clip_alpha(coverage_surface(input, front));
    clip_lod(input);
}

@fragment
fn fs_wireframe_lod(input: Varyings) -> @location(0) vec4f {
    clip_lod(input);
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@fragment
fn fs_outline_lod(input: Varyings) -> @location(0) vec4f {
    clip_lod(input);
    return outline_color(input, 1.0);
}

@fragment
fn fs_outline_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
    return outline_color(input, 1.0);
}

@fragment
fn fs_outline_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let alpha = coverage_surface(input, front).base_color.a;
    clip_lod(input);
    return outline_color(input, alpha);
}

@fragment
fn fs_xray(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return xray_silhouette_color(input, front);
}

@fragment
fn fs_xray_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_lod(input);
    return xray_silhouette_color(input, front);
}

@fragment
fn fs_xray_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    return xray_silhouette_color(input, front);
}

@fragment
fn fs_xray_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
    return xray_silhouette_color(input, front);
}

fn bloom_mask_value(input: Varyings) -> f32 {
    return saturate(surfaces[input.draw_surface.y & SURFACE_MASK].attenuation.w);
}

@fragment
fn fs_bloom_mask(input: Varyings) -> @location(0) f32 {
    return bloom_mask_value(input);
}

@fragment
fn fs_bloom_mask_lod(input: Varyings) -> @location(0) f32 {
    clip_lod(input);
    return bloom_mask_value(input);
}

@fragment
fn fs_bloom_mask_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    clip_alpha(coverage_surface(input, front));
    return bloom_mask_value(input);
}

@fragment
fn fs_bloom_mask_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    clip_alpha(coverage_surface(input, front));
    clip_lod(input);
    return bloom_mask_value(input);
}

@fragment
fn fs_bloom_mask_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let alpha = saturate(coverage_surface(input, front).base_color.a);
    return mix(1.0, bloom_mask_value(input), alpha);
}

@fragment
fn fs_bloom_mask_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let alpha = saturate(coverage_surface(input, front).base_color.a);
    clip_lod(input);
    return mix(1.0, bloom_mask_value(input), alpha);
}

@if(!CUSTOM_MATERIAL)
struct SkyVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) clip: vec2<f32>,
};

@if(!CUSTOM_MATERIAL)
@vertex
fn vs_sky(@builtin(vertex_index) vertex: u32) -> SkyVertex {
    let clip = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0))[vertex];
    return SkyVertex(vec4(clip, 0.0, 1.0), clip);
}

@if(!CUSTOM_MATERIAL)
@fragment
fn fs_sky(input: SkyVertex) -> @location(0) vec4<f32> {
    if view.counts.y != 0u {
        let near = view.clip_to_world * vec4(input.clip, 1.0, 1.0);
        let far = view.clip_to_world * vec4(input.clip, 0.0, 1.0);
        let direction = unit(far.xyz * near.w - near.xyz * far.w, view.forward.xyz);
        let color = environment(direction);
        return vec4(hdr_output(color.rgb * (color.a * view.fog.near_center.w)), color.a);
    }
    let sky = view.sky_color.rgb * (view.environment.x * view.sky_color.a * view.fog.near_center.w);
    return vec4(hdr_output(sky), view.sky_color.a);
}
