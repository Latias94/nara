import package::pbr::motion_view::{nara_motion_delta, nara_motion_surface_delta, nara_motion_view};

struct MotionFullscreen {
    @builtin(position) position: vec4f,
    @location(0) ndc: vec2f,
};

// Reproject the visible point for depth-only geometry. A later feature replay
// can supply object motion when a previous pose is available.
fn depth_velocity(ndc: vec2f, depth: f32) -> vec4f {
    let current = ndc - nara_motion_view.jitter.xy;
    let previous = nara_motion_view.surface_from_clip * vec4f(current, depth, 1.0);
    let relative = nara_motion_view.clip_to_relative * vec4f(current, depth, 1.0);
    if relative.w <= 0.0 { return vec4f(0.0); }
    return nara_motion_surface_delta(current, previous / relative.w);
}

fn background_velocity(ndc: vec2f, depth: f32) -> vec4f {
    if nara_motion_view.first_instance_and_reset.y != 0u {
        return vec4f(0.0);
    }
    if depth > 0.0 {
        return depth_velocity(ndc, depth);
    }
    let current = ndc - nara_motion_view.jitter.xy;
    let previous = nara_motion_view.sky_from_clip * vec4f(current, 0.0, 1.0);
    if previous.w <= 0.0 { return vec4f(0.0); }
    return vec4f(nara_motion_delta(current, previous), 0.0, 2.0);
}
