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

fn nara_surface_lobe(input: Varyings, stock: SurfaceData, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool, v: vec3f) -> nara_surface_Lobe {
    let n = surface.world_normal;
    let rough = surface.roughness;
    let lobe = anisotropic_reflection(n, v, rough, anisotropic_lobe(input, stock, g, front, n, rough));
    return nara_surface_Lobe(lobe.normal, lobe.spread, lobe.roughness);
}

fn nara_surface_environment(lobe: nara_surface_Lobe, surface: SurfaceOverrideOutput, v: vec3f, f0: vec3f, input: Varyings) -> EnvironmentSpecular {
    let reflection = AnisotropicReflection(lobe.normal, lobe.spread, lobe.roughness);
    return tier2_specular_environment(reflection, surface.world_normal, v, surface.roughness, f0, input.position.xy, input.world);
}

// Lean PBR layer attenuation.
fn nara_surface_layer_weight(input: Varyings, stock: SurfaceData, g: MaterialGradients, front: bool, normal: vec3f, v: vec3f) -> f32 {
    return 1.0;
}

fn nara_surface_lobe(input: Varyings, stock: SurfaceData, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool, v: vec3f) -> nara_surface_Lobe {
    return nara_surface_Lobe(surface.world_normal, vec3f(0.0), surface.roughness);
}

fn nara_surface_environment(lobe: nara_surface_Lobe, surface: SurfaceOverrideOutput, v: vec3f, f0: vec3f, input: Varyings) -> EnvironmentSpecular {
    return specular_environment(lobe.normal, v, lobe.roughness, f0, input.position.xy, input.world);
}

// Lit material replay.
struct nara_surface_Lobe {
    normal: vec3f,
    spread: vec3f,
    roughness: f32,
};

fn nara_surface_reflectance(input: Varyings, stock: SurfaceData, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool) -> nara_surface_Reflectance {
    let draw = draws[input.draw_index];
    if (stock.flags.w & MATERIAL_UNLIT) != 0u {
        return nara_surface_Reflectance(vec4f(0.0), vec4f(0.0), vec4f(0.0));
    }
    let n = surface.world_normal;
    let v = unit(select(-view.forward.xyz, -input.relative, view.eye.w != 0.0), n);
    let lobe = nara_surface_lobe(input, stock, surface, g, front, v);
    let no_v = clamp(dot(n, v), 0.0, 1.0);
    let f0 = clamp(material_f0(surface.base_color.rgb, surface.metallic, stock.transmission.y), vec3f(0.0), vec3f(1.0));
    let visibility = surface_visibility(input.position.xy, (draw.flags & USES_SCENE_COLOR) == 0u);
    let weight = surface.ao * specular_occlusion(no_v, visibility, surface.roughness)
        * nara_surface_layer_weight(input, stock, g, front, n, v);
    let transmission = fog_path(input.relative, view.fog, vec4f(0.0, 0.0, 0.0, view.eye.w), view.forward.xyz).w
        * nara_surface_fog(input).a;
    var environment = vec3f(0.0);
    if view.counts.y != 0u || probe_data.header.reflection_count != 0u {
        let specular = nara_surface_environment(lobe, surface, v, f0, input);
        environment = specular.radiance * clamp(specular.reflectance, vec3f(0.0), vec3f(1.0))
            * (weight * transmission * view.fog.near_center.w);
    }
    let view_normal = normalize(nara_surface_view.world_to_view_normal * lobe.normal);
    let width = length(lobe.spread);
    var angle = 0.0;
    if width > 0.0 {
        let basis = nara_surface_reflection_basis(view_normal);
        let spread = transpose(basis) * (nara_surface_view.world_to_view_normal * lobe.spread);
        angle = atan2(spread.y, spread.x);
    }
    return nara_surface_Reflectance(
        vec4f(view_normal * (1.0 + width), surface.roughness),
        vec4f(f0, weight * transmission), vec4f(min(environment, vec3f(65504.0)), angle),
    );
}

// Unlit material replay.
fn nara_surface_reflectance(input: Varyings, stock: SurfaceData, surface: SurfaceOverrideOutput, g: MaterialGradients, front: bool) -> nara_surface_Reflectance {
    return nara_surface_Reflectance(vec4f(0.0), vec4f(0.0), vec4f(0.0));
}

// Material replay entry points.
fn nara_surface_clip(input: Varyings, surface: SurfaceOverrideOutput, masked: bool, dithered: bool) {
    if masked {
        clip_alpha(surface);
    }
    if dithered {
        clip_lod(input);
    }
}

fn nara_surface_replay(input: Varyings, front: bool, masked: bool, dithered: bool) -> nara_surface_Reflectance {
    let stock = surfaces[draws[input.draw_index].surface_index];
    let gradients = material_gradients(input);
    let mapped = material_varyings(input, stock, gradients, front);
    let surface = material_surface(mapped, input.uv, stock, gradients, front);
    let reflectance = nara_surface_reflectance(mapped, stock, surface, gradients, front);
    nara_surface_clip(input, surface, masked, dithered);
    return reflectance;
}

fn nara_surface_replay_normal(input: Varyings, front: bool, masked: bool, dithered: bool) -> vec4f {
    let stock = surfaces[draws[input.draw_index].surface_index];
    let gradients = material_gradients(input);
    let mapped = material_varyings(input, stock, gradients, front);
    let surface = material_surface(mapped, input.uv, stock, gradients, front);
    nara_surface_clip(input, surface, masked, dithered);
    let geometric = geometric_normal(gradients);
    let toward_camera = unit(select(-view.forward.xyz, -input.relative, view.eye.w != 0.0), geometric);
    let normal = unit(surface.world_normal, geometric);
    let facing = faceForward(normal, -toward_camera, normal);
    return vec4f(normalize(nara_surface_view.world_to_view_normal * facing), 1.0);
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

@fragment
fn nara_surface_fs_normal_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, false, false);
}

@fragment
fn nara_surface_fs_normal_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, true, false);
}

@fragment
fn nara_surface_fs_normal_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, false, true);
}

@fragment
fn nara_surface_fs_normal_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, true, true);
}
