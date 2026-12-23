// Surface controls: snow, moss, wet darkening, roof lift. Tint.w marks the mill race.
// Forest draws use (wind phase, phenology offset, species, trunk height) in custom.
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let weights = input.aux_motion_accumulation;
    let tree = input.instance_custom;
    var normal = input.world_normal;
    var offset = vec3f(0.0, weights.w * material_parameters.surface.w * material_parameters.shadow_tint.w, 0.0);
    if tree.w > 0.0 {
        // The generator stores its transferred ellipsoid normal separately from the card.
        let rows = draws[input.instance_index].local_from_world_rows;
        normal = normalize((rows * input.aux_normal_thickness.xyz).xyz);
        let gust = input.wind_motion.x * 6.283185 + tree.x;
        let ripple = sin(11.0 * input.time_seconds + weights.z * 6.283185 + tree.x);
        let wind = input.wind_direction_speed;
        let amount = clamp(wind.z * 0.28, 0.0, 1.0);
        let sway = (0.07 + 0.18 * sin(gust)) * weights.x;
        offset = amount * (vec3f(wind.x, 0.0, wind.y) * sway + vec3f(-wind.y, 0.25, wind.x) * (0.047 * weights.y * ripple));
    }
    return VertexDisplacement(offset, normal, input.world_tangent);
}

fn pigment(p: vec3f) -> f32 {
    let q = vec2f(p.x + p.y * 0.37, p.z - p.y * 0.65);
    return 0.5 + 0.25 * sin(q.x * 3.7 + sin(q.y * 5.4)) + 0.16 * sin(dot(q, vec2f(12.4, 8.3))) + 0.09 * cos(q.x * 46.0 - q.y * 27.0);
}

fn blossom_noise(cell: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(cell, vec2f(0.06711056, 0.00583715))));
}

fn blossom_coverage(uv: vec2f, seed: f32) -> f32 {
    let tile = uv * vec2f(5.0, 7.0);
    let cell = floor(tile);
    let offset = vec2f(blossom_noise(cell + seed), blossom_noise(cell.yx - seed)) - 0.5;
    let p = fract(tile) - 0.5 - 0.38 * offset;
    let angle = atan2(p.y, p.x) + seed * 6.283185307;
    let radius = 0.27 + 0.076 * cos(5.0 * angle);
    let outline = length((uv - 0.5) * vec2f(1.7, 1.95));
    return (1.0 - smoothstep(radius - 0.025, radius + 0.025, length(p)))
        * (1.0 - smoothstep(0.72, 0.97, outline));
}

fn crown_weights(tree: vec4f) -> vec4f {
    let shift = tree.y * (1.0 - view.globals.climate_weights.w);
    let phase = fract((view.globals.environment_scalars.x + shift) * 0.25) * 4.0;
    let d = abs(vec4f(phase) - vec4f(0.0, 1.0, 2.0, 3.0));
    return 1.0 - smoothstep(vec4f(0.0), vec4f(1.0), min(d, 4.0 - d));
}

fn crown_alpha(uv0: vec2f, uv1: vec2f, tree: vec4f, base_alpha: f32, w: vec4f) -> f32 {
    let evergreen = tree.z > 1.5;
    let flower = (u32(uv1.y) & 4u) != 0u;
    let cluster = floor(uv1.x) / 4096.0;
    let density = select(1.0 - w.w - select(0.0, w.x * 0.84, tree.z < 0.5), 1.0, evergreen);
    let coverage = select(density, w.x, flower);
    let shape_alpha = select(base_alpha, blossom_coverage(uv0, cluster), flower);
    if coverage <= 0.0 { return 0.0; }
    if coverage >= 1.0 { return shape_alpha; }
    // The same UV cells erode in the camera and shadow passes.
    let micro = blossom_noise(floor(uv0 * 88.0) + cluster * 29.0);
    let threshold = clamp(cluster + (micro - 0.5) * 0.22, 0.002, 0.998);
    let fade = smoothstep(threshold - 0.08, threshold + 0.08, coverage);
    return shape_alpha * fade;
}

fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    if input.instance_custom.w <= 0.0 { return input.base_color_alpha; }
    return crown_alpha(input.uv0, input.uv1, input.instance_custom, input.base_color_alpha, crown_weights(input.instance_custom));
}

