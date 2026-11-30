import package::core::math::{PI, unit};
import package::pbr::bindings::{sky_image, sky_sampler, view};

@group(0) @binding(9) var ibl_irradiance_cube: texture_cube<f32>;
@group(0) @binding(10) var ibl_specular_cube: texture_cube<f32>;
@group(0) @binding(11) var ibl_brdf_lut: texture_2d<f32>;
@group(0) @binding(12) var ibl_sampler: sampler;

const SKY_PROCEDURAL: u32 = 2u;
const SKY_HDR: u32 = 3u;

fn ibl_sky(direction: vec3<f32>) -> vec3<f32> {
    return textureSampleLevel(ibl_specular_cube, ibl_sampler, direction, 0.0).rgb;
}

// Stores E / PI. Multiply by the diffuse reflectance and Fresnel energy split.
fn ibl_diffuse(normal: vec3<f32>) -> vec3<f32> {
    return textureSampleLevel(ibl_irradiance_cube, ibl_sampler, normal, 0.0).rgb;
}

struct EnvironmentSpecular {
    radiance: vec3<f32>,
    reflectance: vec3<f32>,
};

fn ibl_specular(normal: vec3<f32>, view_direction: vec3<f32>, roughness: f32, f0: vec3<f32>) -> EnvironmentSpecular {
    let no_v = clamp(dot(normal, view_direction), 0.0, 1.0);
    let mip = roughness * f32(textureNumLevels(ibl_specular_cube) - 1u);
    let reflection = reflect(-view_direction, normal);
    let radiance = textureSampleLevel(ibl_specular_cube, ibl_sampler, reflection, mip).rgb;
    let brdf = textureSampleLevel(ibl_brdf_lut, ibl_sampler, vec2(no_v, roughness), 0.0).rg;
    return EnvironmentSpecular(radiance, f0 * brdf.x + brdf.y);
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

fn specular_environment(n: vec3<f32>, v: vec3<f32>, rough: f32, f0: vec3<f32>) -> EnvironmentSpecular {
    if view.counts.y != SKY_PROCEDURAL {
        return ibl_specular(n, v, rough, f0);
    }
    let reflection = reflect(-v, n);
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
    let sampled = mix(center, ring * 0.25, rough);
    let no_v = clamp(dot(v, n), 0.0, 1.0);
    let f90 = max(vec3(1.0 - rough), f0);
    let reflectance = f0 + (f90 - f0) * pow(1.0 - no_v, 5.0);
    return EnvironmentSpecular(sampled, reflectance);
}
