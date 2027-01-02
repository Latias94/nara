fn tree_direction(v: vec3f, fallback: vec3f) -> vec3f {
    let len2 = dot(v, v);
    return select(fallback, v * inverseSqrt(len2), len2 > 1.0e-12);
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let bark = (input.aux_cluster_flags.y & 1u) != 0u;
    var world_normal = input.world_normal;
    if (input.aux_cluster_flags.y & 6u) != 0u {
        // Inverse transpose up to a positive scale, including mirrored instances.
        let x = input.world_from_local_x;
        let y = input.world_from_local_y;
        let z = input.world_from_local_z;
        let cofactors = mat3x3f(cross(y, z), cross(z, x), cross(x, y));
        let orientation = select(1.0, -1.0, dot(x, cofactors[0]) < 0.0);
        world_normal = tree_direction(cofactors * input.aux_normal_thickness.xyz * orientation, input.world_normal);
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
    let along = tree_direction(vec3f(direction.x, 0.0, direction.y), vec3f(1.0, 0.0, 0.0));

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
    let normal = tree_direction(
        world_normal - vec3f(0.0, dot(slope, world_normal) / (1.0 + slope.y), 0.0),
        world_normal,
    );
    let tangent = tree_direction(
        input.world_tangent.xyz + slope * input.world_tangent.y,
        input.world_tangent.xyz,
    );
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

fn safe_atan2(v: vec2f) -> f32 {
    let safe_v = select(vec2f(1.0, 0.0), v, dot(v, v) > 1.0e-12);
    return atan2(safe_v.y, safe_v.x);
}

fn blossom_floret_layer(uv: vec2f, scale: vec2f, seed: f32, base_r: f32, petal_amp: f32, min_keep: f32) -> f32 {
    let row = floor(uv.y * scale.y);
    let stagger = 0.5 * (row - 2.0 * floor(row * 0.5));
    let tile = vec2f(uv.x * scale.x + stagger, uv.y * scale.y);
    let cell = floor(tile);
    let keep = tree_noise(cell + vec2f(seed * 17.0, seed * 31.0));
    if keep < min_keep {
        return 0.0;
    }
    let offset = vec2f(tree_noise(cell + seed * 13.0), tree_noise(cell.yx - seed * 19.0)) - 0.5;
    let p = fract(tile) - 0.5 - 0.40 * offset;
    let spin = tree_noise(cell * 1.37 + seed) * 6.283185307;
    let size_var = 0.84 + 0.30 * tree_noise(cell * 2.13 - seed);
    let angle = safe_atan2(p) + spin;
    let radius = (base_r + petal_amp * cos(5.0 * angle)) * size_var;
    return 1.0 - smoothstep(radius - 0.032, radius + 0.032, length(p));
}

fn blossom_coverage(uv: vec2f, seed: f32) -> f32 {
    // 2-octave organic staggered petal-puff clouds (pure math, zero derivatives).
    let edge_dist = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
    let border_fade = smoothstep(0.015, 0.095, edge_dist);
    if border_fade <= 0.0 {
        return 0.0;
    }
    let centered = uv - 0.5;
    let card_angle = safe_atan2(centered) + seed * 6.283185307;
    let puff_wobble = 1.0
        + 0.13 * sin(3.0 * card_angle + seed * 11.3)
        + 0.07 * cos(5.0 * card_angle - seed * 7.1);
    let outline = length(centered * vec2f(1.94, 2.04)) / puff_wobble;
    let envelope = (1.0 - smoothstep(0.62, 0.94, outline)) * border_fade;

    let layer_main = blossom_floret_layer(uv, vec2f(3.8, 4.4), seed, 0.31, 0.078, 0.08);
    let rot_uv = vec2f(
        centered.x * 0.8021 - centered.y * 0.5972,
        centered.x * 0.5972 + centered.y * 0.8021,
    ) + 0.5;
    let layer_buds = blossom_floret_layer(rot_uv, vec2f(6.1, 6.8), seed + 0.37, 0.27, 0.068, 0.26);
    return max(layer_main, layer_buds * 0.95) * envelope;
}

fn tree_screen_ign(rel: vec3f) -> f32 {
    let clip = view.world_to_clip * vec4f(rel, 1.0);
    let ndc = clip.xy / max(abs(clip.w), 1.0e-5);
    let inv = max(view.attachment_inverse_size.xy, vec2f(1.0 / 4096.0));
    let pixel = (ndc * vec2f(0.5, -0.5) + 0.5) / inv;
    return tree_noise(floor(pixel));
}

fn tree_foliage_alpha(shadow: bool, camera_relative: vec3f, uv0: vec2f, uv1: vec2f, base_alpha: f32) -> f32 {
    let part = u32(max(uv1.y, 0.0));
    let flower = (part & 4u) != 0u;
    let p = material_parameters;
    let leaves = tree_blend(p.leaf_spring, p.leaf_summer, p.leaf_autumn, p.leaf_winter);
    let blossoms = tree_blend(p.blossom_spring, p.blossom_summer, p.blossom_autumn, p.blossom_winter);
    let coverage = select(leaves.w, blossoms.w, flower);
    if coverage <= 0.0 {
        return 0.0;
    }
    let cluster = floor(uv1.x) / 4096.0;
    var shape_alpha = base_alpha;
    if flower {
        shape_alpha = blossom_coverage(uv0, cluster);
    }
    if coverage >= 1.0 {
        return shape_alpha;
    }
    // Cached shadow texels use only the card UV and the persistent cluster seed.
    let uv_micro = tree_noise(floor(uv0 * 88.0) + cluster * 29.0);
    var micro = uv_micro;
    var far = 0.0;
    if !shadow {
        let eye_offset = select(vec3f(0.0), relative_eye(view.clip_to_world).xyz, view.eye.w != 0.0);
        let dist = length(camera_relative - eye_offset);
        far = smoothstep(26.0, 92.0, dist);
        micro = mix(uv_micro, tree_screen_ign(camera_relative), far);
    }
    let cluster_weight = 1.0 - far * 0.42;
    let spread = mix(0.22, 0.62, far);
    // Normalize into [0, 1] without endpoint pileup and keep [lo, hi] strictly inside [0, 1]
    // so fade reaches 0 continuously as coverage -> 0+ and 1 continuously as coverage -> 1-.
    let threshold = clamp(0.5 + ((cluster - 0.5) * cluster_weight + (micro - 0.5) * spread) / (cluster_weight + spread), 0.0, 1.0);
    let feather = mix(0.08, 0.14, far);
    let lo = threshold * (1.0 - feather);
    let hi = lo + feather;
    let fade = smoothstep(lo, hi, coverage);
    return shape_alpha * fade;
}

fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    let part = u32(max(input.uv1.y, 0.0));
    if (part & 6u) == 0u {
        return input.base_color_alpha;
    }
    return tree_foliage_alpha(input.is_shadow_pass, input.camera_relative, input.uv0, input.uv1, input.base_color_alpha);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    // Evaluate derivatives before any non-uniform part branching.
    let normal_footprint = min(0.45, length(fwidth(input.world_normal)));
    let part = u32(max(input.uv1.y, 0.0));
    let foliage = (part & 6u) != 0u;
    let flower = (part & 4u) != 0u;
    var base = input.base_color;
    var normal = input.world_normal;
    let crown_ao = clamp(dot(input.vertex_color.rgb, vec3f(0.299, 0.587, 0.114)), 0.35, 1.0);
    if foliage {
        let p = material_parameters;
        let leaves = tree_blend(p.leaf_spring, p.leaf_summer, p.leaf_autumn, p.leaf_winter);
        let blossoms = tree_blend(p.blossom_spring, p.blossom_summer, p.blossom_autumn, p.blossom_winter);
        let season = select(leaves, blossoms, flower);
        let cluster = floor(input.uv1.x) / 4096.0;
        let micro = tree_noise(floor(input.uv0 * 44.0) + cluster * 29.0);
        // Painterly per-cluster warm/cool dapple on foliage leaves.
        let leaf_dapple = mix(vec3f(0.92, 0.97, 1.04), vec3f(1.07, 1.03, 0.92), cluster);
        let leaf_color = base.rgb * season.rgb * leaf_dapple;
        // Restore volumetric crown depth AO on blossoms: cool-lavender hollow to warm sunlit blush.
        let blossom_depth = mix(
            vec3f(0.75, 0.71, 0.90),
            vec3f(1.06, 1.01, 0.96),
            smoothstep(0.44, 0.94, crown_ao),
        );
        let petal_tone = mix(0.84, 1.08, 0.58 * cluster + 0.42 * micro);
        let blossom_color = season.rgb * blossom_depth * (0.42 + 0.58 * crown_ao) * petal_tone;
        let color = select(leaf_color, blossom_color, flower);
        let alpha = tree_foliage_alpha(false, input.camera_relative, input.uv0, input.uv1, base.a);
        base = vec4f(color, alpha);
        normal *= select(-1.0, 1.0, input.front_facing);
    }
    let snow = max(dot(material_parameters.snow, view.globals.climate_weights), view.globals.surface_targets.x);
    let receptive = clamp((fract(input.uv1.y) - 0.0625) / 0.75, 0.0, 1.0);
    let crystal = tree_noise(floor(input.uv0 * 61.0));
    let cap = smoothstep(0.13, 0.63, receptive * snow + 0.14 * crystal * snow);
    let snow_tint = mix(
        vec3f(0.66, 0.79, 0.95),
        vec3f(0.86, 0.92, 0.99),
        smoothstep(0.45, 0.95, crown_ao),
    );
    base = vec4f(mix(base.rgb, snow_tint, cap), base.a);
    let base_roughness = mix(input.roughness, 0.62, cap);
    let roughness = min(1.0, sqrt(base_roughness * base_roughness + 0.5 * normal_footprint * normal_footprint));
    let ao_factor = select(
        mix(0.84, 1.0, smoothstep(0.45, 0.92, crown_ao)),
        mix(0.54, 1.0, smoothstep(0.42, 0.94, crown_ao)),
        foliage,
    );
    return SurfaceOverrideOutput(base, normal, input.metallic, roughness, input.ao * ao_factor,
        input.emissive, input.alpha_cutoff);
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    let canopy = (u32(max(input.uv1.y, 0.0)) & 6u) != 0u;
    let thickness = clamp((fract(input.uv1.x) - 0.25) * 2.0, 0.0, 1.0);
    let thinness = 1.0 - thickness;
    let ndotl = dot(input.world_normal, input.light_direction);
    // Shadow-gated soft wrap diffuse fill softens the Lambert terminator on fluffy canopy domes.
    let wrap = max((ndotl + 0.35) / 1.35, 0.0);
    let wrap_fill = input.base_color * input.light_radiance
        * (max(wrap - max(ndotl, 0.0), 0.0) * (0.28 / 3.14159265)) * input.shadow_visibility;
    // Outer-shell phyto-chromatic backlit SSS (calibrated to LOD2<->LOD3 impostor backlit parity).
    let back = max(-ndotl, 0.0);
    let forward_cos = clamp(dot(-input.light_direction, input.view_direction), 0.0, 1.0);
    let forward = forward_cos * forward_cos * forward_cos;
    let sss_tint = mix(vec3f(1.0), vec3f(1.18, 1.08, 0.78), 0.35 * thinness);
    let translucency = input.base_color * sss_tint * input.light_radiance
        * (back * 0.36 + forward * 0.30) * thinness * input.shadow_visibility;
    // Subtle Fresnel sun-rim catchlight along sunlit outer-shell foliage edges.
    let ndotv = clamp(dot(input.world_normal, input.view_direction), 0.0, 1.0);
    let om = 1.0 - ndotv;
    let fresnel_rim = om * om * om;
    let rim = mix(input.base_color, vec3f(1.0), 0.35) * input.light_radiance
        * (fresnel_rim * (0.09 + 0.07 * forward) * thinness * input.shadow_visibility);
    let extra = wrap_fill + translucency + rim;
    return DirectLightingOutput(input.stock_diffuse + select(vec3f(0.0), extra, canopy), input.stock_specular);
}
