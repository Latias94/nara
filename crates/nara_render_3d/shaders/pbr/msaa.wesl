// Reverse Z selects the greatest depth, breaking ties by sample order.
fn nearest_sample(depth_samples: texture_depth_multisampled_2d, pixel: vec2i) -> i32 {
    var nearest = 0;
    var depth = textureLoad(depth_samples, pixel, nearest);
    for (var sample = 1; sample < i32(textureNumSamples(depth_samples)); sample += 1) {
        let candidate = textureLoad(depth_samples, pixel, sample);
        if candidate > depth {
            nearest = sample;
            depth = candidate;
        }
    }
    return nearest;
}
