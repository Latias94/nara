import package::post::fullscreen::fullscreen_position;
import package::post::taa::{resolve_taa, sharpen_taa};
import package::post::motion_blur::{blur_motion, tile_motion};
import package::post::depth_of_field::{Prefilter, Layers, prefilter, gather_bokeh, composite};
import package::post::camera_inputs::{camera, scratch};

@vertex
fn vs_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(vertex), 0.0, 1.0);
}

@fragment
fn fs_taa(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return resolve_taa(position.xy);
}

@fragment
fn fs_sharpen(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return sharpen_taa(position.xy);
}

@fragment
fn fs_motion_tiles(@builtin(position) position: vec4f) -> @location(0) vec2f {
    return tile_motion(vec2i(position.xy));
}

@fragment
fn fs_motion_blur(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return blur_motion(position.xy);
}

@fragment
fn fs_dof_prefilter(@builtin(position) position: vec4f) -> Prefilter {
    return prefilter(vec2i(position.xy));
}

@fragment
fn fs_dof_gather(@builtin(position) position: vec4f) -> Layers {
    return gather_bokeh(position.xy);
}

@fragment
fn fs_depth_of_field(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return composite(position.xy);
}

@fragment
fn fs_ssr(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureLoad(scratch, vec2i(position.xy - camera.viewport.xy), 0);
}
