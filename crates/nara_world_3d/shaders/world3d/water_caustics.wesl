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
    // [patch0_inv, patch1_inv, patch2_inv, 0.5 / ocean_resolution]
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
    // [0.0, 0.0, inv_tile_size_x, inv_tile_size_z] in water-local XZ
    caustics_bounds: vec4f,
    // [0.75, 2.25, 6.75, 20.25]
    slice_depths: vec4f,
    // [strength, dispersion_scale, exposure, max_depth_fade]
    water_params: vec4f,
    // [sigma_abs_r, sigma_abs_g, sigma_abs_b, exclusion_count_f32]
    absorption: vec4f,
    // World-space [sun_toward_x, sun_toward_y, sun_toward_z, is_finite_water]
    sun_toward: vec4f,
    // Water-local [refracted_x, refracted_y, refracted_z, 0.0]
    refracted_light_local: vec4f,
    // World-space [refracted_x, refracted_y, refracted_z, 0.0]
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
        let k_vec = select(harmonics * fund, dirs[i] * fund, all(harmonics == vec2f(0.0)));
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
    let texel_size = tile_size / f32(res);
    let local_xz = (vec2f(gid.xy) + 0.5) * texel_size;

    var disp = vec3f(0.0);
    var wave_normal = vec3f(0.0, 1.0, 0.0);
    if compute_u.config.y != 0u {
        let half_texel = compute_u.patches.w;
        var slope = vec2f(0.0);
        for (var c = 0u; c < 3u; c += 1u) {
            let patch_inv = compute_u.patches[c];
            if patch_inv > 0.0 {
                // Match water.wesl::ocean_uv (`xz * inverse_patch + phase + 0.5 / resolution`).
                let uv = local_xz * patch_inv + compute_u.band_phase[c].xy + vec2f(half_texel);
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

fn project_sample(position: vec4f, depth: f32) -> vec4f {
    // Compute derivatives across the full 2x2 quad before any early return.
    let rel = unproject_relative(position.xy, max(depth, 1e-6));
    let dx = dpdx(rel);
    let dy = dpdy(rel);

    if depth <= 0.0 || proj.water_params.x <= 0.0 {
        discard;
    }
    // Transform receiver into water-local space so rotated, scaled, tilted, and origin-rebased
    // water bodies project accurately.
    let local_p = to_water_local(rel);
    let depth_below = -local_p.y;
    if depth_below <= 0.0 {
        discard;
    }

    // Project seabed point along refracted sun vector to the water surface entry point.
    let refr_local = proj.refracted_light_local.xyz;
    let refr_inv_y = 1.0 / max(-refr_local.y, 0.20);
    let path_len = depth_below * refr_inv_y;
    let entry_local_xz = local_p.xz - refr_local.xz * path_len;
    let entry_rel = rel - proj.refracted_light_world.xyz * path_len;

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

    let raw_n = cross(dy, dx);
    let n_len = length(raw_n);
    var n_geo = vec3f(0.0, 1.0, 0.0);
    if n_len > 1e-8 {
        n_geo = raw_n / n_len;
        if dot(n_geo, -rel) < 0.0 {
            n_geo = -n_geo;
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

    let base_uv = (entry_local_xz - proj.caustics_bounds.xy) * proj.caustics_bounds.zw;

    // 3-tap lateral + longitudinal chromatic dispersion on Desktop/BalancedUma; 1-tap on CompactTbdr.
    var caustic_rgb = vec3f(0.0);
    let disp_scale = proj.water_params.y;
    if disp_scale > 0.0 {
        let lateral_dir = normalize(vec2f(refr_local.x, refr_local.z) + vec2f(1e-4, 0.0));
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
    let depth = textureLoad(opaque_depth, vec2i(position.xy), 0);
    return project_sample(position, depth);
}

@fragment fn fs_project_msaa(
    @builtin(position) position: vec4f,
    @builtin(sample_index) sample_idx: u32,
) -> @location(0) vec4f {
    let depth = textureLoad(opaque_depth_msaa, vec2i(position.xy), i32(sample_idx));
    return project_sample(position, depth);
}
