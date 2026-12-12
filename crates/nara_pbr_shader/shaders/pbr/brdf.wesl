import package::core::math::{PI, unit};

public fn fresnel(f0: vec3<f32>, cos_theta: f32) -> vec3<f32> {
    return f0 + (vec3(1.0) - f0) * pow(1.0 - cos_theta, 5.0);
}

public fn direct_brdf(
    albedo: vec3<f32>, f0: vec3<f32>, metal: f32, roughness: f32,
    n: vec3<f32>, v: vec3<f32>, l: vec3<f32>,
) -> vec3<f32> {
    let terms = brdf_terms(albedo, f0, metal, roughness, n, v, l);
    return terms.diffuse + terms.specular;
}

struct BrdfTerms {
    diffuse: vec3f,
    specular: vec3f,
};

fn brdf_terms(albedo: vec3f, f0: vec3f, metal: f32, roughness: f32, n: vec3f, v: vec3f, l: vec3f) -> BrdfTerms {
    let no_l = max(0.0, dot(n, l));
    if no_l == 0.0 {
        return BrdfTerms(vec3f(0.0), vec3f(0.0));
    }
    let h = unit(v + l, n);
    let no_v = max(0.0001, dot(n, v));
    let no_h = max(0.0, dot(n, h));
    let f = fresnel(f0, clamp(dot(v, h), 0.0, 1.0));
    let a2 = pow(roughness, 4.0);
    let d = (no_h * a2 - no_h) * no_h + 1.0;
    let distribution = a2 / (PI * d * d);
    let ggx_v = no_l * sqrt(no_v * no_v * (1.0 - a2) + a2);
    let ggx_l = no_v * sqrt(no_l * no_l * (1.0 - a2) + a2);
    let visibility = 0.5 / max(ggx_v + ggx_l, 0.0001);
    let diffuse = (vec3(1.0) - f) * albedo * ((1.0 - metal) / PI);
    return BrdfTerms(diffuse * no_l, f * (distribution * visibility * no_l));
}

fn material_f0(base: vec3f, metal: f32, ior: f32) -> vec3f {
    let f = (ior - 1.0) / (ior + 1.0);
    return mix(vec3f(f * f), base, metal);
}
