import package::pbr::gtao::{reconstruct_normal, view_depth};
import package::pbr::motion_reprojection::{MotionFullscreen, background_velocity};
import package::post::fullscreen::fullscreen_position;

@group(0) @binding(8) var mesh_depth: texture_depth_2d;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> MotionFullscreen {
    let clip = fullscreen_position(index);
    return MotionFullscreen(vec4f(clip, 0.0, 1.0), clip);
}

// Only replace MRT pixels occluded by a subsequent depth-writing feature.
fn changed_depth(pixel: vec2i) -> f32 {
    let depth = textureLoad(view_depth, pixel, 0);
    if depth == textureLoad(mesh_depth, pixel, 0) { discard; }
    return depth;
}

fn feature_normal(pixel: vec2i) -> vec4f {
    let normal = reconstruct_normal(pixel);
    return vec4f(normal, select(1.0, 0.0, all(normal == vec3f(0.0))));
}

struct SurfacePair {
    @location(0) normal: vec4f,
    @location(1) velocity: vec2f,
}

@fragment
fn fs_both(input: MotionFullscreen) -> SurfacePair {
    let pixel = vec2i(input.position.xy);
    let depth = changed_depth(pixel);
    return SurfacePair(feature_normal(pixel), background_velocity(input.ndc, depth));
}

@fragment
fn fs_normal(input: MotionFullscreen) -> @location(0) vec4f {
    let pixel = vec2i(input.position.xy);
    _ = changed_depth(pixel);
    return feature_normal(pixel);
}

@fragment
fn fs_velocity(input: MotionFullscreen) -> @location(0) vec2f {
    return background_velocity(input.ndc, changed_depth(vec2i(input.position.xy)));
}

