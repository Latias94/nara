import package::core::math::{PI, unit};
import package::world3d::water::{
    WakeInteractor, cascade_weight, crest_coverage, kelvin_wake, ocean_uv,
};

struct OceanUniform {
    resolution: u32,
    seed: u32,
    seconds: f32,
    choppiness: f32,
    wind_direction: vec2f,
    wind_speed: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
    displacement_limit: f32,
    fetch_m: f32,
    water_depth: f32,
    swell: vec4f, // Remote crossing swell direction XY, strength, wavenumber.
    bands: array<vec4f, 3>, // Patch size, inclusive k_min, exclusive k_max.
}

// Four complex transforms carry eight real fields. For Hermitian A and B,
// the inverse transform of A + iB yields A in its real part and B in its imaginary part.
struct Coefficients {
    re: vec4f,
    im: vec4f,
}

@group(0) @binding(0) var<uniform> ocean: OceanUniform;
@group(0) @binding(1) var<storage, read_write> initial: array<vec4f>;
@group(0) @binding(2) var<storage, read_write> coefficients: array<Coefficients>;
@group(0) @binding(3) var displacement_map: texture_storage_2d_array<rgba16float, write>;
@group(0) @binding(4) var normal_map: texture_storage_2d_array<rgba16float, write>;

const GRAVITY: f32 = 9.81;
const SURFACE_TENSION: f32 = 7.4e-5;
const TAU: f32 = 2.0 * PI;
const LANES: u32 = 64u;
// One in-place line with 256 entries at 32 bytes each fits in 8 KiB of workgroup memory.
var<workgroup> line: array<Coefficients, 256>;

fn hash(value: u32) -> u32 {
    var h = value ^ (value >> 16u);
    h *= 0x7feb352du;
    h = (h ^ (h >> 15u)) * 0x846ca68bu;
    return h ^ (h >> 16u);
}

fn random_open(value: u32) -> f32 {
    return (f32(hash(value) >> 9u) + 0.5) / 8388608.0;
}

fn wave_vector(point: vec2u, spacing: f32) -> vec2f {
    let n = ocean.resolution;
    let signed = vec2i(point) - vec2i(select(vec2u(0u), vec2u(n), point >= vec2u(n / 2u)));
    return vec2f(signed) * spacing;
}

fn index_of(point: vec2u, cascade: u32) -> u32 {
    let n = ocean.resolution;
    return (cascade * n + point.y) * n + point.x;
}

fn tma_attenuation(omega: f32, depth: f32) -> f32 {
    let omega_h = omega * sqrt(depth / GRAVITY);
    if omega_h <= 1.0 {
        return 0.5 * omega_h * omega_h;
    }
    if omega_h < 2.0 {
        let d = 2.0 - omega_h;
        return 1.0 - 0.5 * d * d;
    }
    return 1.0;
}

fn directional_spreading(ratio: f32, alignment: f32) -> f32 {
    // Donelan's sech-squared distribution with Banner's high-frequency broadening.
    var beta: f32;
    if ratio < 0.95 {
        beta = 2.61 * pow(max(ratio, 0.56), 1.3);
    } else if ratio < 1.6 {
        beta = 2.28 * pow(ratio, -1.3);
    } else {
        beta = pow(10.0, -0.4 + 0.8393 * pow(ratio, -1.134));
    }
    let theta = acos(clamp(alignment, -1.0, 1.0));
    let sech = 1.0 / cosh(beta * theta);
    return beta * sech * sech / (2.0 * tanh(beta * PI));
}

