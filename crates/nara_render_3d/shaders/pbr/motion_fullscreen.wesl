import package::pbr::motion_view::{nara_motion_delta, nara_motion_view};
import package::post::fullscreen::fullscreen_position;

struct MotionFullscreen {
    @builtin(position) position: vec4f,
    @location(0) ndc: vec2f,
};

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> MotionFullscreen {
    let clip = fullscreen_position(index);
    return MotionFullscreen(vec4f(clip, 0.0, 1.0), clip);
}

@fragment
fn fs_background(input: MotionFullscreen) -> @location(0) vec2f {
    if nara_motion_view.first_instance_and_reset.y != 0u {
        return vec2f(0.0);
    }
    let current = input.ndc - nara_motion_view.jitter.xy;
    let previous = nara_motion_view.sky_from_clip * vec4f(current, 0.0, 1.0);
    return nara_motion_delta(current, previous);
}

@group(0) @binding(0) var velocity_samples: texture_multisampled_2d<f32>;
@group(0) @binding(1) var depth_samples: texture_depth_multisampled_2d;

@fragment
fn fs_resolve(input: MotionFullscreen) -> @location(0) vec2f {
    let pixel = vec2i(input.position.xy);
    var nearest = 0;
    var depth = textureLoad(depth_samples, pixel, nearest);
    for (var sample = 1; sample < 4; sample += 1) {
        let candidate = textureLoad(depth_samples, pixel, sample);
        if candidate > depth {
            nearest = sample;
            depth = candidate;
        }
    }
    return textureLoad(velocity_samples, pixel, nearest).xy;
}
