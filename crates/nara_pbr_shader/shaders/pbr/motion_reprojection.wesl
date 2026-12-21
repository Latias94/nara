import package::pbr::motion_view::{nara_motion_delta, nara_motion_surface_delta, nara_motion_view};

struct MotionFullscreen {
    @builtin(position) position: vec4f,
    @location(0) ndc: vec2f,
};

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
