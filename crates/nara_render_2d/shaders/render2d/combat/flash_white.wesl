fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let base = sampled * tint;
    let flash = material_parameters.flash_color;
    let amount = saturate(material_parameters.flash_amount * flash.a);
    return vec4f(mix(base.rgb, flash.rgb, amount), base.a);
}