fn crown(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let tree = input.instance_custom;
    let w = crown_weights(tree);
    let evergreen = tree.z > 1.5;
    let flower = (u32(input.uv1.y) & 4u) != 0u;
    let gold = smoothstep(-0.14, 0.17, tree.y);
    let maple = mix(vec3f(0.94, 0.046, 0.015), vec3f(1.0, 0.46, 0.028), gold);
    let summer = select(vec3f(0.063, 0.35, 0.085), vec3f(0.04, 0.165, 0.093), evergreen);
    var tint = summer * (0.82 + 0.33 * w.x + 0.22 * w.y);
    if !evergreen {
        tint = vec3f(0.35, 0.62, 0.08) * w.x + summer * w.y + maple * w.z;
    }
    let cluster = floor(input.uv1.x) / 4096.0;
    let alpha = crown_alpha(input.uv0, input.uv1, tree, input.base_color.a, w);
    let pink = mix(vec3f(1.0, 0.28, 0.41), vec3f(1.0, 0.73, 0.77), cluster);
    let snow = smoothstep(0.16, 0.59, fract(input.uv1.y) * view.globals.surface_targets.x);
    let color = mix(select(input.base_color.rgb * tint, pink, flower), vec3f(0.84, 0.92, 1.0), snow);
    // Double-sided cards flip input.world_normal on backfaces; restore the ellipsoid proxy normal.
    let normal = input.world_normal * select(-1.0, 1.0, input.front_facing);
    return SurfaceOverrideOutput(vec4f(color, alpha), normal, 0.0, 0.76, input.ao, input.emissive, input.alpha_cutoff);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    // Evaluate normal variance before coverage diverges. The clustered loop cannot take derivatives.
    let footprint = min(0.45, length(fwidth(input.world_normal)));
    if input.instance_custom.w > 0.0 { return crown(input); }
    let p = material_parameters;
    let pos = input.world_position;
    let climate = view.globals.climate_weights;
    let weather = view.globals.surface_targets;
    let brush = pigment(pos);
    let n = input.world_normal;
    let exposure = input.vertex_color.g;
    let up = select(smoothstep(0.15, 0.82, n.y) * exposure, 1.0 - input.uv0.y, p.tint.w < -0.5);
    let low = 1.0 - smoothstep(0.2, 3.2, pos.y);
    let splash = input.vertex_color.b * (1.0 - smoothstep(2.1, 5.6, pos.y));
    let wet = clamp(weather.y * p.weather.x * exposure + low * 0.88 + splash, 0.0, 1.0);
    let shade = 0.72 - 0.28 * n.z;
    let moss = p.surface.y * p.weather.y * shade * smoothstep(0.47, 0.83, brush + wet * 0.24) * (0.23 + 0.77 * low);
    let powder = weather.x * p.surface.x * up * (1.0 - splash);
    let snow = smoothstep(0.28, 0.43, powder + (brush - 0.5) * 0.42);
    let rime = weather.w * up * (0.12 + 0.24 * brush);
    let litter = weather.z * up * smoothstep(0.68, 0.95, brush) * low;
    var paint = input.base_color.rgb * p.tint.rgb * (0.93 + 0.13 * brush) * (1.0 - wet * p.surface.z);
    paint = mix(paint, vec3f(0.09, 0.19, 0.038) * (0.8 + climate.y * 0.34), moss);
    paint = mix(paint, vec3f(0.52, 0.135, 0.015), litter);
    paint = mix(paint, vec3f(0.79, 0.88, 0.98) * p.weather.z, max(snow, rime));
    var rough = mix(input.roughness, 0.165, min(1.0, wet * 0.78 + rime * 0.16 + 0.25 * splash));
    var glow = input.emissive;
    if p.tint.w > 0.5 {
        let thread = sin(input.uv0.x * 39.0 + input.uv0.y * 6.0 - input.time_seconds * 9.0 + brush * 4.0);
        let glint = smoothstep(0.82, 1.0, thread) * smoothstep(0.42, 0.85, brush);
        paint = mix(vec3f(0.045, 0.23, 0.26), vec3f(0.76, 0.96, 1.0), glint + 0.23 * brush);
        rough = 0.11;
        glow = paint * (0.26 + glint);
    }
    return SurfaceOverrideOutput(vec4f(paint, input.base_color.a), n, input.metallic * (1.0 - snow),
        min(1.0, sqrt(rough * rough + footprint * footprint) + snow * (0.81 - rough)), input.ao * input.vertex_color.r, glow, input.alpha_cutoff);
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    let n = input.world_normal;
    let nl = dot(n, input.light_direction);
    let wrap = clamp((nl + 0.34) / 1.34, 0.0, 1.0);
    let aa = 0.047 + 0.088 * input.roughness;
    let bands = 0.22 * smoothstep(0.16 - aa, 0.16 + aa, wrap)
        + 0.34 * smoothstep(0.44 - aa, 0.44 + aa, wrap)
        + 0.41 * smoothstep(0.76 - aa, 0.76 + aa, wrap);
    let visibility = input.shadow_visibility;
    let dye = mix(material_parameters.shadow_tint.rgb, vec3f(1.08, 1.015, 0.91), smoothstep(0.0, 0.67, wrap * visibility));
    let rim = pow(1.0 - clamp(dot(n, input.view_direction), 0.0, 1.0), 3.0) * max(0.0, nl);
    let incoming = input.light_radiance * visibility;
    let diffuse = incoming * input.base_color * dye * (1.0 - input.metallic) * (mix(bands, wrap, 0.32) * 0.31831 + 0.065 * rim);
    let shine = mix(1.09, 0.74, input.roughness * (1.0 - input.metallic));
    return DirectLightingOutput(diffuse, input.stock_specular * shine);
}

fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
    let cool = material_parameters.shadow_tint.rgb;
    let warm = smoothstep(0.0, 0.6, input.diffuse_irradiance.r - input.diffuse_irradiance.b);
    let accent = mix(0.93 + 0.32 * cool, vec3f(1.11, 1.02, 0.97), warm);
    return IndirectLightingOutput(input.stock_diffuse * accent, input.stock_specular);
}
