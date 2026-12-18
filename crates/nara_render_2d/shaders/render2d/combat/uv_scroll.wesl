fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let tiled = uv * material_parameters.uv_scale + material_parameters.uv_offset;
    return textureSampleGrad(sprite_texture, sprite_sampler, fract(tiled),
                             dpdx(tiled), dpdy(tiled)) * tint;
}
