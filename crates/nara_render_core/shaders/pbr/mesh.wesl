import package::core::math::unit;
import package::pbr::bindings::{
    MATERIAL_UNLIT, NO_SHADOW_RECEIVER, SHADING_AMBIENT_OCCLUSION, SHADING_LIT, SHADING_NORMALS, SHADING_UNLIT, SurfaceData, Vertex,
    base_image, base_sampler, draws, emissive_image, emissive_sampler, lights, metal_rough_image,
    metal_rough_sampler, normal_image, normal_sampler, occlusion_image, occlusion_sampler,
    surfaces, view,
};
import package::pbr::brdf::{direct_brdf, fresnel};
import package::pbr::charlie::{CharlieSmith, charlie_lambda, charlie_smith};
import package::pbr::clusters::{cluster_lights, clustered_light_index};
import package::pbr::fog::apply_fog;
import package::pbr::fragment::{
    MaterialGradients, MaterialInput, base_color, mapped_normal, material_coordinates, material_gradients,
    material_uv, sample_material, toward_light,
};
import package::pbr::ibl::{brdf_lookup, diffuse_environment, environment, environment_radiance, specular_environment};
import package::pbr::layers::{coat_layer, direct_sheen, sheen_layer};
import package::pbr::reflections::reflection_data;
import package::pbr::shadows::{directional_shadow, local_shadow, shadow_rotation};
import package::pbr::vertex::{ShadowVertex, Varyings, mesh_varyings, shadow_vertex};

