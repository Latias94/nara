@group(0) @binding(3) var reflectance_samples: texture_multisampled_2d<f32>;
@group(0) @binding(4) var depth_samples: texture_depth_multisampled_2d;

fn closest_reflectance(pixel: vec2i) -> f32 {
    var closest = 0.0;
    var sample = 0;
    for (var i = 0; i < 4; i++) {
        let z = textureLoad(depth_samples, pixel, i);
        if z > closest {
            closest = z;
            sample = i;
        }
    }
    return max(textureLoad(reflectance_samples, pixel, sample).a, 1.0);
}
