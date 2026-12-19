struct Tint { tint: vec4f, }
@group(3) @binding(0) var<uniform> parameters: Tint;
@group(3) @binding(4) var custom_image: texture_2d<f32>;
@group(3) @binding(5) var custom_sampler: sampler;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color * parameters.tint.rgb * textureSampleLevel(custom_image, custom_sampler, input.uv0, 0.0).rgb;
}
