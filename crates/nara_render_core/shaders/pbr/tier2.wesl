import package::core::math::{PI, unit};
import package::pbr::bindings::SurfaceData;
import package::pbr::brdf::{BrdfTerms, brdf_terms, fresnel};
import package::pbr::fragment::{MaterialGradients, material_coordinates, sample_scalar_map, tangent_frame};
import package::pbr::vertex::Varyings;

struct AnisotropicLobe {
    frame: mat3x3f,
    alpha: vec2f,
    enabled: bool,
};

fn anisotropic_lobe(input: Varyings, stock: SurfaceData, g: MaterialGradients, front: bool, n: vec3f, rough: f32) -> AnisotropicLobe {
    let alpha = rough * rough;
    var lobe = AnisotropicLobe(mat3x3f(), vec2f(alpha), false);
    var strength = stock.anisotropy_height.x;
    if strength <= 0.0 {
        return lobe;
    }
    let coord = material_coordinates(input, stock, g, 13u);
    var direction = vec2f(1.0, 0.0);
    if (stock.flags.z & (1u << 13u)) != 0u {
        let mapped = vec2f(sample_scalar_map(stock.layer_sources[6], coord), sample_scalar_map(stock.layer_sources[7], coord));
        direction = mapped * 2.0 - 1.0;
        if dot(direction, direction) < 1e-6 {
            direction = vec2f(1.0, 0.0);
        }
        strength *= sample_scalar_map(stock.layer_sources[8], coord);
    }
    let frame = tangent_frame(input, stock, g, front, n, 13u, coord);
    let angle = stock.anisotropy_height.y;
    let cs = cos(angle);
    let sn = sin(angle);
    direction = vec2f(cs * direction.x - sn * direction.y, sn * direction.x + cs * direction.y);
    let t = unit(frame * vec3f(direction, 0.0), vec3f(0.0));
    if strength > 0.0 && dot(t, t) > 0.0 {
        lobe.frame = mat3x3f(t, cross(n, t), n);
        lobe.alpha.x = mix(alpha, 1.0, clamp(strength, 0.0, 1.0) * clamp(strength, 0.0, 1.0));
        lobe.enabled = true;
    }
    return lobe;
}

struct SubsurfaceLobe {
    tint: vec3f,
    amount: f32,
    wrap: f32,
};

fn subsurface_lobe(input: Varyings, stock: SurfaceData, g: MaterialGradients) -> SubsurfaceLobe {
    var amount = 0.0;
    let radius = stock.anisotropy_height.w;
    if stock.subsurface.w > 0.0 && radius > 0.0 {
        amount = clamp(stock.subsurface.w * sample_scalar_map(
            stock.layer_sources[5], material_coordinates(input, stock, g, 12u),
        ), 0.0, 1.0);
    }
    return SubsurfaceLobe(stock.subsurface.rgb, amount, radius / (1.0 + radius));
}

fn direct_tier2(base: vec3f, f0: vec3f, metal: f32, rough: f32, n: vec3f, v: vec3f, l: vec3f,
    transmitted: f32, anisotropy: AnisotropicLobe, subsurface: SubsurfaceLobe,
) -> BrdfTerms {
    if transmitted == 0.0 && !anisotropy.enabled && subsurface.amount == 0.0 {
        return brdf_terms(base, f0, metal, rough, n, v, l);
    }
    let n_dot_l = dot(n, l);
    let no_l = max(0.0, n_dot_l);
    let no_v = max(0.0001, dot(n, v));
    let h = unit(v + l, n);
    let f = fresnel(f0, clamp(dot(v, h), 0.0, 1.0));
    let diffuse = base * ((1.0 - metal) * (1.0 - transmitted) / PI);
    let wrap = subsurface.wrap * 0.5;
    let wrapped = max(0.0, (n_dot_l + wrap) / (1.0 + wrap));
    let backlit = max(0.0, -n_dot_l) * pow(max(0.0, dot(v, -l)), 4.0) * subsurface.wrap;
    let through = (vec3f(1.0) - fresnel(f0, clamp(abs(n_dot_l), 0.0, 1.0)))
        * (vec3f(1.0) - fresnel(f0, clamp(no_v, 0.0, 1.0)));
    let diffuse_light = diffuse * mix((vec3f(1.0) - f) * no_l,
        through * subsurface.tint * (wrapped + backlit), subsurface.amount);
    if no_l == 0.0 {
        return BrdfTerms(diffuse_light, vec3f(0.0));
    }
    let no_h = max(0.0, dot(n, h));
    let a2 = pow(rough, 4.0);
    let d = (no_h * a2 - no_h) * no_h + 1.0;
    var distribution = a2 / (PI * d * d);
    var smith_v = sqrt(no_v * no_v * (1.0 - a2) + a2);
    var smith_l = sqrt(no_l * no_l * (1.0 - a2) + a2);
    if anisotropy.enabled {
        let basis = transpose(anisotropy.frame);
        let alpha = anisotropy.alpha;
        let stretched_h = vec3f((basis * h).xy / alpha, no_h);
        let e = dot(stretched_h, stretched_h);
        distribution = 1.0 / (PI * alpha.x * alpha.y * e * e);
        smith_v = length(vec3f((basis * v).xy * alpha, no_v));
        smith_l = length(vec3f((basis * l).xy * alpha, no_l));
    }
    let visibility = 0.5 / max(no_l * smith_v + no_v * smith_l, 0.0001);
    return BrdfTerms(diffuse_light, f * (no_l * distribution * visibility));
}
