import package::post::composite::{BloomHistory, settings, highlight_quad, karis_average, karis_weight, history_at, exposure_or_velocity};

// Bloom is already in display pixels. Only the lookup of stable velocity uses the raster jitter.
@fragment
fn fs_temporal_bloom(@builtin(position) position: vec4f) -> BloomHistory {
    let size = settings.view_rect.zw;
    let local = min(position.xy * 2.0, size - 0.5);
    let samples = highlight_quad(vec2i(position.xy) * 2);
    var color = karis_average(samples);
    if settings.bloom_history != 0u {
        var valid = true;
        var previous = local + settings.jitter_delta;
        if settings.bloom_velocity != 0u {
            let bounds = settings.physical_rect;
            let raster = bounds.xy + local / size * bounds.zw + settings.velocity_offset;
            let tap = clamp(vec2i(floor(raster)), vec2i(bounds.xy), vec2i(bounds.xy + bounds.zw) - 1);
            let motion = textureLoad(exposure_or_velocity, tap, 0);
            valid = motion.w != 0.0;
            previous -= motion.xy * size;
        }
        if valid && all(previous >= vec2f(0.0)) && all(previous < size) {
            let low = min(min(samples[0], samples[1]), min(samples[2], samples[3]));
            let high = max(max(samples[0], samples[1]), max(samples[2], samples[3]));
            let bounded = clamp(history_at(previous), low, high);
            let weight = karis_weight(bounded) / (karis_weight(bounded) + karis_weight(color));
            color = mix(color, bounded, min(weight, 0.75));
        }
    }
    let filtered = vec4f(color, 0.0);
    return BloomHistory(filtered, filtered);
}
