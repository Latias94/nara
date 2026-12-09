import package::pbr::motion_view::{nara_motion_delta, nara_motion_surface_delta, nara_motion_view};
import package::post::fullscreen::fullscreen_position;

struct MotionFullscreen {
    @builtin(position) position: vec4f,
    @location(0) ndc: vec2f,
};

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

fn background_velocity(ndc: vec2f, depth: f32) -> vec2f {
    if nara_motion_view.first_instance_and_reset.y != 0u {
        return vec2f(0.0);
    }
    let current = ndc - nara_motion_view.jitter.xy;
    if depth > 0.0 {
        let previous = nara_motion_view.surface_from_clip * vec4f(current, depth, 1.0);
        return nara_motion_surface_delta(current, previous);
    }
    let previous = nara_motion_view.sky_from_clip * vec4f(current, 0.0, 1.0);
    return nara_motion_delta(current, previous);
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
fn fs_surface_msaa(input: MotionFullscreenMsaa, @builtin(sample_index) sample: u32) -> @location(0) vec2f {
    let depth = textureLoad(depth_samples, vec2i(input.position.xy), i32(sample));
    return background_velocity(input.ndc, depth);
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
