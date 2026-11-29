@group(0) @binding(9) var ibl_irradiance_cube: texture_cube<f32>;
@group(0) @binding(10) var ibl_specular_cube: texture_cube<f32>;
@group(0) @binding(11) var ibl_brdf_lut: texture_2d<f32>;
@group(0) @binding(12) var ibl_sampler: sampler;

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
