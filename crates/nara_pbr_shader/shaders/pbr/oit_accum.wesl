struct nara_surface_Oit {
    @location(0) accum: vec4f,
    @location(1) reveal: f32,
};

fn nara_surface_weighted(input: Varyings, front: bool, g: MaterialGradients) -> nara_surface_Oit {
    // blended_color already includes coverage. Keep the fogged color premultiplied
    // for both straight and premultiplied materials.
    let color = blended_color(input, front, g);
    let a = clamp(color.a, 0.0, 1.0);
    let fog = nara_surface_fog(input);
    let raw_rgb = color.rgb * fog.a + fog.rgb * (a * view.fog.near_center.w);
    // Keep finite HDR linear for OIT normalization while preventing +Inf * (16.0 / +Inf) -> NaN.
    let finite_rgb = select(
        raw_rgb,
        vec3f(0.0),
        (bitcast<vec3u>(raw_rgb) & vec3u(0x7f800000u)) == vec3u(0x7f800000u),
    );
    let saturated_rgb = select(
        finite_rgb,
        vec3f(1.0e30),
        bitcast<vec3u>(raw_rgb) == vec3u(0x7f800000u),
    );
    let rgb = clamp(saturated_rgb, vec3f(0.0), vec3f(1.0e30));
    let view_z = (nara_surface_view.world_to_view_normal * input.relative).z;
    let z = max(abs(view_z), 0.001);
    // Floor the scaled curve: at alpha 0.002 even distant white contributes
    // 4e-6 (67 FP16 subnormal steps) to both radiance and normalization.
    let depth_weight = 3e3 * pow(1.0 / (1.0 + z * 0.1), 3.0);
    let weight = max(0.002, a * depth_weight / 1024.0);
    // Limit all channels together, leaving room for 2048 layers at 32768.
    let peak = max(1.0, max(abs(rgb.r), max(abs(rgb.g), abs(rgb.b))));
    let w = min(weight, 16.0 / peak);
    return nara_surface_Oit(vec4f(rgb * w, a * w), a);
}

@fragment
fn nara_surface_fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_Oit {
    return nara_surface_weighted(input, front, material_gradients(input));
}

@fragment
fn nara_surface_fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> nara_surface_Oit {
    let g = material_gradients(input);
    clip_lod(input);
    return nara_surface_weighted(input, front, g);
}
