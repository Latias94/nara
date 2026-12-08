import package::core::math::{PI, unit};

struct OceanUniform {
    resolution: u32,
    seed: u32,
    patch_size: f32,
    wind_speed: f32,
    wind_direction: vec2f,
    seconds: f32,
    choppiness: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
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
@group(0) @binding(3) var displacement_map: texture_storage_2d<rgba16float, write>;
@group(0) @binding(4) var normal_map: texture_storage_2d<rgba16float, write>;

const GRAVITY: f32 = 9.81;
const TAU: f32 = 2.0 * PI;
const LANES: u32 = 64u;
// One in-place line with 256 entries at 32 bytes each fits in 8 KiB of workgroup memory.
var<workgroup> line: array<Coefficients, 256>;

fn hash(value: u32) -> u32 {
    var h = value ^ (value >> 16u);
    h = (h * 0x7feb352du) ^ ((h * 0x7feb352du) >> 15u);
    h *= 0x846ca68bu;
    return h ^ (h >> 16u);
}

fn random_open(value: u32) -> f32 {
    return (f32(hash(value) >> 9u) + 0.5) / 8388608.0;
}

fn wave_vector(point: vec2u) -> vec2f {
    let n = ocean.resolution;
    let signed = vec2i(point) - vec2i(select(vec2u(0u), vec2u(n), point >= vec2u(n / 2u)));
    return vec2f(signed) * (TAU / ocean.patch_size);
}

fn index_of(point: vec2u) -> u32 {
    return point.y * ocean.resolution + point.x;
}

@compute @workgroup_size(8, 8)
fn init_h0(@builtin(global_invocation_id) id: vec3u) {
    let n = ocean.resolution;
    let point = id.xy;
    if any(point >= vec2u(n)) {
        return;
    }
    let index = index_of(point);
    let k = wave_vector(point);
    let k2 = dot(k, k);
    // DC and the self-aliased Nyquist axes carry no energy. Odd derivatives then preserve
    // the same conjugate symmetry as the height spectrum on the discrete grid.
    if k2 == 0.0 || any(point == vec2u(n / 2u)) || ocean.wind_speed == 0.0 {
        initial[index] = vec4f(0.0);
        return;
    }
    let magnitude = sqrt(k2);
    let wind_length = ocean.wind_speed * ocean.wind_speed / GRAVITY;
    let alignment = dot(k / magnitude, ocean.wind_direction);
    let directional = alignment * alignment * mix(0.18, 1.0, smoothstep(-0.2, 0.8, alignment));
    let long_wave = exp(-1.0 / max(k2 * wind_length * wind_length, 1e-12));
    let short_wave = exp(-k2 * 0.16 * 0.16);
    let phillips = 0.0075 * directional * long_wave * short_wave / (k2 * k2);
    let seed = index ^ hash(ocean.seed);
    let phase = TAU * random_open(seed ^ 0x68bc21ebu);
    let gaussian = sqrt(-2.0 * log(random_open(seed ^ 0x02e5be93u))) * vec2f(cos(phase), sin(phase));
    // Integrate over one frequency cell. N² converts Fourier-series amplitudes to the
    // DFT convention used by the normalized two-dimensional inverse transform.
    let amplitude = sqrt(0.5 * phillips) * (TAU / ocean.patch_size) * f32(n * n);
    initial[index] = vec4f(gaussian * amplitude, sqrt(GRAVITY * magnitude), 0.0);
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
    let index = index_of(point);
    let opposite = (vec2u(n) - point) % vec2u(n);
    let h0 = initial[index];
    let h0_opposite = initial[index_of(opposite)];
    let phase = -h0.z * ocean.seconds;
    let rotation = vec2f(cos(phase), sin(phase));
    // Pair counter-propagating terms so H(-k, t) is the conjugate of H(k, t).
    let h = (complex_product(h0.xy, rotation) +
        complex_product(h0_opposite.xy, rotation) * vec2f(1.0, -1.0)) * ocean.amplitude_scale;
    let ih = vec2f(-h.y, h.x);
    let k = wave_vector(point);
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
    inverse_line(lane, group.x * ocean.resolution, 1u);
}

@compute @workgroup_size(64)
fn ifft_cols(@builtin(local_invocation_index) lane: u32, @builtin(workgroup_id) group: vec3u) {
    inverse_line(lane, group.x, ocean.resolution);
}

@compute @workgroup_size(8, 8)
fn pack_ocean_maps(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= vec2u(ocean.resolution)) {
        return;
    }
    let value = coefficients[index_of(id.xy)];
    let displacement = vec3f(value.im.x, value.re.x, value.re.y);
    let slope = vec2f(value.im.y, value.re.z);
    let xx = 1.0 + value.im.z;
    let zz = 1.0 + value.re.w;
    let xz = value.im.w;
    let jacobian = xx * zz - xz * xz;
    let foam = 1.0 - smoothstep(ocean.foam_threshold - 0.25, ocean.foam_threshold, jacobian);
    let normal = unit(cross(vec3f(xz, slope.y, zz), vec3f(xx, slope.x, xz)), vec3f(0.0, 1.0, 0.0));
    textureStore(displacement_map, id.xy, vec4f(clamp(displacement, vec3f(-65504.0), vec3f(65504.0)), foam));
    textureStore(normal_map, id.xy, vec4f(select(-normal, normal, normal.y >= 0.0), min(length(slope), 65504.0)));
}
