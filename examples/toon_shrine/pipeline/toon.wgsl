struct PointLight {
    pos_range: vec4<f32>,
    color_intensity: vec4<f32>,
};

struct SceneUniform {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    view_rot: mat4x4<f32>,
    shadow_view_proj: mat4x4<f32>,
    camera_pos: vec4<f32>,
    sun_dir_shadow: vec4<f32>,    // xyz = sun dir (towards ground), w = shadows_enabled (0/1)
    penumbra_scale: vec4<f32>,
    sun_color_style: vec4<f32>,   // xyz = sun color, w = style (0=cel, 1=halftone, 2=soft)
    shadow_tint_time: vec4<f32>,  // xyz = global shadow tint, w = time_seconds
    bounce_tint_fog: vec4<f32>,   // xyz = ground bounce, w = fog density
    fog_color_star: vec4<f32>,    // xyz = fog color, w = star strength
    sky_zenith: vec4<f32>,
    sky_mid: vec4<f32>,
    sky_horizon: vec4<f32>,
    cloud_lit: vec4<f32>,
    cloud_shadow: vec4<f32>,
    sun_disc_color: vec4<f32>,
    viewport_counts: vec4<f32>,   // x=width, y=height, z=point_light_count, w=lantern_scale
    lights: array<PointLight, 8>,
};

struct DrawRecord {
    model: mat4x4<f32>,
    normal_matrix: mat4x4<f32>,
    base_color: vec4<f32>,
    shadow_color: vec4<f32>,
    emissive_spec: vec4<f32>,       // xyz=emissive, w=specular_strength
    outline_color_width: vec4<f32>, // xyz=outline_color, w=outline_width_px
    params: vec4<f32>,              // x=spec_threshold, y=rim_strength, z=foliage_lift, w=unused
};

@group(0) @binding(0) var<uniform> scene: SceneUniform;
@group(0) @binding(1) var<storage, read> draws: array<DrawRecord>;

@group(1) @binding(0) var shadow_tex: texture_depth_2d;
@group(1) @binding(1) var shadow_sampler: sampler_comparison;

struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) smooth_normal: vec3<f32>,
};

struct SkyOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct CelOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) @interpolate(flat) draw_index: u32,
};

struct OutlineOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec3<f32>,
    @location(1) world_pos: vec3<f32>,
};

struct CelFragMrt {
    @location(0) color: vec4<f32>,
    @location(1) view_normal: vec4<f32>,
};

// ---------------- PASS 0: ORTHOGRAPHIC SUN SHADOW MAP ----------------

@vertex
fn vs_shadow(input: VertexIn, @builtin(instance_index) draw_index: u32) -> @builtin(position) vec4<f32> {
    let d = draws[draw_index];
    let world = d.model * vec4<f32>(input.position, 1.0);
    return scene.shadow_view_proj * world;
}

// ---------------- PASS 1: STYLIZED ANIME SKY & CEL CLOUDS ----------------

fn hash21(p: vec2<f32>) -> f32 {
    let q = fract(p * vec2<f32>(123.34, 456.21));
    let r = q + dot(q, q + 45.32);
    return fract(r.x * r.y);
}

fn value_noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

fn cloud_fbm(p: vec2<f32>) -> f32 {
    var v = 0.0;
    var a = 0.52;
    var pos = p;
    for (var i = 0u; i < 4u; i += 1u) {
        v += a * value_noise(pos);
        pos = pos * 2.06 + vec2<f32>(7.1, 3.7);
        a *= 0.5;
    }
    return v;
}