@vertex
fn vs_mesh(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> Varyings {
    return mesh_varyings(base, vertex_index, instance);
}

@vertex
fn vs_shadow(base: Vertex, @builtin(vertex_index) vertex_index: u32, @builtin(instance_index) instance: u32) -> ShadowVertex {
    return shadow_vertex(base, vertex_index, instance);
}

@group(0) @binding(14) var ambient_visibility: texture_2d<f32>;

fn gtao_visibility(pixel: vec2f) -> f32 {
    // A white one-pixel image supplies visibility when the camera has no GTAO pass.
    let maximum = textureDimensions(ambient_visibility) - vec2u(1u);
    return textureLoad(ambient_visibility, vec2i(min(vec2u(pixel), maximum)), 0).r;
}

fn specular_occlusion(no_v: f32, visibility: f32, roughness: f32) -> f32 {
    let base = max(no_v + visibility, 0.0001);
    let alpha = roughness * roughness;
    return clamp(pow(base, exp2(-16.0 * alpha - 1.0)) - 1.0 + visibility, 0.0, 1.0);
}

fn surface_ao(input: Varyings, surface: SurfaceData, g: MaterialGradients) -> f32 {
    let occlusion = sample_material(occlusion_image, occlusion_sampler, material_coordinates(input, surface, g, 3u)).r;
    return mix(1.0, occlusion, surface.surface.w);
}

fn surface_normal(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool, base_normal: vec3f) -> vec3f {
    return mapped_normal(input, surface, g, front, base_normal, 2u, surface.surface.z, normal_image, normal_sampler);
}

fn surface_visibility(pixel: vec2f, opaque_depth: bool) -> f32 {
    // Resolved opaque depth does not describe translucent surfaces.
    if opaque_depth {
        return gtao_visibility(pixel);
    }
    return 1.0;
}

fn geometric_normal(g: MaterialGradients) -> vec3f {
    return unit(cross(g.dy, g.dx), vec3f(0.0, 1.0, 0.0));
}

fn facing_normal(input: Varyings, front: bool, geometric: vec3f) -> vec3f {
    return unit(input.normal * select(-1.0, 1.0, front), geometric);
}

fn shade(input: Varyings, surface: SurfaceData, base: vec3f, front: bool, opaque_depth: bool) -> vec3f {
    let shading = view.reflection_view.z;
    if shading == SHADING_LIT {
        let g = material_gradients(input);
        return shade_lit(input, surface, base, front, surface_visibility(input.position.xy, opaque_depth), g);
    }
    if shading == SHADING_UNLIT {
        return base;
    }
    let g = material_gradients(input);
    if shading == SHADING_AMBIENT_OCCLUSION {
        let ao = surface_ao(input, surface, g);
        return vec3f(clamp(ao * surface_visibility(input.position.xy, opaque_depth), 0.0, 1.0));
    }
    if shading == SHADING_NORMALS {
        let base_normal = facing_normal(input, front, geometric_normal(g));
        let n = surface_normal(input, surface, g, front, base_normal);
        return clamp(n * 0.5 + vec3f(0.5), vec3f(0.0), vec3f(1.0));
    }
    return base;
}

fn shade_lit(input: Varyings, surface: SurfaceData, base: vec3f, front: bool, visibility: f32, g: MaterialGradients) -> vec3f {
    let geometric = geometric_normal(g);
    let base_normal = facing_normal(input, front, geometric);
    if (surface.flags.w & MATERIAL_UNLIT) != 0u {
        let unlit = MaterialInput(input.world, base_normal, input.uv0, input.uv1, base, base, 1.0, 0.0);
        return apply_fog(material_color(unlit), input.world);
    }
    let metal_rough = sample_material(metal_rough_image, metal_rough_sampler, material_coordinates(input, surface, g, 1u));
    let metal = clamp(surface.surface.x * metal_rough.b, 0.0, 1.0);
    let rough = clamp(surface.surface.y * metal_rough.g, 0.045, 1.0);
    let ao = surface_ao(input, surface, g);
    let emissive = sample_material(emissive_image, emissive_sampler, material_coordinates(input, surface, g, 4u)).rgb;
    let n = surface_normal(input, surface, g, front, base_normal);
    let v = unit(select(-view.forward.xyz, view.eye.xyz - input.world, view.eye.w != 0.0), n);
    let f0 = mix(vec3(0.04), base, metal);
    let coat = coat_layer(input, surface, g, front, base_normal);
    let sheen = sheen_layer(input, surface, g);
    let has_sheen = any(sheen.color > vec3f(0.0));
    let no_v = clamp(dot(n, v), 0.0, 1.0);
    let sheen_strength = clamp(max(sheen.color.r, max(sheen.color.g, sheen.color.b)), 0.0, 1.0);
    var sheen_view_albedo = 0.0;
    var sheen_light = vec3f(0.0);
    if has_sheen {
        sheen_view_albedo = brdf_lookup(no_v, sheen.roughness).z;
        sheen_light = sheen.color * view.ambient.rgb * (sheen_view_albedo * ao * visibility);
    }
    var indirect = view.ambient.rgb * base * ((1.0 - metal) * visibility);
    var coat_light = vec3f(0.0);
    if view.counts.y != 0u || reflection_data.info.x != 0u {
        let specular = specular_environment(n, v, rough, f0, input.position.xy, input.world);
        let ks = clamp(specular.reflectance, vec3(0.0), vec3(1.0));
        if view.counts.y != 0u {
            indirect += diffuse_environment(n) * base * (vec3(1.0) - ks) * ((1.0 - metal) * visibility);
        }
        indirect += specular.radiance * ks * specular_occlusion(no_v, visibility, rough);
        if coat.amount > 0.0 {
            let reflected = specular_environment(coat.normal, v, coat.roughness, vec3f(0.04), input.position.xy, input.world);
            let coat_no_v = clamp(dot(coat.normal, v), 0.0, 1.0);
            coat_light += reflected.radiance * reflected.reflectance * (ao * specular_occlusion(coat_no_v, visibility, coat.roughness));
        }
        if has_sheen {
            let spread = max(0.45, sheen.roughness);
            let radiance = environment_radiance(n, v, spread, input.position.xy, input.world);
            sheen_light += sheen.color * radiance * (sheen_view_albedo * ao * specular_occlusion(no_v, visibility, spread));
        }
    }
    var outgoing = indirect * (ao * (1.0 - sheen_strength * sheen_view_albedo));
    let receives_shadows = (draws[input.draw_index].flags & NO_SHADOW_RECEIVER) == 0u;
    let rotation = shadow_rotation(input.position.xy);
    let local_range = cluster_lights(input.position.xy, input.world);
    let light_count = view.counts.w + local_range.y - local_range.x;
    var sheen_smith: CharlieSmith;
    var sheen_lambda = 0.0;
    if has_sheen && no_v > 0.0 && light_count != 0u {
        sheen_smith = charlie_smith(sheen.roughness);
        sheen_lambda = charlie_lambda(no_v, sheen_smith);
    }
    for (var visit = 0u; visit < light_count; visit += 1u) {
        let index = clustered_light_index(visit, local_range.x);
        let light = lights[index];
        let l = toward_light(light, input.world);
        if l.w == 0.0 {
            continue;
        }
        var visibility = 1.0;
        if receives_shadows {
            if view.counts.z == index + 1u {
                visibility = directional_shadow(input.world, geometric, l.xyz, rotation, light.shadow_filter.xyz, g);
            } else if light.shadow_base != 0u {
                visibility = local_shadow(light, input.world, geometric, l.xyz, rotation, g);
            }
        }
        let radiance = light.radiance * (l.w * visibility);
        var base_scale = 1.0;
        if has_sheen {
            let no_l = dot(n, l.xyz);
            if no_l > 0.0 {
                let sheen_light_albedo = brdf_lookup(no_l, sheen.roughness).z;
                base_scale = 1.0 - sheen_strength * max(sheen_view_albedo, sheen_light_albedo);
                if no_v > 0.0 {
                    sheen_light += direct_sheen(sheen, n, v, l.xyz, vec2f(no_l, no_v), sheen_lambda, sheen_smith) * radiance;
                }
            }
        }
        outgoing += direct_brdf(base, f0, metal, rough, n, v, l.xyz) * (radiance * base_scale);
        if coat.amount > 0.0 {
            coat_light += direct_brdf(vec3f(0.0), vec3f(0.04), 1.0, coat.roughness, coat.normal, v, l.xyz) * radiance;
        }
    }
    outgoing += sheen_light + surface.emissive_cutoff.rgb * emissive;
    if coat.amount > 0.0 {
        let coat_fresnel = fresnel(vec3f(0.04), clamp(dot(coat.normal, v), 0.0, 1.0)).r;
        outgoing = outgoing * (1.0 - coat.amount * coat_fresnel) + coat_light * coat.amount;
    }
    let shaded = material_color(MaterialInput(input.world, n, input.uv0, input.uv1, base, outgoing, rough, metal));
    return apply_fog(shaded, input.world);
}

fn opaque_color(input: Varyings, front: bool) -> vec4f {
    let surface = surfaces[draws[input.draw_index].surface_index];
    let base = base_color(input, surface);
    return vec4(shade(input, surface, base.rgb, front, true), 1.0);
}

fn masked_color(input: Varyings, front: bool) -> vec4f {
    let surface = surfaces[draws[input.draw_index].surface_index];
    let base = base_color(input, surface);
    let shaded = shade(input, surface, base.rgb, front, true);
    if base.a < surface.emissive_cutoff.w {
        discard;
    }
    return vec4(shaded, 1.0);
}

fn blended_color(input: Varyings, front: bool) -> vec4f {
    let surface = surfaces[draws[input.draw_index].surface_index];
    let base = base_color(input, surface);
    return vec4(shade(input, surface, base.rgb, front, false) * base.a, base.a);
}

@fragment
fn fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return opaque_color(input, front);
}

