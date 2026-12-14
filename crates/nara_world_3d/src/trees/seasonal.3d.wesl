fn tree_direction(v: vec3f) -> vec3f {
    return v * inverseSqrt(max(dot(v, v), 1.0e-8));
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let bark = (input.aux_cluster_flags.y & 1u) != 0u;
    var world_normal = input.world_normal;
    if (input.aux_cluster_flags.y & 6u) != 0u {
        let normal_from_local = draws[input.instance_index].local_from_world_rows;
        world_normal = tree_direction((normal_from_local * input.aux_normal_thickness.xyz).xyz);
    }
    let wind = input.wind_direction_speed;
    let custom = input.instance_custom;
    let valid_custom = custom.x == custom.x && custom.y == custom.y
        && custom.z == custom.z && custom.w == custom.w;
    if wind.z <= 1.0e-5 || !valid_custom {
        return VertexDisplacement(vec3f(0.0), world_normal, input.world_tangent);
    }
    let height = max(custom.w, 0.5);
    let y = input.local_position.y;
    let h = clamp(y / height, 0.0, 1.0);
    let response = min(wind.z * 0.25, 1.0);
    let field = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0) * 2.0 - 1.0;
    let turbulence = input.wind_motion.w;
    let gust = 0.75 * field.x + 0.25 * field.y;
    let base_phase = fract(clamp(custom.x, -1.0e6, 1.0e6) * 0.15915494) * 6.283185307;
    let phase = input.wind_motion.x * 6.283185307 + base_phase + 0.35 * gust * wind.w;
    let sway = clamp(custom.y, 0.0, 1.5) * response
        * (0.25 + (0.5 + 0.25 * wind.w) * sin(phase));
    let direction = wind.xy + field.zw * (0.35 * turbulence);
    let along = tree_direction(vec3f(direction.x, 0.0, direction.y));

    let weights = input.aux_motion_accumulation;
    let flutter_phase = weights.z * 6.283185307 + input.time_seconds * (10.0 + 12.0 * turbulence) + base_phase * 1.73
        + dot(input.local_position, vec3f(2.4, 1.6, -1.9)) + field.y;
    let flutter = clamp(custom.z, 0.0, 0.25) * response
        * (0.4 + 0.6 * turbulence) * weights.y * select(1.0, 0.0, bark);
    let lateral = vec3f(-along.z * 0.96, 0.28, along.x * 0.96);
    let ripple = flutter * sin(flutter_phase);
    let branch_sway = select(0.0, sway * 0.12 * weights.y * sin(phase + weights.z * 6.283185307), bark);
    let offset = along * (sway * weights.x + branch_sway) + lateral * (ripple * h);

    let dh = select(0.0, 1.0 / height, y > 0.0 && y < height);
    let slope = along * (2.0 * sway * h * dh)
        + lateral * (ripple * dh + 1.6 * h * flutter * cos(flutter_phase));
    let normal = tree_direction(world_normal
        - vec3f(0.0, dot(slope, world_normal) / (1.0 + slope.y), 0.0));
    let tangent = tree_direction(input.world_tangent.xyz + slope * input.world_tangent.y);
    return VertexDisplacement(offset, normal,
        vec4f(tangent, input.world_tangent.w));
}

fn tree_blend(a: vec4f, b: vec4f, c: vec4f, d: vec4f) -> vec4f {
    let w = view.globals.climate_weights;
    return w.x * a + w.y * b + w.z * c + w.w * d;
}

fn tree_noise(cell: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(cell, vec2f(0.06711056, 0.00583715))));
}

fn blossom_coverage(uv: vec2f, seed: f32) -> f32 {
    let tile = uv * vec2f(5.0, 7.0);
    let cell = floor(tile);
    let offset = vec2f(tree_noise(cell + seed), tree_noise(cell.yx - seed)) - 0.5;
    let p = fract(tile) - 0.5 - 0.38 * offset;
    let angle = atan2(p.y, p.x) + seed * 6.283185307;
    let radius = 0.27 + 0.076 * cos(5.0 * angle);
    let outline = length((uv - 0.5) * vec2f(1.7, 1.95));
    return (1.0 - smoothstep(radius - 0.025, radius + 0.025, length(p)))
        * (1.0 - smoothstep(0.72, 0.97, outline));
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let part = u32(input.uv1.y + 0.0001);
    let foliage = (part & 6u) != 0u;
    let flower = (part & 4u) != 0u;
    var base = input.base_color;
    var normal = input.world_normal;
    if foliage {
        let p = material_parameters;
        let leaves = tree_blend(p.leaf_spring, p.leaf_summer, p.leaf_autumn, p.leaf_winter);
        let blossoms = tree_blend(p.blossom_spring, p.blossom_summer, p.blossom_autumn, p.blossom_winter);
        let season = select(leaves, blossoms, flower);
        let cluster = floor(input.uv1.x) / 4096.0;
        let micro = tree_noise(floor(input.uv0 * 88.0) + cluster * 29.0);
        // UV-space noise evaluates identically from the camera and the shadow light.
        let threshold = clamp(cluster + (micro - 0.5) * 0.19, 0.002, 0.998);
        let visible = season.w >= threshold;
        let color = select(base.rgb * season.rgb, season.rgb * (0.68 + 0.32 * micro), flower);
        let alpha = select(base.a, blossom_coverage(input.uv0, cluster), flower);
        base = vec4f(color, select(0.0, alpha, visible));
        normal *= select(-1.0, 1.0, input.front_facing);
    }
    let snow = max(dot(material_parameters.snow, view.globals.climate_weights), view.globals.surface_targets.x);
    let receptive = fract(input.uv1.y) / 0.75;
    let crystal = tree_noise(floor(input.uv0 * 61.0));
    let cap = smoothstep(0.13, 0.63, receptive * snow + 0.14 * crystal * snow);
    base = vec4f(mix(base.rgb, vec3f(0.78, 0.88, 0.98), cap), base.a);
    return SurfaceOverrideOutput(base, normal, input.metallic, input.roughness, input.ao,
        input.emissive, input.alpha_cutoff);
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    let canopy = (u32(input.uv1.y + 0.0001) & 6u) != 0u;
    let thickness = clamp((fract(input.uv1.x) - 0.25) * 2.0, 0.0, 1.0);
    let back = max(-dot(input.world_normal, input.light_direction), 0.0);
    let forward = pow(max(dot(-input.light_direction, input.view_direction), 0.0), 3.0);
    let translucency = input.base_color * input.light_radiance
        * (back * 0.38 + forward * 0.31) * (1.0 - thickness) * input.shadow_visibility;
    return DirectLightingOutput(input.stock_diffuse + select(vec3f(0.0), translucency, canopy), input.stock_specular);
}
