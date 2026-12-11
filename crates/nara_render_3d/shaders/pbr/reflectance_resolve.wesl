import package::post::fullscreen::fullscreen_position;

@group(0) @binding(0) var depth_samples: texture_depth_multisampled_2d;
@group(0) @binding(1) var surface_samples: texture_multisampled_2d<f32>;
@group(0) @binding(2) var f0_samples: texture_multisampled_2d<f32>;
@group(0) @binding(3) var environment_samples: texture_multisampled_2d<f32>;

struct ResolvedReflectance {
    @location(0) surface: vec4f,
    @location(1) f0: vec4f,
    @location(2) environment: vec4f,
};

@vertex fn vs_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(vertex), 0.0, 1.0);
}

fn nearest_sample(pixel: vec2i) -> i32 {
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

@fragment fn fs_main(@builtin(position) position: vec4f) -> ResolvedReflectance {
    let pixel = vec2i(position.xy);
    let nearest = nearest_sample(pixel);
    return ResolvedReflectance(textureLoad(surface_samples, pixel, nearest),
        textureLoad(f0_samples, pixel, nearest), textureLoad(environment_samples, pixel, nearest));
}

@fragment fn fs_normal(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let normal = textureLoad(surface_samples, pixel, nearest_sample(pixel));
    if normal.a == 0.0 {
        discard;
    }
    return normal;
}