@compute @workgroup_size(8, 8)
fn init_h0(@builtin(global_invocation_id) id: vec3u) {
    let n = ocean.resolution;
    if any(id.xy >= vec2u(n)) {
        return;
    }
    let band = ocean.bands[id.z];
    let spacing = TAU / band.x;
    let k = wave_vector(id.xy, spacing);
    let magnitude = length(k);
    let index = index_of(id.xy, id.z);
    let has_wind = ocean.wind_speed > 0.0;
    let has_swell = id.z == 0u && ocean.swell.z > 0.0;
    // The radial bands are disjoint. DC and self-aliased Nyquist axes also stay empty.
    if magnitude == 0.0 || magnitude < band.y || magnitude >= band.z || (!has_wind && !has_swell) {
        initial[index] = vec4f(0.0);
        return;
    }
    let depth = max(ocean.water_depth, 0.25);
    let kd = min(magnitude * depth, 20.0);
    let th = tanh(kd);
    let sech2 = select(max(1.0 - th * th, 0.0), 0.0, magnitude * depth >= 20.0);
    let disp = GRAVITY * magnitude + SURFACE_TENSION * magnitude * magnitude * magnitude;
    let omega = sqrt(disp * th);
    let tma = tma_attenuation(omega, depth);
    let k_dir = k / magnitude;
    var density = 0.0;
    if has_wind {
        let wind = max(ocean.wind_speed, 0.05);
        let fetch_m = max(ocean.fetch_m, 100.0);
        let fetch_peak = 22.0 * pow(GRAVITY * GRAVITY / (wind * fetch_m), 1.0 / 3.0);
        // Use a common sea state across all bands. Finite fetch keeps the peak resolved on the swell grid.
        let peak = max(max(0.877 * GRAVITY / wind, fetch_peak), sqrt(1.5 * GRAVITY * TAU / ocean.bands[0].x));
        let alpha = 0.076 * pow(peak * wind / (22.0 * GRAVITY), 0.66);
        let ratio = omega / peak;
        let sigma = select(0.07, 0.09, ratio > 1.0);
        let peak_offset = (ratio - 1.0) / sigma;
        let peak_shape = exp(-0.5 * peak_offset * peak_offset);
        let jonswap = alpha * GRAVITY * GRAVITY * pow(omega, -5.0) *
            exp(-1.25 * pow(ratio, -4.0)) * pow(3.3, peak_shape);
        let direction = directional_spreading(ratio, dot(k_dir, ocean.wind_direction));
        let domega_dk = ((GRAVITY + 3.0 * SURFACE_TENSION * magnitude * magnitude) * th
            + disp * depth * sech2) / max(2.0 * omega, 1e-6);
        density += jonswap * tma * direction * domega_dk / magnitude;

        // Elfouhaily short-wave curvature tail for capillary sparkle on high-frequency bands.
        let c_m = 0.23;
        let k_m = 364.0;
        let u_star = 0.036 * ocean.wind_speed;
        let alpha_m = max(
            0.01 * select(1.0 + 3.0 * log(max(u_star, 1e-4) / c_m), 1.0 + log(max(u_star, 1e-4) / c_m), u_star < c_m),
            0.001,
        );
        let c_phase = omega / max(magnitude, 1e-5);
        let k_rel = magnitude / k_m - 1.0;
        let b_h = 0.5 * alpha_m * (c_m / max(c_phase, 1e-4)) * exp(-0.25 * k_rel * k_rel);
        let short_fade = smoothstep(0.0, 2.0, ocean.wind_speed) * smoothstep(1.5, 6.0, magnitude);
        let k4 = magnitude * magnitude * magnitude * magnitude;
        density += b_h * direction * short_fade / max(k4, 1e-6);
    }
    if has_swell {
        let k_s = ocean.swell.w;
        let dk_rel = (magnitude - k_s) / max(0.22 * k_s, 1e-4);
        let radial = exp(-0.5 * dk_rel * dk_rel);
        let angular = pow(max(dot(k_dir, ocean.swell.xy), 0.0), 14.0);
        let target_var = (0.30 * ocean.swell.z) * (0.30 * ocean.swell.z) * tma;
        density += target_var * radial * angular / max(0.364 * k_s * k_s, 1e-6);
    }
    if density <= 0.0 {
        // Preserve dispersion frequency omega so conjugate pairs (-k, k) rotate identically.
        initial[index] = vec4f(0.0, 0.0, omega, 0.0);
        return;
    }
    let seed = (index % (n * n)) ^ hash(ocean.seed ^ (id.z * 0x9e3779b9u));
    let phase = TAU * random_open(seed ^ 0x68bc21ebu);
    // Stratified variance-conserving amplitude draws suppress short-wave outlier spikes.
    let u_min = select(select(0.0, 0.05, id.z == 1u), 0.12, id.z >= 2u);
    let u_raw = random_open(seed ^ 0x02e5be93u);
    let u = u_min + (1.0 - u_min) * u_raw;
    let safe_u = max(u_min, 1e-6);
    let mean_factor = select(1.0, 1.0 + u_min * log(safe_u) / (1.0 - u_min), u_min > 0.0);
    let gaussian = sqrt(-2.0 * log(u) / mean_factor) * vec2f(cos(phase), sin(phase));
    // Convert density per angular frequency and direction to Cartesian k-space, then integrate
    // the frequency cell. Hermitian pairing gives 4x the variance of one Gaussian component.
    let amplitude = 0.5 * sqrt(density) * spacing * f32(n * n);
    initial[index] = vec4f(gaussian * amplitude, omega, 0.0);
}

