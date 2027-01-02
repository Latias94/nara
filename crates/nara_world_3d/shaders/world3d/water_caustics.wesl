import package::core::math::PI;
import package::core::region::ImageRegionUniform;
import package::pbr::bindings::{DIRECTIONAL, lights, view};
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::gi::lightmap_array;
import package::pbr::reflections::ibl_sampler;
import package::pbr::shadows::directional_shadow_single;
import package::pbr::view_lighting::cloud_shadow_visibility;
import package::post::fullscreen::fullscreen_position;

const MAX_EXCLUSIONS: u32 = 32u;
const CAUSTICS_GOLDEN_ANGLE: f32 = 2.39996323;
const SOLAR_HALF_ANGLE_TAN: f32 = 0.0046252; // tan(0.265 deg)
const HALF_FLOAT_MAX: f32 = 65504.0;
const CAUSTIC_MAX_GAIN: f32 = 32.0;
const TWO_PI: f32 = 6.283185307179586;

struct CausticsComputeUniform {
    // [res, fft_enabled, ocean_resolution, unused]
    config: vec4u,
    // [tile_size_m, inv_tile_size_m, gerstner_amp, gerstner_freq]
    tile_gerstner: vec4f,
    // [slice0, slice1, slice2, slice3] logarithmic depths in meters
    slice_depths: vec4f,
    // Water-local [sun_toward_x, sun_toward_y, sun_toward_z, penumbra_scatter_rad]
    sun_dir: vec4f,
    // [harmonic0, harmonic1, harmonic2, 0.5 / ocean_resolution]
    patches: vec4f,
    // Water-anchored cascade UV phases for cascades 0..2
    band_phase: array<vec4f, 3>,
    // Gerstner 3-octave phases reduced mod 2*PI in f64
    gerstner_phase: vec4f,
    // Fixed water-local origin (0, 0) for zero camera-tile phase jump
    tile_origin: vec4f,
}

struct CausticsExclusion {
    row_x: vec4f,
    row_y: vec4f,
    row_z: vec4f,
    half_size: vec4f,
    hull_a: vec4f,
    hull_b: vec4f,
}

struct CausticsProjectUniform {
    clip_to_relative: mat4x4f,
    region: ImageRegionUniform,
    // [tile_phase_u, tile_phase_v, inv_tile_size_x, inv_tile_size_z]
    caustics_bounds: vec4f,
    // [0.75, 2.25, 6.75, 20.25]
    slice_depths: vec4f,
    // [strength, dispersion_scale, exposure, max_depth_fade]
    water_params: vec4f,
    // [sigma_abs_r, sigma_abs_g, sigma_abs_b, exclusion_count_f32]
    absorption: vec4f,
    // World-space [sun_toward_x, sun_toward_y, sun_toward_z, is_finite_water]
    sun_toward: vec4f,
    // Orthonormal water-metric [refracted_x, refracted_y, refracted_z, world_meters_per_local_y]
    refracted_light_local: vec4f,
    // Orthonormal world-space [refracted_x, refracted_y, refracted_z, inv_neg_cos_t]
    refracted_light_world: vec4f,
    // Source directional light travel direction matching lights[i].direction_outer.xyz
    light_direction: vec4f,
    cloud_bounds: vec4f,
    cloud_direction: vec4f,
    // Finite water half-extents in water-local XZ: [half_x, half_z, 0.0, 0.0]
    water_half_extents: vec4f,
    // 3x4 affine mapping camera-relative world position into water-local space (3 rows)
    water_local_from_rel: array<vec4f, 3>,
    // Packed inverse transforms matching WaterUniform exclusion layout (96 B each)
    exclusions: array<CausticsExclusion, 32>,
}

// Compute bindings (cs_splat & cs_resolve share group 0)
@group(0) @binding(0) var<uniform> compute_u: CausticsComputeUniform;
@group(0) @binding(1) var ocean_displacement: texture_2d_array<f32>;
@group(0) @binding(2) var ocean_normal: texture_2d_array<f32>;
@group(0) @binding(3) var ocean_sampler: sampler;
@group(0) @binding(4) var<storage, read_write> accum: array<atomic<u32>>;
@group(0) @binding(5) var output_map: texture_storage_2d<rgba16float, write>;

