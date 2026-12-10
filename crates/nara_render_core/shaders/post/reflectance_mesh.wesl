// Shared outputs.
struct nara_surface_Reflectance {
    @location(0) normal_roughness: vec4f,
    @location(1) f0_weight: vec4f,
    @location(2) environment: vec4f,
};

// Full PBR layer attenuation.
fn nara_surface_layer_weight(input: Varyings, stock: SurfaceData, g: MaterialGradients, front: bool, normal: vec3f, v: vec3f) -> f32 {
    let coat = coat_layer(input, stock, g, front, facing_normal(input, front, geometric_normal(g)));
    let sheen = sheen_layer(input, stock, g);
    let sheen_strength = clamp(max(sheen.color.r, max(sheen.color.g, sheen.color.b)), 0.0, 1.0);
    let sheen_albedo = brdf_lookup(dot(normal, v), sheen.roughness).z;
    let coat_fresnel = fresnel(vec3f(0.04), clamp(dot(coat.normal, v), 0.0, 1.0)).r;
    return (1.0 - sheen_strength * sheen_albedo) * (1.0 - coat.amount * coat_fresnel);
}

// Lean PBR layer attenuation.
fn nara_surface_layer_weight(input: Varyings, stock: SurfaceData, g: MaterialGradients, front: bool, normal: vec3f, v: vec3f) -> f32 {
    return 1.0;
}

// Lit material replay.
fn nara_surface_reflectance(input: Varyings, stock: SurfaceData, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool) -> nara_surface_Reflectance {
    let draw = draws[input.draw_index];
    if (stock.flags.w & MATERIAL_UNLIT) != 0u {
        return nara_surface_Reflectance(vec4f(0.0), vec4f(0.0), vec4f(0.0));
    }
    let n = surface.world_normal;
    let v = unit(select(-view.forward.xyz, -input.relative, view.eye.w != 0.0), n);
    let no_v = clamp(dot(n, v), 0.0, 1.0);
    let f0 = clamp(material_f0(surface.base_color.rgb, surface.metallic, stock.transmission.y), vec3f(0.0), vec3f(1.0));
    let visibility = surface_visibility(input.position.xy, (draw.flags & USES_SCENE_COLOR) == 0u);
    let weight = surface.ao * specular_occlusion(no_v, visibility, surface.roughness)
        * nara_surface_layer_weight(input, stock, g, front, n, v);
    let transmission = fog_path(input.relative, view.fog, vec4f(0.0, 0.0, 0.0, view.eye.w), view.forward.xyz).w
        * nara_surface_fog(input).a;
    var environment = vec3f(0.0);
    if view.counts.y != 0u || probe_data.header.reflection_count != 0u {
        let specular = specular_environment(n, v, surface.roughness, f0, input.position.xy, input.world);
        environment = specular.radiance * clamp(specular.reflectance, vec3f(0.0), vec3f(1.0))
            * (weight * transmission * view.fog.near_center.w);
    }
    return nara_surface_Reflectance(
        vec4f(normalize(nara_surface_view.world_to_view_normal * n), surface.roughness),
        vec4f(f0, weight * transmission), vec4f(min(environment, vec3f(65504.0)), 0.0),
    );
}

// Unlit material replay.
fn nara_surface_reflectance(input: Varyings, stock: SurfaceData, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool) -> nara_surface_Reflectance {
    return nara_surface_Reflectance(vec4f(0.0), vec4f(0.0), vec4f(0.0));
}

// Material replay entry points.
fn nara_surface_replay(input: Varyings, front: bool, masked: bool, dithered: bool) -> nara_surface_Reflectance {
    let stock = surfaces[draws[input.draw_index].surface_index];
    let gradients = material_gradients(input);
    let mapped = material_varyings(input, stock, gradients, front);
    let surface = material_surface(mapped, input.uv, stock, gradients, front);
    let reflectance = nara_surface_reflectance(mapped, stock, surface, gradients, front);
    if masked {
        clip_alpha(surface);
    }
    if dithered {
        clip_lod(input);
    }
    return reflectance;
}

@fragment
fn nara_surface_fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_Reflectance {
    return nara_surface_replay(input, front, false, false);
}

@fragment
fn nara_surface_fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_Reflectance {
    return nara_surface_replay(input, front, true, false);
}

@fragment
fn nara_surface_fs_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_Reflectance {
    return nara_surface_replay(input, front, false, true);
}

@fragment
fn nara_surface_fs_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_Reflectance {
    return nara_surface_replay(input, front, true, true);
}
