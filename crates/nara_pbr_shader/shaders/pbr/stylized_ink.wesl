// Official Nara Stylized PBR-Ink (新中式写意三渲二) shading helpers.
// Zero extra texture or sampler bindings; designed for ShaderMaterial3d lighting hooks.

public struct StylizedInkDirect {
    diffuse: vec3f,
    specular: vec3f,
};

// Deterministic tri-axis ink/paper fiber grain in [-strength, +strength], zero texture reads.
public fn stylized_ink_paper_grain(world_pos: vec3f, scale: f32, strength: f32) -> f32 {
    let s = max(scale, 0.01);
    let p = world_pos * s;
    let g1 = sin(dot(p, vec3f(12.9898, 78.233, 37.719)));
    let g2 = cos(dot(p, vec3f(39.346, 11.135, 83.155)));
    let fiber = fract(g1 * 43758.5453) * 0.5 + fract(g2 * 24634.6345) * 0.5;
    return (fiber - 0.5) * 2.0 * clamp(strength, 0.0, 0.5);
}

// Soft stepped cel-PBR diffuse ramp with warm/cool terminator tint and subtle dry-brush
// ink pooling along interior cel transitions.
// Strictly returns zero when `shadow <= 0.0` or `ndotl <= 0.0` so occluded lights never
// fabricate direct radiance in shadowed regions.
public fn stylized_ink_diffuse_ramp_grained(
    ndotl: f32,
    shadow: f32,
    grain: f32,
    steps: f32,
    softness: f32,
    shadow_tint: vec3f,
    lit_tint: vec3f,
) -> vec3f {
    let clamped_ndotl = clamp(ndotl, 0.0, 1.0);
    let clamped_shadow = clamp(shadow, 0.0, 1.0);
    let lit_gate = smoothstep(0.0, 0.04, clamped_ndotl) * clamped_shadow;
    let grain_gate = smoothstep(0.02, 0.12, clamped_ndotl) * clamped_shadow;
    let raw = clamp(clamped_ndotl * clamped_shadow + grain * 0.5 * grain_gate, 0.0, 1.0);
    let band_count = max(floor(steps + 0.5), 1.0);
    let feather = clamp(softness, 0.005, 0.49);
    let scaled = raw * band_count;
    let idx = floor(scaled);
    let frac = scaled - idx;
    let step_t = smoothstep(0.5 - feather, 0.5 + feather, frac);
    let stepped = clamp((idx + step_t) / band_count, 0.0, 1.0);
    // Subtle ink-pooling accent centered on interior cel terminators.
    let edge_dist = frac - 0.5;
    let crispness = 1.0 - 2.0 * feather;
    let interior = smoothstep(0.01, 0.06, raw) * (1.0 - smoothstep(0.94, 0.99, raw));
    let terminator_ink = 1.0 - 0.09 * crispness * interior * exp(-20.0 * edge_dist * edge_dist);
    return mix(shadow_tint, lit_tint, stepped) * terminator_ink * lit_gate;
}

public fn stylized_ink_diffuse_ramp(
    ndotl: f32,
    shadow: f32,
    steps: f32,
    softness: f32,
    shadow_tint: vec3f,
    lit_tint: vec3f,
) -> vec3f {
    return stylized_ink_diffuse_ramp_grained(
        ndotl,
        shadow,
        0.0,
        steps,
        softness,
        shadow_tint,
        lit_tint,
    );
}

// Shadow-gated, light-direction-gated Fresnel rim light that preserves metallic/silk PBR highlights.
// Uses un-perturbed shadow visibility so fully shadowed surfaces receive zero direct rim.
public fn stylized_ink_rim(
    n: vec3f,
    v: vec3f,
    l: vec3f,
    shadow: f32,
    rim_color: vec3f,
    rim_power: f32,
    rim_strength: f32,
) -> vec3f {
    let no_v = clamp(dot(n, v), 0.0, 1.0);
    let fresnel = pow(1.0 - no_v, max(rim_power, 0.5));
    let light_gate = smoothstep(-0.15, 0.45, dot(n, l)) * clamp(shadow, 0.0, 1.0);
    return rim_color * (fresnel * light_gate * max(rim_strength, 0.0));
}

// Drop-in direct-lighting helper with lit-region paper-grain band modulation.
public fn stylized_ink_pbr_direct_grained(
    base_color: vec3f,
    metallic: f32,
    roughness: f32,
    n: vec3f,
    v: vec3f,
    l: vec3f,
    light_radiance: vec3f,
    shadow: f32,
    grain: f32,
    stock_specular: vec3f,
    steps: f32,
    softness: f32,
    shadow_tint: vec3f,
    lit_tint: vec3f,
    rim_color: vec3f,
    rim_power: f32,
    rim_strength: f32,
) -> StylizedInkDirect {
    let metal = clamp(metallic, 0.0, 1.0);
    let rough = clamp(roughness, 0.045, 1.0);
    let raw_shadow = clamp(shadow, 0.0, 1.0);
    let ramp = stylized_ink_diffuse_ramp_grained(
        dot(n, l),
        raw_shadow,
        grain,
        steps,
        softness,
        shadow_tint,
        lit_tint,
    );
    let diffuse = base_color * ((1.0 - metal) * 0.318309886) * ramp * light_radiance;
    let rim = stylized_ink_rim(n, v, l, raw_shadow, rim_color, rim_power, rim_strength)
        * light_radiance
        * (0.35 + 0.65 * (1.0 - rough));
    return StylizedInkDirect(diffuse, stock_specular + rim);
}

// Drop-in direct-lighting helper for ShaderMaterial3d `direct_light_custom` hooks.
// Preserves PBR metallic armor and silk specular lobes while replacing Lambertian diffuse
// with a stepped warm/cool ink-wash ramp and shadow-gated Fresnel rim.
public fn stylized_ink_pbr_direct(
    base_color: vec3f,
    metallic: f32,
    roughness: f32,
    n: vec3f,
    v: vec3f,
    l: vec3f,
    light_radiance: vec3f,
    shadow: f32,
    stock_specular: vec3f,
    steps: f32,
    softness: f32,
    shadow_tint: vec3f,
    lit_tint: vec3f,
    rim_color: vec3f,
    rim_power: f32,
    rim_strength: f32,
) -> StylizedInkDirect {
    return stylized_ink_pbr_direct_grained(
        base_color,
        metallic,
        roughness,
        n,
        v,
        l,
        light_radiance,
        shadow,
        0.0,
        stock_specular,
        steps,
        softness,
        shadow_tint,
        lit_tint,
        rim_color,
        rim_power,
        rim_strength,
    );
}