fn complex_product(a: vec2f, b: vec2f) -> vec2f {
    return vec2f(a.x * b.x - a.y * b.y, a.x * b.y + a.y * b.x);
}

fn pack_pair(a: vec2f, b: vec2f) -> vec2f {
    return vec2f(a.x - b.y, a.y + b.x);
}

@compute @workgroup_size(8, 8)
fn evolve_spectrum(@builtin(global_invocation_id) id: vec3u) {
    let n = ocean.resolution;
    let point = id.xy;
    if any(point >= vec2u(n)) {
        return;
    }
    let index = index_of(point, id.z);
    let opposite = (vec2u(n) - point) % vec2u(n);
    let h0 = initial[index];
    let h0_opposite = initial[index_of(opposite, id.z)];
    let omega = max(h0.z, h0_opposite.z);
    let phase = -omega * ocean.seconds;
    let rotation = normalize(vec2f(cos(phase), sin(phase)));
    // Pair counter-propagating terms so H(-k, t) is the conjugate of H(k, t).
    let h = (complex_product(h0.xy, rotation) +
        complex_product(h0_opposite.xy, rotation) * vec2f(1.0, -1.0)) * ocean.amplitude_scale;
    let ih = vec2f(-h.y, h.x);
    let k = wave_vector(point, TAU / ocean.bands[id.z].x);
    let k_len = length(k);
    let coth_kd = select(
        1.0,
        min(1.0 / max(tanh(min(k_len * max(ocean.water_depth, 0.25), 20.0)), 0.1), 2.5),
        k_len > 0.0,
    );
    let chop = k * (ocean.choppiness * coth_kd / max(k_len, 1e-6));
    let height_and_x = pack_pair(h, ih * chop.x);
    let z_and_slope_x = pack_pair(ih * chop.y, ih * k.x);
    let slope_z_and_xx = pack_pair(ih * k.y, -h * (k.x * chop.x));
    let zz_and_xz = pack_pair(-h * (k.y * chop.y), -h * (k.y * chop.x));
    coefficients[index] = Coefficients(
        vec4f(height_and_x.x, z_and_slope_x.x, slope_z_and_xx.x, zz_and_xz.x),
        vec4f(height_and_x.y, z_and_slope_x.y, slope_z_and_xx.y, zz_and_xz.y),
    );
}

fn digit_reverse_mixed(index: u32, n: u32) -> u32 {
    var x = index;
    var rem = n;
    var out = 0u;
    while rem >= 4u {
        out = (out << 2u) | (x & 3u);
        x >>= 2u;
        rem >>= 2u;
    }
    if rem == 2u {
        out = (out << 1u) | (x & 1u);
    }
    return out;
}

fn twiddle_mul(v: Coefficients, w: vec2f) -> Coefficients {
    return Coefficients(v.re * w.x - v.im * w.y, v.re * w.y + v.im * w.x);
}

fn inverse_line(lane: u32, start: u32, stride: u32) {
    let n = ocean.resolution;
    for (var i = lane; i < n; i += LANES) {
        let reversed = digit_reverse_mixed(i, n);
        line[i] = coefficients[start + reversed * stride];
    }
    var m = 1u;
    while m * 4u <= n {
        workgroupBarrier();
        let width = m * 4u;
        for (var i = lane; i < n / 4u; i += LANES) {
            let j = i % m;
            let base = (i / m) * width + j;
            let phase = TAU * f32(j) / f32(width);
            let w1 = vec2f(cos(phase), sin(phase));
            let w2 = vec2f(cos(2.0 * phase), sin(2.0 * phase));
            let w3 = vec2f(cos(3.0 * phase), sin(3.0 * phase));
            let x0 = line[base];
            let x1 = twiddle_mul(line[base + m], w1);
            let x2 = twiddle_mul(line[base + 2u * m], w2);
            let x3 = twiddle_mul(line[base + 3u * m], w3);
            let t0 = Coefficients(x0.re + x2.re, x0.im + x2.im);
            let t1 = Coefficients(x0.re - x2.re, x0.im - x2.im);
            let t2 = Coefficients(x1.re + x3.re, x1.im + x3.im);
            let t3 = Coefficients(x1.re - x3.re, x1.im - x3.im);
            line[base] = Coefficients(t0.re + t2.re, t0.im + t2.im);
            line[base + m] = Coefficients(t1.re - t3.im, t1.im + t3.re);
            line[base + 2u * m] = Coefficients(t0.re - t2.re, t0.im - t2.im);
            line[base + 3u * m] = Coefficients(t1.re + t3.im, t1.im - t3.re);
        }
        m = width;
    }
    if m < n {
        workgroupBarrier();
        for (var i = lane; i < n / 2u; i += LANES) {
            let phase = TAU * f32(i) / f32(n);
            let a = line[i];
            let b = twiddle_mul(line[i + m], vec2f(cos(phase), sin(phase)));
            line[i] = Coefficients(a.re + b.re, a.im + b.im);
            line[i + m] = Coefficients(a.re - b.re, a.im - b.im);
        }
    }
    workgroupBarrier();
    let normalization = 1.0 / f32(n);
    for (var i = lane; i < n; i += LANES) {
        let value = line[i];
        coefficients[start + i * stride] = Coefficients(value.re * normalization, value.im * normalization);
    }
}