@fragment
fn fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return masked_color(input, front);
}

@fragment
fn fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return blended_color(input, front);
}

// Both levels use the same pixel mask. Depth, color and outline keep identical coverage.
fn clip_lod(input: Varyings) {
    let t = bitcast<f32>(draws[input.draw_index].morph.w);
    let pixel = floor(input.position.xy);
    let noise = fract(52.9829189 * fract(dot(pixel, vec2f(0.06711056, 0.00583715))));
    if (noise < abs(t)) == (t > 0.0) {
        discard;
    }
}

@fragment
fn fs_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let color = opaque_color(input, front);
    clip_lod(input);
    return color;
}

@fragment
fn fs_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let color = masked_color(input, front);
    clip_lod(input);
    return color;
}

@fragment
fn fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let color = blended_color(input, front);
    clip_lod(input);
    return color;
}

@fragment
fn fs_shadow_mask(input: ShadowVertex) {
    let surface = surfaces[draws[input.draw_index].surface_index];
    let uv = material_uv(input.uv0, input.uv1, surface, 0u);
    let alpha = textureSample(base_image, base_sampler, uv).a * surface.base_color.a * input.alpha;
    if alpha < surface.emissive_cutoff.w {
        discard;
    }
}

fn apply_depth_mask(input: Varyings) {
    let surface = surfaces[draws[input.draw_index].surface_index];
    if base_color(input, surface).a < surface.emissive_cutoff.w {
        discard;
    }
}

