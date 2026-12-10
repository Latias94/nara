fn axis_scale(axis: vec2f) -> f32 {
    return max(abs(axis.x), abs(axis.y));
}

fn tangent_frame(tangent: vec2f, bitangent: vec2f, fallback: vec3f) -> vec3f {
    let tangent_scale = axis_scale(tangent);
    let bitangent_scale = axis_scale(bitangent);
    if !(tangent_scale > 0.0 && tangent_scale <= 3.402823e38) {
        return fallback;
    }
    let unit_tangent = normalize(tangent / tangent_scale);
    var handedness = 1.0;
    if bitangent_scale > 0.0 && bitangent_scale <= 3.402823e38 {
        let scaled_bitangent = bitangent / bitangent_scale;
        handedness = select(1.0, -1.0, unit_tangent.x * scaled_bitangent.y < unit_tangent.y * scaled_bitangent.x);
    }
    return vec3f(unit_tangent, handedness);
}