// Raster projection bindings (group 0 = PBR scene_lighting_group, group 1 = caustics project)
@group(1) @binding(0) var<uniform> proj: CausticsProjectUniform;
@group(1) @binding(1) var opaque_depth: texture_depth_2d;
@group(1) @binding(1) var opaque_depth_msaa: texture_depth_multisampled_2d;
@group(1) @binding(2) var caustics_map: texture_2d<f32>;
@group(1) @binding(3) var cloud_map: texture_2d<f32>;
@group(1) @binding(4) var linear_repeat: sampler;
@group(1) @binding(5) var linear_clamp: sampler;

// Evaluates Gerstner waves with wavevectors quantized to exact periodic harmonics of the
// water-anchored caustic tile so repeating across tile edges has zero seam or camera-tile snap.
fn evaluate_gerstner(local_xz: vec2f) -> mat2x3f {
    let amp = compute_u.tile_gerstner.z;
    let freq = compute_u.tile_gerstner.w;
    if amp <= 1e-6 || freq <= 1e-6 {
        return mat2x3f(vec3f(0.0), vec3f(0.0, 1.0, 0.0));
    }
    let tile_size = max(compute_u.tile_gerstner.x, 1.0);
    let fund = TWO_PI / tile_size;
    let dirs = array<vec2f, 3>(
        vec2f(0.8, 0.6),
        vec2f(-0.6, 0.8),
        vec2f(0.28, -0.96),
    );
    let freq_scales = array<f32, 3>(1.0, 1.91, 3.23);
    let amp_scales = array<f32, 3>(0.55, 0.29, 0.16);
    let phases = array<f32, 3>(
        compute_u.gerstner_phase.x,
        compute_u.gerstner_phase.y,
        compute_u.gerstner_phase.z,
    );
    var disp = vec3f(0.0);
    var dx = vec3f(1.0, 0.0, 0.0);
    var dz = vec3f(0.0, 0.0, 1.0);
    for (var i = 0u; i < 3u; i += 1u) {
        let raw_k = dirs[i] * (freq * freq_scales[i]);
        let harmonics = round(raw_k / fund);
        let fallback_h = select(
            vec2f(0.0, select(-1.0, 1.0, dirs[i].y >= 0.0)),
            vec2f(select(-1.0, 1.0, dirs[i].x >= 0.0), 0.0),
            abs(dirs[i].x) >= abs(dirs[i].y),
        );
        let k_vec = select(harmonics * fund, fallback_h * fund, all(harmonics == vec2f(0.0)));
        let k = length(k_vec);
        let d = k_vec / max(k, 1e-5);
        let a = amp * amp_scales[i];
        let horiz = min(a * 0.5, 0.24 / max(k, 0.0001));
        let phase = dot(k_vec, local_xz) - phases[i];
        let s = sin(phase);
        let c = cos(phase);
        disp += vec3f(d.x * horiz * c, a * s, d.y * horiz * c);
        let deriv = vec3f(-d.x * horiz * s, a * c, -d.y * horiz * s);
        dx += deriv * k_vec.x;
        dz += deriv * k_vec.y;
    }
    let n = normalize(cross(dz, dx));
    return mat2x3f(disp, select(n, vec3f(0.0, 1.0, 0.0), n.y <= 0.0));
}

// Exact-sum integer bilinear splatting: w00 + w10 + w01 + w11 === total_weight identically.
// Subtract 0.5 so a texel center at (ix + 0.5, iy + 0.5) maps with zero shift onto integer
// texel (ix, iy).
fn splat_bilinear(slice_base: u32, res: u32, pos_tex: vec2f, total_weight: u32) {
    let fres = f32(res);
    let shifted = pos_tex - vec2f(0.5);
    let wrapped = shifted - floor(shifted / fres) * fres;
    let p0 = vec2u(floor(wrapped)) % vec2u(res);
    let p1 = (p0 + vec2u(1u)) % vec2u(res);
    let f = fract(wrapped);

    let wx1 = u32(floor(f.x * f32(total_weight) + 0.5));
    let wx0 = total_weight - wx1;
    let w01 = u32(floor(f.y * f32(wx0) + 0.5));
    let w00 = wx0 - w01;
    let w11 = u32(floor(f.y * f32(wx1) + 0.5));
    let w10 = wx1 - w11;

    if w00 != 0u {
        atomicAdd(&accum[slice_base + p0.y * res + p0.x], w00);
    }
    if w10 != 0u {
        atomicAdd(&accum[slice_base + p0.y * res + p1.x], w10);
    }
    if w01 != 0u {
        atomicAdd(&accum[slice_base + p1.y * res + p0.x], w01);
    }
    if w11 != 0u {
        atomicAdd(&accum[slice_base + p1.y * res + p1.x], w11);
    }
}