@if(DEPTH_MASK)
@fragment
fn fs_depth_mask(input: Varyings) {
    apply_depth_mask(input);
}

@if(DEPTH_MASK)
@fragment
fn fs_wireframe() -> @location(0) vec4f {
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@if(DEPTH_MASK)
@fragment
fn fs_outline() -> @location(0) f32 {
    return 1.0;
}

@if(DEPTH_MASK)
@fragment
fn fs_outline_mask(input: Varyings) -> @location(0) f32 {
    apply_depth_mask(input);
    return 1.0;
}

@if(DEPTH_MASK)
@fragment
fn fs_outline_blend(input: Varyings) -> @location(0) f32 {
    let surface = surfaces[draws[input.draw_index].surface_index];
    return base_color(input, surface).a;
}

@fragment
fn fs_depth_lod(input: Varyings) {
    clip_lod(input);
}

@fragment
fn fs_depth_mask_lod(input: Varyings) {
    apply_depth_mask(input);
    clip_lod(input);
}

@fragment
fn fs_wireframe_lod(input: Varyings) -> @location(0) vec4f {
    clip_lod(input);
    return vec4f(0.18, 0.85, 0.96, 1.0);
}

@fragment
fn fs_outline_lod(input: Varyings) -> @location(0) f32 {
    clip_lod(input);
    return 1.0;
}

@fragment
fn fs_outline_mask_lod(input: Varyings) -> @location(0) f32 {
    apply_depth_mask(input);
    clip_lod(input);
    return 1.0;
}

@fragment
fn fs_outline_blend_lod(input: Varyings) -> @location(0) f32 {
    let surface = surfaces[draws[input.draw_index].surface_index];
    let alpha = base_color(input, surface).a;
    clip_lod(input);
    return alpha;
}

struct SkyVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) clip: vec2<f32>,
};

@vertex
fn vs_sky(@builtin(vertex_index) vertex: u32) -> SkyVertex {
    let clip = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0))[vertex];
    return SkyVertex(vec4(clip, 0.0, 1.0), clip);
}

@fragment
fn fs_sky(input: SkyVertex) -> @location(0) vec4<f32> {
    if view.counts.y != 0u {
        let near = view.clip_to_world * vec4(input.clip, 1.0, 1.0);
        let far = view.clip_to_world * vec4(input.clip, 0.0, 1.0);
        let direction = unit(far.xyz - near.xyz * (far.w / near.w), view.forward.xyz);
        let color = environment(direction);
        return vec4(color.rgb * (color.a * view.fog.near_center.w), color.a);
    }
    return vec4(
        view.sky_color.rgb * (view.environment.x * view.sky_color.a * view.fog.near_center.w),
        view.sky_color.a,
    );
}

fn material_color(input: MaterialInput) -> vec3f {
    return input.shaded_color;
}
