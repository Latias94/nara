struct Params {
    viewport: vec4u,
    ev: vec4f,
    adaptation: vec4f,
    high_percentile: f32,
    history_valid: u32,
    low_light_threshold_ev: f32,
    low_light_bias_ev: f32,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read_write> histogram: array<atomic<u32>, 64>;
@group(0) @binding(2) var hdr: texture_2d<f32>;
@group(0) @binding(3) var previous: texture_2d<f32>;
@group(0) @binding(4) var current: texture_storage_2d<rgba32float, write>;
// Same buffer as histogram, bound only by the adaptation dispatch.
@group(0) @binding(5) var<storage, read> bins: array<u32, 64>;

const LOG_MIN = -20.0;
const BIN_WIDTH = 40.0 / 64.0;
var<workgroup> local_bins: array<atomic<u32>, 64>;

fn is_finite_f32(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7f800000u) != 0x7f800000u;
}

@compute @workgroup_size(8, 8)
fn build_histogram(
    @builtin(global_invocation_id) pixel: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    atomicStore(&local_bins[lane], 0u);
    workgroupBarrier();
    if all(pixel.xy < params.viewport.zw) {
        let rgba = textureLoad(hdr, vec2i(params.viewport.xy + pixel.xy), 0);
        if is_finite_f32(rgba.r)
            && is_finite_f32(rgba.g)
            && is_finite_f32(rgba.b)
            && is_finite_f32(rgba.a)
            && rgba.a > 0.0
        {
            let rgb = clamp(rgba.rgb / rgba.a, vec3f(0.0), vec3f(65504.0));
            let luminance = dot(rgb, vec3f(0.2126, 0.7152, 0.0722));
            // Exclude pure black / sub-threshold fade frames so they hold prior EV instead of slamming to max gain.
            if is_finite_f32(luminance) && luminance > exp2(LOG_MIN) {
                let log_luminance = log2(luminance);
                let bin = u32(clamp((log_luminance - LOG_MIN) / BIN_WIDTH, 0.0, 63.0));
                atomicAdd(&local_bins[bin], 1u);
            }
        }
    }
    workgroupBarrier();
    let count = atomicLoad(&local_bins[lane]);
    if count != 0u {
        atomicAdd(&histogram[lane], count);
    }
}

@compute @workgroup_size(1)
fn adapt_exposure() {
    var total = 0u;
    for (var i = 0u; i < 64u; i++) {
        total += bins[i];
    }
    let low = f32(total) * params.ev.w;
    let high = f32(total) * params.high_percentile;
    var cumulative = 0.0;
    var weighted = 0.0;
    var kept = 0.0;
    for (var i = 0u; i < 64u; i++) {
        let end = cumulative + f32(bins[i]);
        let count = max(0.0, min(end, high) - max(cumulative, low));
        weighted += count * (LOG_MIN + (f32(i) + 0.5) * BIN_WIDTH);
        kept += count;
        cumulative = end;
    }
    var ev = 0.0;
    if params.history_valid != 0u {
        ev = textureLoad(previous, vec2i(0), 0).g;
    }
    if kept > 0.0 {
        let metered_ev = weighted / kept - log2(0.18);
        var target_ev = clamp(metered_ev, params.ev.x, params.ev.y);
        if params.low_light_threshold_ev > params.ev.x {
            let toe = 1.0 - smoothstep(params.ev.x, params.low_light_threshold_ev, metered_ev);
            // A negative bias raises the adapted target EV and reduces the resulting gain.
            target_ev -= params.low_light_bias_ev * toe;
        }
        if params.history_valid == 0u {
            ev = target_ev;
        } else {
            let difference = target_ev - ev;
            let speed = select(params.adaptation.y, params.adaptation.x, difference > 0.0);
            ev += difference * (1.0 - exp(-speed * params.adaptation.z / max(1.0, abs(difference))));
        }
    }
    let multiplier = exp2(clamp(params.ev.z - ev, -15.0, 15.0));
    textureStore(current, vec2i(0), vec4f(multiplier, ev, 0.0, 1.0));
}