@compute @workgroup_size(8, 8, 1)
fn cs_splat(@builtin(global_invocation_id) gid: vec3u) {
    let res = compute_u.config.x;
    if gid.x >= res || gid.y >= res {
        return;
    }
    let tile_size = compute_u.tile_gerstner.x;
    let tile_uv = (vec2f(gid.xy) + 0.5) / f32(res);
    let local_xz = tile_uv * tile_size;

    var disp = vec3f(0.0);
    var wave_normal = vec3f(0.0, 1.0, 0.0);
    if compute_u.config.y != 0u {
        let half_texel = compute_u.patches.w;
        var slope = vec2f(0.0);
        for (var c = 0u; c < 3u; c += 1u) {
            let harmonic = compute_u.patches[c];
            if harmonic > 0.0 {
                // Exact integer harmonic wrap across [0, 1) guarantees zero seam on OpenOcean
                // and cascades 1 & 2 while staying phase-locked with water.wesl::ocean_uv.
                let uv = tile_uv * harmonic + compute_u.band_phase[c].xy + vec2f(half_texel);
                disp += textureSampleLevel(ocean_displacement, ocean_sampler, uv, i32(c), 0.0).xyz;
                let lean = textureSampleLevel(ocean_normal, ocean_sampler, uv, i32(c), 0.0);
                slope += lean.xy;
            }
        }
        // Match fft_ocean.wesl:315-319 & water.wesl:381-383: normal_map packs signed
        // horizontal normal ratio `cross_n.xz / cross_n.y` -> reconstruct (+slope.x, 1, +slope.y).
        wave_normal = normalize(vec3f(slope.x, 1.0, slope.y));
    } else {
        let wave = evaluate_gerstner(compute_u.tile_origin.xy + local_xz);
        disp = wave[0];
        wave_normal = wave[1];
    }

    let sun_toward = normalize(compute_u.sun_dir.xyz);
    let incident = -sun_toward;
    let flat_refract = refract(incident, vec3f(0.0, 1.0, 0.0), 0.75);
    let wave_refract = refract(incident, wave_normal, 0.75);
    let flat_slope = flat_refract.xz / max(-flat_refract.y, 0.18);
    let wave_slope = wave_refract.xz / max(-wave_refract.y, 0.18);
    let delta_slope = wave_slope - flat_slope;

    let inv_texel = f32(res) * compute_u.tile_gerstner.y;
    let base_pos = vec2f(gid.xy) + 0.5;
    let stride = res * res;
    let scatter_tan = SOLAR_HALF_ANGLE_TAN + compute_u.sun_dir.w;

    // 4 Vogel-disc solar penumbra taps * 64u = exact 256u flux per source texel.
    for (var s = 0u; s < 4u; s += 1u) {
        let depth = compute_u.slice_depths[s];
        let shift_xz = delta_slope * depth + disp.xz;
        let center_tex = base_pos + shift_xz * inv_texel;
        let penumbra_tex = depth * scatter_tan * inv_texel;
        let slice_base = s * stride;
        for (var k = 0u; k < 4u; k += 1u) {
            let r = sqrt((f32(k) + 0.5) * 0.25) * penumbra_tex;
            let theta = f32(k) * CAUSTICS_GOLDEN_ANGLE;
            let jitter = vec2f(cos(theta), sin(theta)) * r;
            splat_bilinear(slice_base, res, center_tex + jitter, 64u);
        }
    }
}