@compute @workgroup_size(64)
fn ifft_rows(@builtin(local_invocation_index) lane: u32, @builtin(workgroup_id) group: vec3u) {
    inverse_line(lane, index_of(vec2u(0u, group.x), group.z), 1u);
}

@compute @workgroup_size(64)
fn ifft_cols(@builtin(local_invocation_index) lane: u32, @builtin(workgroup_id) group: vec3u) {
    inverse_line(lane, index_of(vec2u(group.x, 0u), group.z), ocean.resolution);
}

@compute @workgroup_size(8, 8)
fn pack_ocean_maps(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= vec2u(ocean.resolution)) {
        return;
    }
    let value = coefficients[index_of(id.xy, id.z)];
    let displacement = vec3f(value.im.x, value.re.x, value.re.y);
    let slope = vec2f(value.im.y, value.re.z);
    let xx = 1.0 + value.im.z;
    let zz = 1.0 + value.re.w;
    let xz = value.im.w;
    let lambda_min = 0.5 * (xx + zz - length(vec2f(xx - zz, 2.0 * xz)));
    let foam = crest_coverage(lambda_min, ocean.foam_threshold);
    let cross_n = cross(vec3f(xz, slope.y, zz), vec3f(xx, slope.x, xz));
    let denom = max(abs(cross_n.y), 0.22 * length(cross_n));
    let s = clamp(
        cross_n.xz / max(denom, 1e-4) * select(1.0, -1.0, cross_n.y < 0.0),
        vec2f(-8.0),
        vec2f(8.0),
    );
    let s2 = dot(s, s);
    textureStore(displacement_map, id.xy, id.z,
        vec4f(clamp(displacement, vec3f(-ocean.displacement_limit), vec3f(ocean.displacement_limit)), foam));
    textureStore(normal_map, id.xy, id.z,
        vec4f(s.x, s.y, s2, clamp(lambda_min, -65504.0, 65504.0)));
}

@group(0) @binding(12) var mip_source: texture_2d_array<f32>;
@group(0) @binding(13) var mip_dest: texture_storage_2d_array<rgba16float, write>;

@compute @workgroup_size(8, 8)
fn downsample_ocean_normal(@builtin(global_invocation_id) id: vec3u) {
    let dst_size = textureDimensions(mip_dest);
    if any(id.xy >= dst_size) {
        return;
    }
    let src_size = vec2i(textureDimensions(mip_source));
    let base = vec2i(id.xy) * 2;
    let last = src_size - vec2i(1);
    let layer = i32(id.z);
    let avg = 0.25 * (
        textureLoad(mip_source, min(base, last), layer, 0) +
        textureLoad(mip_source, min(base + vec2i(1, 0), last), layer, 0) +
        textureLoad(mip_source, min(base + vec2i(0, 1), last), layer, 0) +
        textureLoad(mip_source, min(base + vec2i(1, 1), last), layer, 0)
    );
    textureStore(mip_dest, id.xy, id.z, avg);
}

struct FoamUniform {
    relative_from_local: mat4x4f,
    up: vec4f, // World-space surface normal and Jacobian threshold.
    region: vec4f, // Local origin and inverse extent.
    previous_region: vec4f,
    patch_inv: vec4f, // Inverse ocean patch sizes and decay rate.
    band_phase: array<vec4f, 3>,
    drift_time: vec4f, // Local drift, temporal delta and wake clock.
    layers: vec4u, // Current layer, previous layer + 1, FFT enabled and interactor count.
}

@group(0) @binding(5) var<uniform> trail: FoamUniform;
@group(0) @binding(6) var previous_foam: texture_2d_array<f32>;
@group(0) @binding(7) var current_foam: texture_storage_2d_array<rgba16float, write>;
@group(0) @binding(8) var trail_displacement: texture_2d_array<f32>;
@group(0) @binding(9) var trail_normal: texture_2d_array<f32>;
@group(0) @binding(10) var trail_sampler: sampler;
@group(0) @binding(11) var<storage, read> trail_interactors: array<WakeInteractor>;

