fn ghibli_tree_direction(v: vec3f) -> vec3f {
    return v * inverseSqrt(max(dot(v, v), 1e-8));
}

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
        normal = ghibli_tree_direction((rows * input.aux_normal_thickness.xyz).xyz);
        let wind = input.wind_direction_speed;
        if wind.z > 1e-5 {
            let height = max(tree.w, 0.5);
            let h = clamp(input.local_position.y / height, 0.0, 1.0);
            let response = min(wind.z * 0.25, 1.0);
            let field = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0) * 2.0 - 1.0;
            let turbulence = input.wind_motion.w;
            let gust = 0.75 * field.x + 0.25 * field.y;
            let base_phase = fract(clamp(tree.x, -1000000.0, 1000000.0) * 0.15915494) * 6.283185307;
            let phase = input.wind_motion.x * 6.283185307 + base_phase + 0.35 * gust * wind.w;
            // Match seasonal.3d.wesl bark sway (sway = 0.24, flutter = 0.04) so forest canopies stay locked to trunks.
            let sway = 0.24 * response * (0.25 + (0.5 + 0.25 * wind.w) * sin(phase));
            let direction = wind.xy + field.zw * (0.35 * turbulence);
            let along = ghibli_tree_direction(vec3f(direction.x, 0.0, direction.y));
            let flutter_phase = weights.z * 6.283185307 + input.time_seconds * (10.0 + 12.0 * turbulence) + base_phase * 1.73
                + dot(input.local_position, vec3f(2.4, 1.6, -1.9)) + field.y;
            let flutter = 0.04 * response * (0.4 + 0.6 * turbulence) * weights.y;
            let lateral = vec3f(-along.z * 0.96, 0.28, along.x * 0.96);
            offset = along * (sway * weights.x) + lateral * (flutter * sin(flutter_phase) * h);
        }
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

fn ghibli_screen_ign(world_pos: vec3f) -> f32 {
    let rel = world_pos - view.camera_world_origin.xyz;
    let clip = view.world_to_clip * vec4f(rel, 1.0);
    let ndc = clip.xy / max(abs(clip.w), 1e-5);
    let inv = max(view.attachment_inverse_size.xy, vec2f(1.0 / 4096.0));
    let pixel = (ndc * vec2f(0.5, -0.5) + 0.5) / inv;
    return blossom_noise(floor(pixel));
}

fn crown_alpha(world_pos: vec3f, uv0: vec2f, uv1: vec2f, tree: vec4f, base_alpha: f32, w: vec4f) -> f32 {
    let evergreen = tree.z > 1.5;
    let flower = (u32(max(uv1.y, 0.0)) & 4u) != 0u;
    let cluster = floor(uv1.x) / 4096.0;
    let density = select(1.0 - w.w - select(0.0, w.x * 0.84, tree.z < 0.5), 1.0, evergreen);
    let coverage = select(density, w.x, flower);
    if coverage <= 0.0 { return 0.0; }
    var shape_alpha = base_alpha;
    if flower {
        shape_alpha = blossom_coverage(uv0, cluster);
    }
    if coverage >= 1.0 { return shape_alpha; }
    // Distance-adaptive UV + IGN micro-erosion keeps depth, color, and shadow coverage identical
    // while preventing limb-sized LOD2 cards from popping on season transitions.
    let dist = distance(world_pos, view.eye.xyz);
    let far = smoothstep(26.0, 92.0, dist);
    let uv_micro = blossom_noise(floor(uv0 * 88.0) + cluster * 29.0);
    let ign = ghibli_screen_ign(world_pos);
    let micro = mix(uv_micro, ign, far);
    let cluster_weight = 1.0 - far * 0.42;
    let spread = mix(0.22, 0.62, far);
    // Keep the dissolve window [lo, hi] strictly inside [0, 1] so residual canopy cards
    // erode continuously to 0 at coverage = 0 and reach full shape alpha continuously at 1.
    let threshold = clamp(0.5 + ((cluster - 0.5) * cluster_weight + (micro - 0.5) * spread) / (cluster_weight + spread), 0.0, 1.0);
    let feather = mix(0.08, 0.14, far);
    let lo = threshold * (1.0 - feather);
    let hi = lo + feather;
    let fade = smoothstep(lo, hi, coverage);
    return shape_alpha * fade;
}

fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    if input.instance_custom.w <= 0.0 { return input.base_color_alpha; }
    return crown_alpha(input.world_position, input.uv0, input.uv1, input.instance_custom, input.base_color_alpha, crown_weights(input.instance_custom));
}

fn crown(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let tree = input.instance_custom;
    let w = crown_weights(tree);
    let evergreen = tree.z > 1.5;
    let flower = (u32(max(input.uv1.y, 0.0)) & 4u) != 0u;
    let gold = smoothstep(-0.14, 0.17, tree.y);
    let maple = mix(vec3f(0.94, 0.046, 0.015), vec3f(1.0, 0.46, 0.028), gold);
    let summer = select(vec3f(0.063, 0.35, 0.085), vec3f(0.04, 0.165, 0.093), evergreen);
    var tint = summer * (0.82 + 0.33 * w.x + 0.22 * w.y);
    if !evergreen {
        tint = vec3f(0.35, 0.62, 0.08) * w.x + summer * w.y + maple * w.z;
    }
    let cluster = floor(input.uv1.x) / 4096.0;
    let alpha = crown_alpha(input.world_position, input.uv0, input.uv1, tree, input.base_color.a, w);
    let pink = mix(vec3f(1.0, 0.28, 0.41), vec3f(1.0, 0.73, 0.77), cluster);
    let receptive = clamp((fract(input.uv1.y) - 0.0625) / 0.75, 0.0, 1.0);
    let snow = smoothstep(0.16, 0.59, receptive * 0.75 * view.globals.surface_targets.x);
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
