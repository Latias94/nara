// FP16 stores every integer in [1024, 2047] exactly, including both quantized fields.
fn nara_reflectance_pack(roughness: f32, f0: f32) -> f32 {
    let roughness_bits = round(31.0 * clamp(roughness, 0.0, 1.0));
    let reflectance_bits = round(31.0 * sqrt(clamp(f0, 0.0, 1.0)));
    return 1024.0 + roughness_bits + 32.0 * reflectance_bits;
}

// Decode for screen-space reflections.
fn unpack_reflectance(code: f32) -> vec2f {
    let bits = u32(code) - 1024u;
    let root_f0 = f32(bits >> 5u) / 31.0;
    return vec2f(f32(bits & 31u) / 31.0, root_f0 * root_f0);
}
