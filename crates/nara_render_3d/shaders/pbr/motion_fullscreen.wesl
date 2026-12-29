import package::pbr::motion_reprojection::{MotionFullscreen, background_velocity};
import package::post::fullscreen::fullscreen_position;

struct MotionFullscreenMsaa {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(linear, sample) ndc: vec2f,
};

@group(0) @binding(0) var velocity_samples: texture_multisampled_2d<f32>;
@group(0) @binding(1) var depth_samples: texture_depth_multisampled_2d;
@group(0) @binding(2) var scene_depth: texture_depth_2d;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> MotionFullscreen {
    let clip = fullscreen_position(index);
    return MotionFullscreen(vec4f(clip, 0.0, 1.0), clip);
}

@vertex
fn vs_fullscreen_msaa(@builtin(vertex_index) index: u32) -> MotionFullscreenMsaa {
    let clip = fullscreen_position(index);
    return MotionFullscreenMsaa(vec4f(clip, 0.0, 1.0), clip);
}

@fragment
fn fs_background(input: MotionFullscreen) -> @location(0) vec2f {
    return background_velocity(input.ndc, 0.0);
}

@fragment
fn fs_surface(input: MotionFullscreen) -> @location(0) vec2f {
    let depth = textureLoad(scene_depth, vec2i(input.position.xy), 0);
    return background_velocity(input.ndc, depth);
}

@fragment
fn fs_surface_msaa(input: MotionFullscreenMsaa, @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let depth = textureLoad(depth_samples, vec2i(input.position.xy), i32(sample));
    return vec4f(background_velocity(input.ndc, depth), 0.0, 0.0);
}

@fragment
fn fs_resolve(input: MotionFullscreen) -> @location(0) vec2f {
    let pixel = vec2i(input.position.xy);
    var nearest = 0;
    var depth = textureLoad(depth_samples, pixel, nearest);
    for (var sample = 1; sample < i32(textureNumSamples(depth_samples)); sample += 1) {
        let candidate = textureLoad(depth_samples, pixel, sample);
        if candidate > depth {
            nearest = sample;
            depth = candidate;
        }
    }
    return textureLoad(velocity_samples, pixel, nearest).xy;
}
