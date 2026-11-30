import package::core::math::{PI, unit};
import package::pbr::bindings::{sky_image, sky_sampler, view};
import package::pbr::irradiance::{IRRADIANCE_TERMS, irradiance_basis};
import package::pbr::reflections::{local_reflection, sample_camera_reflection};

@group(0) @binding(9) var<uniform> ibl_irradiance: array<vec4f, IRRADIANCE_TERMS>;
@group(0) @binding(11) var<storage, read> ibl_brdf_lut: array<vec2u>;

const SKY_PROCEDURAL: u32 = 2u;
const SKY_HDR: u32 = 3u;
const BRDF_LUT_SIZE: u32 = 128u;

fn ibl_sky(direction: vec3f) -> vec3f {
    if view.counts.y == 1u || view.counts.y == SKY_HDR {
        return sample_camera_reflection(direction, 0.0);
    }
    return vec3f(0.0);
}

// Stores E / PI. Multiply by the diffuse reflectance and Fresnel energy split.
fn ibl_diffuse(normal: vec3<f32>) -> vec3<f32> {
    let basis = irradiance_basis(normal);
    var result = vec3f(0.0);
    for (var i = 0u; i < IRRADIANCE_TERMS; i += 1u) {
        result += ibl_irradiance[i].rgb * basis[i];
    }
    return max(result, vec3f(0.0));
}

struct EnvironmentSpecular {
    radiance: vec3<f32>,
    reflectance: vec3<f32>,
};

fn brdf_texel(index: vec2u) -> vec3f {
    let packed = ibl_brdf_lut[index.y * BRDF_LUT_SIZE + index.x];
    return vec3f(unpack2x16unorm(packed.x), unpack2x16unorm(packed.y).x);
}

// Bilinear sampling of the packed GGX split sum and Charlie directional albedo.
fn brdf_lookup(cosine: f32, roughness: f32) -> vec3f {
    let max_index = BRDF_LUT_SIZE - 1u;
    let position = clamp(vec2f(cosine, roughness) * f32(BRDF_LUT_SIZE) - 0.5,
        vec2f(0.0), vec2f(f32(max_index)));
    let lo = vec2u(position);
    let hi = min(lo + 1u, vec2u(max_index));
    let fraction = fract(position);
    let a = mix(brdf_texel(lo), brdf_texel(vec2u(hi.x, lo.y)), fraction.x);
    let b = mix(brdf_texel(vec2u(lo.x, hi.y)), brdf_texel(hi), fraction.x);
    return mix(a, b, fraction.y);
}

fn procedural_environment(direction: vec3f) -> vec4f {
    let pole = select(view.sky_ground, view.sky_zenith, direction.y >= 0.0);
    return mix(view.sky_color, pole, abs(direction.y));
}

fn environment(direction: vec3<f32>) -> vec4<f32> {
    if view.counts.y == SKY_HDR {
        return vec4(ibl_sky(direction), 1.0);
    }
    if view.counts.y == SKY_PROCEDURAL {
        return procedural_environment(direction);
    }
    var u = 0.5;
    if any(direction.xz != vec2(0.0)) {
        u += atan2(direction.z, direction.x) / (2.0 * PI);
    }
    let v = acos(clamp(direction.y, -1.0, 1.0)) / PI;
    return vec4(textureSampleLevel(sky_image, sky_sampler, vec2(u, v), 0.0).rgb, 1.0);
}

fn diffuse_environment(n: vec3<f32>) -> vec3<f32> {
    if view.counts.y != SKY_PROCEDURAL {
        return ibl_diffuse(n);
    }
    // Cosine-convolve the l=0, 1, 2 terms of the piecewise-linear sky gradient.
    let y = n.y;
    let odd = (view.sky_zenith.rgb - view.sky_ground.rgb) * 0.5;
    let even = (view.sky_zenith.rgb + view.sky_ground.rgb) * 0.5 - view.sky_color.rgb;
    let p2 = 0.5 * (3.0 * y * y - 1.0);
    return max(view.sky_color.rgb + odd * ((2.0 / 3.0) * y) + even * (0.5 + 0.15625 * p2), vec3(0.0));
}

fn procedural_radiance(n: vec3f, reflection: vec3f, rough: f32) -> vec3f {
    let axis = unit(mix(reflection, n, rough * rough), n);
    let up = select(vec3(0.0, 1.0, 0.0), vec3(1.0, 0.0, 0.0), abs(axis.y) > 0.9);
    let tangent = unit(cross(up, axis), vec3(0.0, 0.0, 1.0));
    let bitangent = cross(axis, tangent);
    let spread = rough * rough;
    // Widen the procedural sky's angular footprint for rough materials.
    let center = procedural_environment(axis).rgb;
    let ring = procedural_environment(unit(axis + tangent * spread, axis)).rgb
        + procedural_environment(unit(axis - tangent * spread, axis)).rgb
        + procedural_environment(unit(axis + bitangent * spread, axis)).rgb
        + procedural_environment(unit(axis - bitangent * spread, axis)).rgb;
    return mix(center, ring * 0.25, rough);
}

fn environment_radiance(n: vec3f, v: vec3f, rough: f32, pixel: vec2f, world: vec3f) -> vec3f {
    let ray = reflect(-v, n);
    var radiance = vec3f(0.0);
    if view.counts.y == SKY_PROCEDURAL {
        radiance = procedural_radiance(n, ray, rough);
    } else if view.counts.y == 1u || view.counts.y == SKY_HDR {
        radiance = sample_camera_reflection(ray, rough);
    }
    return local_reflection(pixel, world, ray, rough, radiance);
}

fn ibl_specular(n: vec3f, v: vec3f, rough: f32, f0: vec3f) -> EnvironmentSpecular {
    var radiance = vec3f(0.0);
    if view.counts.y == 1u || view.counts.y == SKY_HDR {
        radiance = sample_camera_reflection(reflect(-v, n), rough);
    }
    let brdf = brdf_lookup(dot(n, v), rough).xy;
    return EnvironmentSpecular(radiance, f0 * brdf.x + brdf.y);
}

fn specular_environment(n: vec3f, v: vec3f, rough: f32, f0: vec3f, pixel: vec2f, world: vec3f) -> EnvironmentSpecular {
    let brdf = brdf_lookup(dot(n, v), rough).xy;
    return EnvironmentSpecular(environment_radiance(n, v, rough, pixel, world), f0 * brdf.x + brdf.y);
}
