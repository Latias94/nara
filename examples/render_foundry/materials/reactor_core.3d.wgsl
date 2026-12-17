// Generated from reactor_core.3d.wesl; keep in sync with the shader-wesl parity test.
const nara_core_math_PI: f32 = 3.14159265359;

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let meridian = input.uv0.x * 6.2831853;
    let phase = input.world_position.y * material_parameters.scan_density + meridian;
    let twist = 1.35 * sin(meridian * 3.0);
    let band = pow(0.5 + 0.5 * sin(phase + twist), 4.0);
    let filaments = pow(0.5 + 0.5 * sin(3.0 * phase - 2.0 * twist), 10.0);
    let grazing = nara_pbr_brdf_fresnel(vec3f(0.035), max(0.0, dot(input.world_normal, input.view_direction))).x;
    let plasma = package_materials__1plasma_palette__1plasma_ramp(band + 0.22 * filaments, material_parameters.pulse_color);
    return input.shaded_color * 0.8 + plasma * (0.19 + 0.92 * band + 0.31 * filaments) + vec3f(0.3, 1.4, 1.92) * grazing * 0.58;
}

fn nara_core_math_unit(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
    let scale = max(abs(v.x), max(abs(v.y), abs(v.z)));
    if scale > 0.0 && scale < 3.402823e38 {
        return normalize(v / scale);
    }
    return fallback;
}

fn nara_pbr_brdf__1brdf_terms(albedo: vec3f, f0: vec3f, metal: f32, roughness: f32, n: vec3f, v: vec3f, l: vec3f) -> nara_pbr_brdf_BrdfTerms {
    let no_l = max(0.0, dot(n, l));
    if no_l == 0.0 {
        return nara_pbr_brdf_BrdfTerms(vec3f(0.0), vec3f(0.0));
    }
    let h = nara_core_math_unit(v + l, n);
    let no_v = max(0.0001, dot(n, v));
    let no_h = max(0.0, dot(n, h));
    let f = nara_pbr_brdf_fresnel(f0, clamp(dot(v, h), 0.0, 1.0));
    let a2 = pow(roughness, 4.0);
    let d = (no_h * a2 - no_h) * no_h + 1.0;
    let distribution = a2 / (nara_core_math_PI * d * d);
    let ggx_v = no_l * sqrt(no_v * no_v * (1.0 - a2) + a2);
    let ggx_l = no_v * sqrt(no_l * no_l * (1.0 - a2) + a2);
    let visibility = 0.5 / max(ggx_v + ggx_l, 0.0001);
    let diffuse = (vec3(1.0) - f) * albedo * ((1.0 - metal) / nara_core_math_PI);
    return nara_pbr_brdf_BrdfTerms(diffuse * no_l, f * (distribution * visibility * no_l));
}

fn nara_pbr_brdf__1direct_brdf(albedo: vec3<f32>, f0: vec3<f32>, metal: f32, roughness: f32, n: vec3<f32>, v: vec3<f32>, l: vec3<f32>) -> vec3<f32> {
    let terms = nara_pbr_brdf__1brdf_terms(albedo, f0, metal, roughness, n, v, l);
    return terms.diffuse + terms.specular;
}

fn nara_pbr_brdf__1material_f0(base: vec3f, metal: f32, ior: f32) -> vec3f {
    let f = (ior - 1.0) / (ior + 1.0);
    return mix(vec3f(f * f), base, metal);
}

fn nara_pbr_brdf_fresnel(f0: vec3<f32>, cos_theta: f32) -> vec3<f32> {
    return f0 + (vec3(1.0) - f0) * pow(1.0 - cos_theta, 5.0);
}

fn package_materials__1plasma_palette__1plasma_ramp(heat: f32, accent: vec3f) -> vec3f {
    let copper = vec3f(1.8, 0.34, 0.055);
    let gold = vec3f(3.6, 1.43, 0.3);
    return mix(mix(accent, copper, smoothstep(0.05, 0.7, heat)), gold, smoothstep(0.55, 1.0, heat));
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let phase = input.world_position.y * material_parameters.scan_density;
    let seam = input.uv0.x * 6.2831853;
    let microridges = pow(0.5 + 0.5 * sin(phase * 3.0 + seam * 4.0), 8.0);
    let roughness = mix(0.19, 0.52, 0.5 + 0.5 * sin(phase + seam));
    let metallic = mix(0.88, 0.28, microridges);
    let emissive = input.emissive + vec3f(0.88, 0.23, 0.07) * microridges * 0.55;
    return SurfaceOverrideOutput(input.base_color, input.world_normal, metallic, roughness, input.ao, emissive, input.alpha_cutoff);
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let p = input.local_position;
    let phase = input.time_seconds * 2.8 + input.instance_custom.x;
    let pulse = 0.026 * sin(phase) + 0.056 * sin(10.0 * p.y + 3.0 * p.x - phase) + 0.028 * sin(7.0 * p.z - 5.0 * p.x + 2.0 * phase);
    return VertexDisplacement(input.world_normal * pulse, input.world_normal, input.world_tangent);
}

struct nara_pbr_brdf_BrdfTerms {
    diffuse: vec3f,
    specular: vec3f
}

