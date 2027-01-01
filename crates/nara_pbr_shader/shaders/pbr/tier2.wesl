import package::core::math::{PI, unit};
import package::pbr::bindings::surfaces;
import package::pbr::brdf::{BrdfTerms, brdf_terms, fresnel, ggx_distribution};
import package::pbr::fragment::{MaterialGradients, material_coordinates, sample_scalar_map, tangent_frame};
import package::pbr::ibl::{EnvironmentSpecular, brdf_lookup, environment_radiance};
import package::pbr::vertex::Varyings;
import package::pbr::numeric::{finite_rgb, finite_scalar};

struct AnisotropicLobe {
    frame: mat3x3f,
    alpha: vec2f,
    enabled: bool,
};

fn anisotropic_lobe(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool, n: vec3f, rough: f32) -> AnisotropicLobe {
    let alpha = rough * rough;
    var lobe = AnisotropicLobe(mat3x3f(), vec2f(alpha), false);
    var strength = saturate(finite_scalar(surfaces[surface_index].anisotropy_height.x, 0.0));
    if strength <= 0.0 {
        return lobe;
    }
    let coord = material_coordinates(input, surface_index, g, 13u);
    var direction = vec2f(1.0, 0.0);
    if (surfaces[surface_index].flags.z & (1u << 13u)) != 0u {
        let mapped = vec2f(sample_scalar_map(surfaces[surface_index].layer_sources[6], coord), sample_scalar_map(surfaces[surface_index].layer_sources[7], coord));
        direction = mapped * 2.0 - 1.0;
        if dot(direction, direction) < 1e-6 {
            direction = vec2f(1.0, 0.0);
        }
        strength *= sample_scalar_map(surfaces[surface_index].layer_sources[8], coord);
    }
    let frame = tangent_frame(input, surface_index, g, front, n, 13u, coord);
    let angle = finite_scalar(surfaces[surface_index].anisotropy_height.y, 0.0);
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

struct AnisotropicReflection {
    normal: vec3f,
    spread: vec3f,
    roughness: f32,
};

fn anisotropic_reflection(n: vec3f, v: vec3f, rough: f32, lobe: AnisotropicLobe) -> AnisotropicReflection {
    if !lobe.enabled {
        return AnisotropicReflection(n, vec3f(0.0), rough);
    }
    let width = sqrt(max(lobe.alpha.x * lobe.alpha.x - lobe.alpha.y * lobe.alpha.y, 0.0));
    let narrow = lobe.frame[1];
    let bent = unit(v - narrow * dot(narrow, v), n);
    let normal = unit(mix(n, bent, width * 0.5), n);
    let wide = lobe.frame[0];
    let spread = unit(wide - normal * dot(wide, normal), wide) * width;
    return AnisotropicReflection(normal, spread, sqrt(sqrt(lobe.alpha.x * lobe.alpha.y)));
}

fn tier2_specular_environment(reflection: AnisotropicReflection, n: vec3f, v: vec3f, rough: f32,
    f0: vec3f, pixel: vec2f, relative: vec3f,
) -> EnvironmentSpecular {
    // The cubemap mips supply the narrow-axis filter. Offset two taps along the wide axis.
    let normal = reflection.normal;
    let spread = reflection.spread;
    // Keep one probe/sky call site and preserve the original pairwise sum.
    var radiance = vec3f(0.0);
    var left = vec3f(0.0);
    for (var tap = 0u; tap < 3u; tap += 1u) {
        var direction = normal;
        if tap == 1u {
            direction = unit(normal - spread, normal);
        } else if tap == 2u {
            direction = unit(normal + spread, normal);
        }
        let sample_radiance = environment_radiance(direction, v, rough, pixel, relative);
        if tap == 0u {
            radiance = sample_radiance;
            if all(spread == vec3f(0.0)) {
                break;
            }
        } else if tap == 1u {
            left = sample_radiance;
        } else {
            radiance = radiance * 0.5 + (left + sample_radiance) * 0.25;
        }
    }
    let brdf = brdf_lookup(dot(n, v), reflection.roughness).xy;
    return EnvironmentSpecular(radiance, f0 * brdf.x + brdf.y);
}

struct SubsurfaceLobe {
    tint: vec3f,
    amount: f32,
    wrap: f32,
};

fn subsurface_lobe(input: Varyings, surface_index: u32, g: MaterialGradients) -> SubsurfaceLobe {
    var amount = 0.0;
    let radius = max(finite_scalar(surfaces[surface_index].anisotropy_height.w, 0.0), 0.0);
    if surfaces[surface_index].subsurface.w > 0.0 && radius > 0.0 {
        amount = clamp(surfaces[surface_index].subsurface.w * sample_scalar_map(
            surfaces[surface_index].layer_sources[5], material_coordinates(input, surface_index, g, 12u),
        ), 0.0, 1.0);
    }
    return SubsurfaceLobe(saturate(finite_rgb(surfaces[surface_index].subsurface.rgb, vec3f(0.0))), finite_scalar(amount, 0.0), radius / (1.0 + radius));
}

fn direct_tier2(base: vec3f, f0: vec3f, metal: f32, rough: f32, n: vec3f, v: vec3f, l: vec3f,
    transmitted: f32, anisotropy: AnisotropicLobe, subsurface: SubsurfaceLobe,
) -> BrdfTerms {
    if transmitted == 0.0 && !anisotropy.enabled && subsurface.amount == 0.0 {
        return brdf_terms(base, f0, metal, rough, n, v, l);
    }
    let n_dot_l = dot(n, l);
    let no_l = max(0.0, n_dot_l);
    let n_dot_v = dot(n, v);
    let no_v = max(0.0001, n_dot_v);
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
    let no_h = saturate(dot(n, h));
    if !(no_l > 0.0 && n_dot_v > 0.0 && no_h > 0.0) {
        return BrdfTerms(diffuse_light, vec3f(0.0));
    }
    let a2 = pow(rough, 4.0);
    var distribution = ggx_distribution(no_h, a2);
    var smith_v = sqrt(no_v * no_v * (1.0 - a2) + a2);
    var smith_l = sqrt(no_l * no_l * (1.0 - a2) + a2);
    if anisotropy.enabled {
        let basis = transpose(anisotropy.frame);
        let alpha = anisotropy.alpha;
        let stretched_h = vec3f((basis * h).xy / alpha, no_h);
        let e = max(dot(stretched_h, stretched_h), 0.0001);
        distribution = 1.0 / max(PI * alpha.x * alpha.y * e * e, 1e-12);
        smith_v = length(vec3f((basis * v).xy * alpha, no_v));
        smith_l = length(vec3f((basis * l).xy * alpha, no_l));
    }
    let visibility = 0.5 / max(no_l * smith_v + no_v * smith_l, 0.0001);
    return BrdfTerms(diffuse_light, f * (no_l * distribution * visibility));
}
