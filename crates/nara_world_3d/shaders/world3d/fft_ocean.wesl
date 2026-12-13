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
    // The radial bands are disjoint. DC and self-aliased Nyquist axes also stay empty.
    if magnitude == 0.0 || magnitude < band.y || magnitude >= band.z || ocean.wind_speed == 0.0 {
        initial[index] = vec4f(0.0);
        return;
    }
    let omega = sqrt(GRAVITY * magnitude + SURFACE_TENSION * magnitude * magnitude * magnitude);
    let wind = max(ocean.wind_speed, 0.05);
    // Use a common sea state across all bands. Finite fetch keeps the peak resolved on the swell grid.
    let peak = max(0.877 * GRAVITY / wind, sqrt(1.5 * GRAVITY * TAU / ocean.bands[0].x));
    let alpha = 0.076 * pow(peak * wind / (22.0 * GRAVITY), 0.66);
    let ratio = omega / peak;
    let sigma = select(0.07, 0.09, ratio > 1.0);
    let peak_offset = (ratio - 1.0) / sigma;
    let peak_shape = exp(-0.5 * peak_offset * peak_offset);
    let jonswap = alpha * GRAVITY * GRAVITY * pow(omega, -5.0) *
        exp(-1.25 * pow(ratio, -4.0)) * pow(3.3, peak_shape);
    let direction = directional_spreading(ratio, dot(k / magnitude, ocean.wind_direction));
    let domega_dk = (GRAVITY + 3.0 * SURFACE_TENSION * magnitude * magnitude) / (2.0 * omega);
    let density = jonswap * direction * domega_dk / magnitude;
    let seed = (index % (n * n)) ^ hash(ocean.seed ^ (id.z * 0x9e3779b9u));
    let phase = TAU * random_open(seed ^ 0x68bc21ebu);
    let gaussian = sqrt(-2.0 * log(random_open(seed ^ 0x02e5be93u))) * vec2f(cos(phase), sin(phase));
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
    let phase = -h0.z * ocean.seconds;
    let rotation = vec2f(cos(phase), sin(phase));
    // Pair counter-propagating terms so H(-k, t) is the conjugate of H(k, t).
    let h = (complex_product(h0.xy, rotation) +
        complex_product(h0_opposite.xy, rotation) * vec2f(1.0, -1.0)) * ocean.amplitude_scale;
    let ih = vec2f(-h.y, h.x);
    let k = wave_vector(point, TAU / ocean.bands[id.z].x);
    let chop = k * (ocean.choppiness / max(length(k), 1e-6));
    let height_and_x = pack_pair(h, ih * chop.x);
    let z_and_slope_x = pack_pair(ih * chop.y, ih * k.x);
    let slope_z_and_xx = pack_pair(ih * k.y, -h * (k.x * chop.x));
    let zz_and_xz = pack_pair(-h * (k.y * chop.y), -h * (k.y * chop.x));
    coefficients[index] = Coefficients(
        vec4f(height_and_x.x, z_and_slope_x.x, slope_z_and_xx.x, zz_and_xz.x),
        vec4f(height_and_x.y, z_and_slope_x.y, slope_z_and_xx.y, zz_and_xz.y),
    );
}

fn inverse_line(lane: u32, start: u32, stride: u32) {
    let n = ocean.resolution;
    let shift = 32u - countTrailingZeros(n);
    for (var i = lane; i < n; i += LANES) {
        let reversed = reverseBits(i) >> shift;
        line[i] = coefficients[start + reversed * stride];
    }
    for (var width = 2u; width <= n; width *= 2u) {
        workgroupBarrier();
        let half_width = width / 2u;
        for (var i = lane; i < n / 2u; i += LANES) {
            let j = i % half_width;
            let even_index = (i / half_width) * width + j;
            let odd_index = even_index + half_width;
            let a = line[even_index];
            let b = line[odd_index];
            let phase = TAU * f32(j) / f32(width);
            let c = cos(phase);
            let s = sin(phase);
            let re = b.re * c - b.im * s;
            let im = b.re * s + b.im * c;
            line[even_index] = Coefficients(a.re + re, a.im + im);
            line[odd_index] = Coefficients(a.re - re, a.im - im);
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
    let jacobian = xx * zz - xz * xz;
    let foam = crest_coverage(jacobian, ocean.foam_threshold);
    let normal = unit(cross(vec3f(xz, slope.y, zz), vec3f(xx, slope.x, xz)), vec3f(0.0, 1.0, 0.0));
    textureStore(displacement_map, id.xy, id.z,
        vec4f(clamp(displacement, vec3f(-ocean.displacement_limit), vec3f(ocean.displacement_limit)), foam));
    textureStore(normal_map, id.xy, id.z,
        vec4f(select(-normal, normal, normal.y >= 0.0), clamp(jacobian, -65504.0, 65504.0)));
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
    var foam = vec2f(0.0);
    if trail.layers.y != 0u {
        let previous_xz = (xz - drift * delta - trail.previous_region.xy) * trail.previous_region.zw;
        if all(previous_xz >= vec2f(0.0)) && all(previous_xz <= vec2f(1.0)) {
            foam = textureSampleLevel(previous_foam, trail_sampler, previous_xz, trail.layers.y - 1u, 0.0).rg;
            if !keep_prev_crest {
                foam.x = 0.0;
            }
        }
    }
    // Integrate dF/dt = source * (1 - F) - decay * F, with a constant source over the step.
    let source = vec2f(crest * 3.5, wake * 5.0);
    let rate = source + trail.patch_inv.w;
    let equilibrium = source / max(rate, vec2f(1e-5));
    foam = mix(equilibrium, foam, exp(-rate * delta));
    textureStore(current_foam, id.xy, trail.layers.x, vec4f(foam, 0.0, 0.0));
}