@compute @workgroup_size(8, 8)
fn update_foam(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(current_foam);
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let xz = trail.region.xy + uv / trail.region.zw;
    let relative = (trail.relative_from_local * vec4f(xz.x, 0.0, xz.y, 1.0)).xyz;
    var drift = trail.drift_time.xy;
    var crest = 0.0;
    let fft_enabled = (trail.layers.z & 1u) != 0u;
    let keep_prev_crest = (trail.layers.z & 2u) != 0u;
    if fft_enabled {
        let resolution = f32(textureDimensions(trail_normal).x);
        let footprint = max(1.0 / trail.region.z, 1.0 / trail.region.w) / f32(size.x);
        var jacobian = 1.0;
        for (var cascade = 0u; cascade < 3u; cascade += 1u) {
            let weight = cascade_weight(trail.patch_inv.xyz, resolution, cascade, 0.0, footprint);
            let sample_uv = ocean_uv(xz, trail.patch_inv[cascade], resolution, trail.band_phase[cascade].xy);
            jacobian += (textureSampleLevel(trail_normal, trail_sampler, sample_uv, cascade, 0.0).w - 1.0) * weight;
        }
        let orbit = textureSampleLevel(trail_displacement, trail_sampler,
            ocean_uv(xz, trail.patch_inv.x, resolution, trail.band_phase[0].xy), 0, 0.0).xz;
        drift += clamp(orbit * 0.4, vec2f(-2.0), vec2f(2.0));
        crest = crest_coverage(jacobian, trail.up.w);
    }
    var wake = 0.0;
    for (var i = 0u; i < trail.layers.w; i += 1u) {
        wake = max(wake, kelvin_wake(trail_interactors[i], relative, trail.up.xyz, trail.drift_time.w).foam);
    }
    let delta = trail.drift_time.z;
    let prev_had_fft_crests = trail.band_phase[2].z > 0.5;
    var prev_cap = 0.0;
    var prev_offset = vec2f(0.0);
    var prev_air = 0.0;
    if trail.layers.y != 0u {
        let previous_xz = (xz - drift * delta - trail.previous_region.xy) * trail.previous_region.zw;
        if all(previous_xz >= vec2f(0.0)) && all(previous_xz <= vec2f(1.0)) {
            let prev = textureSampleLevel(previous_foam, trail_sampler, previous_xz, trail.layers.y - 1u, 0.0);
            // Keep history across FFT<->FFT, Gerstner->FFT (pure wake), Gerstner->Gerstner,
            // and FFT(no crests)->Gerstner. Drop stale FFT crests when switching FFT->Gerstner.
            if fft_enabled || !prev_had_fft_crests {
                prev_cap = prev.r;
                prev_offset = prev.gb;
                prev_air = prev.a;
            }
        }
    }
    // Scale FFT crest source by foam_strength at write time so wakes stay independent of
    // ocean whitecap toggles and interactor count changes never pop unrelated foam.
    let scaled_crest = crest * trail.band_phase[0].z;
    let cap_source = max(scaled_crest * 3.5, wake * 5.0);
    let air_source = max(scaled_crest * 2.4, wake * 4.2);
    // Use CPU-accumulated FP16-safe decay steps (band_phase[1].zw) to avoid ULP stalling.
    let cap_src_step = cap_source * delta;
    let air_src_step = air_source * delta;
    let cap_dec_step = trail.band_phase[1].z;
    let air_dec_step = trail.band_phase[1].w;
    let cap_total = cap_src_step + cap_dec_step;
    let air_total = air_src_step + air_dec_step;
    let cap_eq = cap_src_step / max(cap_total, 1e-6);
    let air_eq = air_src_step / max(air_total, 1e-6);
    let fresh_cap = mix(cap_eq, prev_cap, exp(-cap_total));
    let submerged_air = max(
        mix(air_eq, prev_air, exp(-air_total)),
        fresh_cap * 0.55,
    );
    var offset = clamp(prev_offset + drift * delta, vec2f(-8.0), vec2f(8.0));
    offset *= exp(-cap_src_step * 0.5);
    if max(fresh_cap, submerged_air) <= 1e-4 {
        offset = vec2f(0.0);
    }
    textureStore(current_foam, id.xy, trail.layers.x, vec4f(fresh_cap, offset.x, offset.y, submerged_air));
}