@compute @workgroup_size(8, 8, 1)
fn cs_resolve(@builtin(global_invocation_id) gid: vec3u) {
    let res = compute_u.config.x;
    if gid.x >= res || gid.y >= res {
        return;
    }
    let idx = gid.y * res + gid.x;
    let stride = res * res;
    var resolved = vec4f(0.0);
    for (var s = 0u; s < 4u; s += 1u) {
        let raw = atomicLoad(&accum[s * stride + idx]);
        atomicStore(&accum[s * stride + idx], 0u);
        resolved[s] = min(f32(raw) / 256.0, CAUSTIC_MAX_GAIN);
    }
    textureStore(output_map, vec2i(gid.xy), resolved);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn to_water_local(rel_pos: vec3f) -> vec3f {
    let p = vec4f(rel_pos, 1.0);
    return vec3f(
        dot(proj.water_local_from_rel[0], p),
        dot(proj.water_local_from_rel[1], p),
        dot(proj.water_local_from_rel[2], p),
    );
}

fn is_excluded(rel_pos: vec3f) -> bool {
    let count = u32(proj.absorption.w);
    let point = vec4f(rel_pos, 1.0);
    for (var i = 0u; i < count; i += 1u) {
        let ex = proj.exclusions[i];
        let local = vec3f(dot(ex.row_x, point), dot(ex.row_y, point), dot(ex.row_z, point));
        if ex.half_size.w > 1.5 {
            // Closed-form analytic open-top hull SDF (matches water.wesl & WaterExclusionShape3d::Hull).
            let half_len = ex.hull_a.x;
            let half_beam = ex.hull_a.y;
            let keel_y = ex.hull_a.z;
            let deck_y = ex.hull_a.w;
            let inset = max(ex.hull_b.w, 0.0);
            if local.y >= keel_y + inset && local.y <= deck_y && abs(local.z) <= max(half_len - inset, 0.0) {
                let u = clamp(local.z / max(half_len, 1e-5), -1.0, 1.0);
                let transom = clamp(ex.hull_b.z, 0.0, 1.0);
                let power = select(ex.hull_b.y, ex.hull_b.x, u >= 0.0);
                let base_plan = max(1.0 - pow(abs(u), clamp(power, 0.25, 12.0)), 0.0);
                let plan = select(transom + (1.0 - transom) * base_plan, base_plan, u >= 0.0);
                let v_t = clamp((local.y - keel_y) / max(deck_y - keel_y, 1e-5), 0.0, 1.0);
                let half_w = max(half_beam * plan * sqrt(v_t) - inset, 0.0);
                if abs(local.x) <= half_w {
                    return true;
                }
            }
        } else if all(abs(local) <= ex.half_size.xyz) {
            if ex.half_size.w < 0.5 {
                return true;
            }
            let r = max(ex.half_size.x, 1e-6);
            if (local.x * local.x + local.z * local.z) / (r * r) <= 1.0 {
                return true;
            }
        }
    }
    return false;
}

fn sample_caustics_4slice(uv: vec2f, depth: f32) -> f32 {
    let slices = textureSampleLevel(caustics_map, linear_repeat, uv, 0.0);
    let d0 = proj.slice_depths.x;
    let d1 = proj.slice_depths.y;
    let d2 = proj.slice_depths.z;
    let d3 = proj.slice_depths.w;
    if depth <= d0 {
        return mix(1.0, slices.x, smoothstep(0.0, d0, depth));
    }
    if depth <= d1 {
        let t = log(depth / d0) / max(log(d1 / d0), 1e-5);
        return mix(slices.x, slices.y, clamp(t, 0.0, 1.0));
    }
    if depth <= d2 {
        let t = log(depth / d1) / max(log(d2 / d1), 1e-5);
        return mix(slices.y, slices.z, clamp(t, 0.0, 1.0));
    }
    let t = log(min(depth, d3) / d2) / max(log(d3 / d2), 1e-5);
    return mix(slices.z, slices.w, clamp(t, 0.0, 1.0));
}

fn unproject_relative(pixel: vec2f, depth: f32) -> vec3f {
    let rect_min = vec2f(proj.region.active_rect.xy);
    let rect_size = max(vec2f(proj.region.active_rect.zw), vec2f(1.0));
    let uv = clamp((pixel - rect_min) / rect_size, vec2f(0.0), vec2f(1.0));
    let ndc = uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let clip = proj.clip_to_relative * vec4f(ndc, depth, 1.0);
    return clip.xyz / max(clip.w, 1e-6);
}

fn project_sample(
    position: vec4f,
    pix: vec2i,
    depth: f32,
    pl: vec2i,
    dl: f32,
    pr: vec2i,
    dr: f32,
    pu: vec2i,
    du: f32,
    pd: vec2i,
    dd: f32,
) -> vec4f {
    if depth <= 0.0 || proj.water_params.x <= 0.0 {
        discard;
    }
    let rel = unproject_relative(position.xy, max(depth, 1e-6));

    // Transform receiver into water-local space so rotated, scaled, tilted, and origin-rebased
    // water bodies project accurately, with perpendicular depth and Snell path length in true
    // world meters.
    let local_p = to_water_local(rel);
    let depth_below = -local_p.y * proj.refracted_light_local.w;
    if depth_below <= 0.0 {
        discard;
    }

    let refr_local = proj.refracted_light_local.xyz;
    let path_len = depth_below * proj.refracted_light_world.w;
    let entry_rel = rel - proj.refracted_light_world.xyz * path_len;
    let entry_local_xz = to_water_local(entry_rel).xz;

    if proj.sun_toward.w > 0.5 {
        let half = proj.water_half_extents.xy;
        if abs(local_p.x) > half.x || abs(local_p.z) > half.y
            || abs(entry_local_xz.x) > half.x || abs(entry_local_xz.y) > half.y
        {
            discard;
        }
    }
    if is_excluded(rel) || is_excluded(entry_rel) {
        discard;
    }

    // Reconstruct surface tangent vectors via neighbor min-depth-delta finite differences from
    // opaque_depth so silhouette edges adjacent to cleared sky depth (0.0) never pick up 100 km
    // sky deltas, and orient n_geo against the true view ray (works for perspective & ortho).
    let valid_l = dl > 0.0 && any(pl != pix);
    let valid_r = dr > 0.0 && any(pr != pix);
    let diff_l = select(1e30, abs(dl - depth), valid_l);
    let diff_r = select(1e30, abs(dr - depth), valid_r);
    let has_x = valid_l || valid_r;
    var dx = vec3f(0.0);
    if has_x {
        if diff_r <= diff_l {
            let pos_r = position.xy + vec2f(f32(pr.x - pix.x), 0.0);
            dx = unproject_relative(pos_r, dr) - rel;
        } else {
            let pos_l = position.xy + vec2f(f32(pl.x - pix.x), 0.0);
            dx = rel - unproject_relative(pos_l, dl);
        }
    }

    let valid_u = du > 0.0 && any(pu != pix);
    let valid_d = dd > 0.0 && any(pd != pix);
    let diff_u = select(1e30, abs(du - depth), valid_u);
    let diff_d = select(1e30, abs(dd - depth), valid_d);
    let has_y = valid_u || valid_d;
    var dy = vec3f(0.0);
    if has_y {
        if diff_d <= diff_u {
            let pos_d = position.xy + vec2f(0.0, f32(pd.y - pix.y));
            dy = unproject_relative(pos_d, dd) - rel;
        } else {
            let pos_u = position.xy + vec2f(0.0, f32(pu.y - pix.y));
            dy = rel - unproject_relative(pos_u, du);
        }
    }

    let ray = unproject_relative(position.xy, 1.0) - unproject_relative(position.xy, 0.5);
    let ray_len = length(ray);
    let view_dir = select(vec3f(0.0, 1.0, 0.0), ray / max(ray_len, 1e-6), ray_len > 1e-6);
    var n_geo = view_dir;
    if has_x && has_y {
        let raw_n = cross(dy, dx);
        let n_len = length(raw_n);
        if n_len > 1e-8 {
            n_geo = raw_n / n_len;
            if dot(n_geo, view_dir) < 0.0 {
                n_geo = -n_geo;
            }
        }
    }

    let sun_toward = normalize(proj.sun_toward.xyz);
    let n_dot_l = max(dot(n_geo, sun_toward), 0.0);
    if n_dot_l <= 0.0 {
        discard;
    }

    // Match the exact source directional light that generated this caustics map.
    var sun_radiance = vec3f(0.0);
    var visibility = 1.0;
    for (var i = 0u; i < view.counts.w; i += 1u) {
        let light = lights[i];
        if light.kind == DIRECTIONAL
            && all(abs(light.direction_outer.xyz - proj.light_direction.xyz) <= vec3f(1e-3))
        {
            sun_radiance = light.radiance;
            if view.counts.z == i + 1u {
                visibility = directional_shadow_single(rel, sun_toward, light.shadow_filter.xyz);
            }
            if all(abs(light.direction_outer.xyz - proj.cloud_direction.xyz) <= vec3f(1e-5)) {
                visibility *= cloud_shadow_visibility(cloud_map, linear_clamp, proj.cloud_bounds, entry_rel.xz);
            }
            let footprint = mat3x3f(dx, dy, vec3f(0.0));
            sun_radiance *= cookie_modulation(light, rel, footprint, lightmap_array, ibl_sampler);
            break;
        }
    }
    if all(sun_radiance <= vec3f(0.0)) || visibility <= 0.0 {
        discard;
    }

    // Periodic UV using only the 3x3 linear basis on camera-relative entry_rel plus the f64-reduced
    // tile phase in caustics_bounds.xy (zero 1e6 m quantization jitter).
    let entry_local_delta_xz = vec2f(
        dot(proj.water_local_from_rel[0].xyz, entry_rel),
        dot(proj.water_local_from_rel[2].xyz, entry_rel),
    );
    let base_uv = entry_local_delta_xz * proj.caustics_bounds.zw + proj.caustics_bounds.xy;

    // 3-tap lateral + longitudinal chromatic dispersion on Desktop/BalancedUma; 1-tap on CompactTbdr.
    var caustic_rgb = vec3f(0.0);
    let disp_scale = proj.water_params.y;
    if disp_scale > 0.0 {
        let lateral_raw = vec2f(refr_local.x, refr_local.z);
        let lateral_len = length(lateral_raw);
        let lateral_dir = select(
            vec2f(1.0, 0.0),
            lateral_raw / max(lateral_len, 1e-5),
            lateral_len > 1e-5,
        );
        let lateral_uv = lateral_dir * (0.012 * disp_scale * min(depth_below, 8.0) * proj.caustics_bounds.z);
        let r = sample_caustics_4slice(base_uv - lateral_uv, depth_below * 0.985);
        let g = sample_caustics_4slice(base_uv, depth_below);
        let b = sample_caustics_4slice(base_uv + lateral_uv, depth_below * 1.015);
        caustic_rgb = vec3f(r, g, b);
    } else {
        let c = sample_caustics_4slice(base_uv, depth_below);
        caustic_rgb = vec3f(c, c, c);
    }

    // Neutral flat-water baseline = 1.0 so flat water adds strictly zero spurious glow,
    // while focused wave cusps (> 1.0) project vivid caustic webs onto the seabed.
    let focus_excess = max(caustic_rgb - vec3f(1.0), vec3f(0.0));
    let shore_fade = smoothstep(0.0, 0.12, depth_below);
    let deep_fade = 1.0 - smoothstep(proj.water_params.w * 0.75, proj.water_params.w, depth_below);
    // Downward-only Beer-Lambert transport; WaterFeature3d (above water) or VolumetricFogFeature3d
    // (underwater) applies the upward camera-to-seabed extinction with zero double attenuation.
    let downward_trans = exp(-proj.absorption.xyz * path_len);

    let out_rgb = sun_radiance
        * focus_excess
        * downward_trans
        * (proj.water_params.x * proj.water_params.z * visibility * n_dot_l * shore_fade * deep_fade / PI);
    return vec4f(clamp(out_rgb, vec3f(0.0), vec3f(HALF_FLOAT_MAX)), 0.0);
}

@fragment fn fs_project(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let lo = vec2i(proj.region.active_rect.xy);
    let hi = lo + max(vec2i(proj.region.active_rect.zw), vec2i(1)) - vec2i(1);
    let pix = clamp(vec2i(position.xy), lo, hi);
    let depth = textureLoad(opaque_depth, pix, 0);
    let pl = clamp(pix + vec2i(-1, 0), lo, hi);
    let pr = clamp(pix + vec2i(1, 0), lo, hi);
    let pu = clamp(pix + vec2i(0, -1), lo, hi);
    let pd = clamp(pix + vec2i(0, 1), lo, hi);
    return project_sample(
        position,
        pix,
        depth,
        pl,
        textureLoad(opaque_depth, pl, 0),
        pr,
        textureLoad(opaque_depth, pr, 0),
        pu,
        textureLoad(opaque_depth, pu, 0),
        pd,
        textureLoad(opaque_depth, pd, 0),
    );
}

@fragment fn fs_project_msaa(
    @builtin(position) position: vec4f,
    @builtin(sample_index) sample_idx: u32,
) -> @location(0) vec4f {
    let lo = vec2i(proj.region.active_rect.xy);
    let hi = lo + max(vec2i(proj.region.active_rect.zw), vec2i(1)) - vec2i(1);
    let pix = clamp(vec2i(position.xy), lo, hi);
    let s = i32(sample_idx);
    let depth = textureLoad(opaque_depth_msaa, pix, s);
    let pl = clamp(pix + vec2i(-1, 0), lo, hi);
    let pr = clamp(pix + vec2i(1, 0), lo, hi);
    let pu = clamp(pix + vec2i(0, -1), lo, hi);
    let pd = clamp(pix + vec2i(0, 1), lo, hi);
    return project_sample(
        position,
        pix,
        depth,
        pl,
        textureLoad(opaque_depth_msaa, pl, s),
        pr,
        textureLoad(opaque_depth_msaa, pr, s),
        pu,
        textureLoad(opaque_depth_msaa, pu, s),
        pd,
        textureLoad(opaque_depth_msaa, pd, s),
    );
}