@vertex
fn vs_sky(@builtin(vertex_index) vid: u32) -> SkyOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(3.0, 1.0),
    );
    let p = pos[vid];
    var out: SkyOut;
    out.clip = vec4<f32>(p, 0.0, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

@fragment
fn fs_sky(input: SkyOut) -> @location(0) vec4<f32> {
    let ndc = vec2<f32>(input.uv.x * 2.0 - 1.0, 1.0 - input.uv.y * 2.0);
    let world_far = scene.inv_view_proj * vec4<f32>(ndc, 0.001, 1.0);
    let ray = normalize(world_far.xyz / max(abs(world_far.w), 0.0001) - scene.camera_pos.xyz);

    let elev = clamp(ray.y, -0.35, 1.0);
    let t_low = smoothstep(-0.08, 0.24, elev);
    let t_high = smoothstep(0.16, 0.72, elev);
    var sky = mix(scene.sky_horizon.rgb, scene.sky_mid.rgb, t_low);
    sky = mix(sky, scene.sky_zenith.rgb, t_high);

    // Subtle below-horizon mist fade.
    if ray.y < 0.0 {
        sky = mix(sky, scene.sky_horizon.rgb * 0.82, clamp(-ray.y * 2.2, 0.0, 0.65));
    }

    // Crisp anime sun / moon disc + glowing concentric aura.
    let to_sun = normalize(-scene.sun_dir_shadow.xyz);
    let sun_cos = dot(ray, to_sun);
    let disc = smoothstep(0.9968, 0.9980, sun_cos);
    let inner_halo = pow(clamp(sun_cos, 0.0, 1.0), 48.0) * 0.55;
    let outer_halo = pow(clamp(sun_cos, 0.0, 1.0), 6.0) * 0.22;
    sky += scene.sun_disc_color.rgb * (disc * 1.1 + inner_halo + outer_halo);

    // Crisp pinpoint night stars in upper sky.
    let star_strength = scene.fog_color_star.w;
    if star_strength > 0.01 && ray.y > 0.04 {
        let star_coord = vec2<f32>(atan2(ray.z, ray.x), asin(clamp(ray.y, -1.0, 1.0))) * 78.0;
        let cell_id = floor(star_coord);
        let h = hash21(cell_id);
        if h > 0.968 {
            let jitter = vec2<f32>(hash21(cell_id + vec2<f32>(11.3, 4.7)), hash21(cell_id + vec2<f32>(3.1, 19.7))) * 0.56 - vec2<f32>(0.28);
            let d = length(fract(star_coord) - vec2<f32>(0.5) - jitter);
            let dot_star = smoothstep(0.17, 0.03, d);
            let twinkle = 0.65 + 0.35 * sin(scene.shadow_tint_time.w * 2.8 + h * 60.0);
            sky += vec3<f32>(1.15, 1.30, 1.75) * dot_star * star_strength * twinkle * smoothstep(0.04, 0.26, ray.y);
        }
    }

    // Stylized 2-tone cel-shaded cumulus clouds drifting on upper sky plane.
    if ray.y > 0.03 {
        let cloud_uv = ray.xz / (ray.y + 0.22) * 1.15 + vec2<f32>(scene.shadow_tint_time.w * 0.018, 0.0);
        let n = cloud_fbm(cloud_uv);
        let n_lit = cloud_fbm(cloud_uv + to_sun.xz * 0.14);
        let density = smoothstep(0.52, 0.58, n);
        let lit_band = smoothstep(0.46, 0.54, n + (n - n_lit) * 0.9 + 0.08);
        let cloud_col = mix(scene.cloud_shadow.rgb, scene.cloud_lit.rgb, lit_band);
        let horizon_fade = smoothstep(0.03, 0.18, ray.y);
        sky = mix(sky, cloud_col, density * horizon_fade * 0.88);
    }

    return vec4<f32>(sky, 1.0);
}

// ---------------- PASS 2: HUE-SHIFTED CEL-SHADED MRT PASS ----------------

// vs_sky covers the viewport at reverse-Z far depth. The pipeline masks scene color.
@fragment
fn fs_reset_depth(input: SkyOut) -> @location(0) vec4<f32> {
    return vec4<f32>(0.0);
}

@fragment
fn fs_reset_depth_normal(input: SkyOut) -> CelFragMrt {
    return CelFragMrt(vec4<f32>(0.0), vec4<f32>(0.0));
}

@vertex
fn vs_cel(input: VertexIn, @builtin(instance_index) draw_index: u32) -> CelOut {
    let d = draws[draw_index];
    let world = d.model * vec4<f32>(input.position, 1.0);
    let raw_n = normalize((d.normal_matrix * vec4<f32>(input.normal, 0.0)).xyz);
    // Foliage lift bends normals smoothly toward +Y for bright painterly anime canopies.
    let n = normalize(mix(raw_n, vec3<f32>(0.0, 1.0, 0.0), d.params.z));
    var out: CelOut;
    out.clip = scene.view_proj * world;
    out.world_pos = world.xyz;
    out.world_normal = n;
    out.draw_index = draw_index;
    return out;
}

fn sample_cel_shadow(world_pos: vec3<f32>, world_normal: vec3<f32>, ndotl: f32) -> f32 {
    if scene.sun_dir_shadow.w < 0.5 {
        return 1.0;
    }
    // Normal-offset bias eliminates acne cleanly on stylized curved & flat surfaces.
    let bias_offset = world_normal * (0.045 + 0.045 * (1.0 - clamp(ndotl, 0.0, 1.0)));
    let clip = scene.shadow_view_proj * vec4<f32>(world_pos + bias_offset, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if uv.x < 0.002 || uv.x > 0.998 || uv.y < 0.002 || uv.y > 0.998 || ndc.z <= 0.0 || ndc.z >= 1.0 {
        return 1.0;
    }
    let texel = vec2<f32>(1.0) / vec2<f32>(textureDimensions(shadow_tex));
    let z = clamp(ndc.z - 0.00045, 0.0, 1.0);
    if scene.penumbra_scale.x > 0.0 {
        let dims = vec2<i32>(textureDimensions(shadow_tex));
        let center = vec2<i32>(uv * vec2<f32>(dims));
        var blockers = 0.0;
        var depth_sum = 0.0;
        for (var y = -2; y <= 2; y++) {
            for (var x = -2; x <= 2; x++) {
                let pixel = clamp(center + vec2<i32>(x, y) * 4, vec2<i32>(0), dims - vec2<i32>(1));
                let depth = textureLoad(shadow_tex, pixel, 0);
                if depth < z {
                    depth_sum += depth;
                    blockers += 1.0;
                }
            }
        }
        if blockers == 0.0 {
            return 1.0;
        }
        let gap = z - depth_sum / blockers;
        let radius = clamp(gap * scene.penumbra_scale.xy, texel, 8.0 * texel);
        var visibility = 0.0;
        for (var y = -2; y <= 2; y++) {
            for (var x = -2; x <= 2; x++) {
                let offset = vec2<f32>(f32(x), f32(y)) * 0.5 * radius;
                visibility += textureSampleCompareLevel(shadow_tex, shadow_sampler, uv + offset, z);
            }
        }
        return visibility / 25.0;
    }
    var sum = 0.0;
    sum += textureSampleCompareLevel(shadow_tex, shadow_sampler, uv + texel * vec2<f32>(-1.0, -1.0), z);
    sum += textureSampleCompareLevel(shadow_tex, shadow_sampler, uv + texel * vec2<f32>( 1.0, -1.0), z);
    sum += textureSampleCompareLevel(shadow_tex, shadow_sampler, uv + texel * vec2<f32>(-1.0,  1.0), z);
    sum += textureSampleCompareLevel(shadow_tex, shadow_sampler, uv + texel * vec2<f32>( 1.0,  1.0), z);
    sum += textureSampleCompareLevel(shadow_tex, shadow_sampler, uv, z);
    let raw = sum * 0.2;
    // Sharpen PCF slightly so shadows feel crisp and graphic rather than blurry.
    return smoothstep(0.28, 0.72, raw);
}

fn eval_cel_ramp(lit_factor: f32, style: f32) -> f32 {
    if style > 1.5 {
        // Style 2: Soft Ghibli painterly ramp (smooth midtone transition).
        let mid = smoothstep(0.06, 0.36, lit_factor) * 0.55;
        let hi = smoothstep(0.45, 0.78, lit_factor) * 0.45;
        return mid + hi;
    }
    // Style 0 & 1: Crisp 3-band anime cel ramp with slight anti-aliased shoulder.
    let shadow_to_mid = smoothstep(0.14, 0.19, lit_factor) * 0.52;
    let mid_to_lit = smoothstep(0.54, 0.59, lit_factor) * 0.48;
    return shadow_to_mid + mid_to_lit;
}

fn apply_aerial_fog(rgb: vec3<f32>, world_pos: vec3<f32>) -> vec3<f32> {
    let dist = length(world_pos - scene.camera_pos.xyz);
    let fog_t = 1.0 - exp(-max(dist - scene.sky_horizon.w, 0.0) * scene.bounce_tint_fog.w);
    return mix(rgb, scene.fog_color_star.xyz, clamp(fog_t, 0.0, 0.62));
}

fn shade_cel(input: CelOut) -> vec3<f32> {
    let d = draws[input.draw_index];
    let n = normalize(input.world_normal);
    let v = normalize(scene.camera_pos.xyz - input.world_pos);
    let l = normalize(-scene.sun_dir_shadow.xyz);
    let style = scene.sun_color_style.w;

    let raw_ndotl = dot(n, l);
    let half_lambert = raw_ndotl * 0.5 + 0.5;
    let shadow = sample_cel_shadow(input.world_pos, n, raw_ndotl);

    // Combine directional angle and cast shadow cleanly into the cel band input.
    let lit_input = min(half_lambert, mix(0.08, 1.0, shadow));
    let ramp = eval_cel_ramp(lit_input, style);

    // Hue-shifted shadow color blended with global atmospheric shadow tint.
    let cool_shadow = d.shadow_color.rgb * mix(vec3<f32>(1.0), scene.shadow_tint_time.xyz * 1.45, 0.45);
    let lit_albedo = d.base_color.rgb * scene.sun_color_style.rgb;
    var color = mix(cool_shadow, lit_albedo, ramp);

    // Warm ground bounce fill on downward-facing surfaces in shadow.
    let bounce = clamp(-n.y * 0.5 + 0.5, 0.0, 1.0) * (1.0 - ramp * 0.7);
    color += d.base_color.rgb * scene.bounce_tint_fog.rgb * bounce * 0.55;

    // Stepped anime specular highlight.
    let h = normalize(l + v);
    let ndoth = max(dot(n, h), 0.0);
    let spec_band = smoothstep(d.params.x - 0.015, d.params.x + 0.015, ndoth);
    color += scene.sun_color_style.rgb * spec_band * d.emissive_spec.w * shadow;

    // Sun-gated directional rim light (signature anime edge pop!).
    let fresnel = pow(clamp(1.0 - max(dot(n, v), 0.0), 0.0, 1.0), 3.2);
    let rim_gate = smoothstep(-0.1, 0.45, raw_ndotl) * mix(0.28, 1.0, shadow);
    let rim_step = select(smoothstep(0.28, 0.42, fresnel), fresnel, style > 1.5);
    color += mix(scene.sky_horizon.rgb, scene.sun_color_style.rgb, 0.65) * rim_step * rim_gate * d.params.y * 0.52;

    // Warm glowing shrine lantern point lights (quantized in cel mode for cohesive look).
    let light_count = min(u32(scene.viewport_counts.z + 0.5), 8u);
    let lantern_scale = scene.viewport_counts.w;
    for (var i = 0u; i < light_count; i += 1u) {
        let pl = scene.lights[i];
        let to_l = pl.pos_range.xyz - input.world_pos;
        let dist = length(to_l);
        let range = max(pl.pos_range.w, 0.001);
        if dist < range {
            let atten = pow(1.0 - dist / range, 1.85);
            let p_ndotl = max(dot(n, to_l / max(dist, 0.0001)), 0.0);
            let p_band = smoothstep(0.05, 0.28, p_ndotl) * 0.75 + 0.25;
            color += d.base_color.rgb * pl.color_intensity.rgb * (pl.color_intensity.w * lantern_scale * atten * p_band * 0.34);
        }
    }

    // Emissive glow (lantern cores, guardian eyes, floating rune monolith).
    color += d.emissive_spec.rgb * mix(1.0, 1.35, clamp(lantern_scale * 0.4, 0.0, 1.0));
    return apply_aerial_fog(color, input.world_pos);
}

@fragment
fn fs_cel_only(input: CelOut) -> @location(0) vec4<f32> {
    return vec4<f32>(shade_cel(input), 1.0);
}

@fragment
fn fs_cel_mrt(input: CelOut) -> CelFragMrt {
    let rgb = shade_cel(input);
    let vn = normalize((scene.view_rot * vec4<f32>(normalize(input.world_normal), 0.0)).xyz);
    var out: CelFragMrt;
    out.color = vec4<f32>(rgb, 1.0);
    out.view_normal = vec4<f32>(vn, 1.0);
    return out;
}

// ---------------- PASS 3: WELDED-NORMAL INVERTED-HULL SILHOUETTE ----------------

@vertex
fn vs_outline(input: VertexIn, @builtin(instance_index) draw_index: u32) -> OutlineOut {
    let d = draws[draw_index];
    let width_px = d.outline_color_width.w;
    let world = d.model * vec4<f32>(input.position, 1.0);
    var clip = scene.view_proj * world;

    if width_px > 0.01 {
        let world_sn = normalize((d.normal_matrix * vec4<f32>(input.smooth_normal, 0.0)).xyz);
        let clip_n = (scene.view_proj * vec4<f32>(world_sn, 0.0)).xy;
        let len_xy = length(clip_n);
        if len_xy > 1e-5 {
            let dir_ndc = clip_n / len_xy;
            // Distance-compensated screen-space thickness so far structures don't turn into ink blobs.
            let dist_scale = clamp(12.0 / max(clip.w, 1.0), 0.42, 1.25);
            let px = width_px * dist_scale;
            let ndc_offset = dir_ndc * vec2<f32>(
                px * 2.0 / max(scene.viewport_counts.x, 1.0),
                px * 2.0 / max(scene.viewport_counts.y, 1.0),
            );
            clip = vec4<f32>(clip.xy + ndc_offset * clip.w, clip.z - 0.00018 * clip.w, clip.w);
        }
    }

    var out: OutlineOut;
    out.clip = clip;
    out.color = d.outline_color_width.rgb;
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_outline(input: OutlineOut) -> @location(0) vec4<f32> {
    return vec4<f32>(apply_aerial_fog(input.color, input.world_pos), 1.0);
}
