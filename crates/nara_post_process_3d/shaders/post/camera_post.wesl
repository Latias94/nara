import package::post::fullscreen::fullscreen_position;
import package::post::rcas::sharpen;
import package::post::motion_blur::{blur_motion, tile_motion_h, tile_motion_v};
import package::post::depth_of_field::{Prefilter, Layers, prefilter, gather_bokeh, composite};
import package::post::camera_inputs::{camera, scratch, scene_at, depth_at, aux_at, specular_environment_buffer,
    view_incident, view_position};
import package::post::finite::finite_vector;
import package::post::sanitize::sanitize_post_color;
import package::core::math::unit;

@group(0) @binding(7) var traced_reflection: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(vertex), 0.0, 1.0);
}

@fragment
fn fs_sharpen(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return sharpen(position.xy);
}

@fragment
fn fs_motion_tiles_h(@builtin(position) position: vec4f) -> @location(0) vec2f {
    return tile_motion_h(vec2i(position.xy));
}

@fragment
fn fs_motion_tiles_v(@builtin(position) position: vec4f) -> @location(0) vec2f {
    return tile_motion_v(vec2i(position.xy));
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
    let texel = vec2i(position.xy);
    let scene = scene_at(texel);
    let raw = textureLoad(traced_reflection, texel - vec2i(camera.viewport.xy), 0);
    if !finite_vector(raw) { return scene; }
    // Negative confidence excludes rough hits from history only.
    let hit = sanitize_post_color(vec4f(raw.rgb, abs(raw.a)), 0.0);
    if !(hit.a > 0.0) { return scene; }
    let surface = aux_at(texel);
    if !finite_vector(surface) { return scene; }
    let material = saturate(sanitize_post_color(textureLoad(scratch, texel, 0), 0.0));
    let environment = sanitize_post_color(textureLoad(specular_environment_buffer, texel, 0), 0.0);
    let uv = (position.xy - camera.viewport.xy) / camera.viewport.zw;
    let incident = view_incident(view_position(uv, depth_at(texel)));
    let normal = unit(surface.xyz, vec3f(0.0, 0.0, 1.0));
    let cutoff = camera.parameters.w;
    let gloss = 1.0 - smoothstep(0.0, cutoff, surface.w);
    let no_v = clamp(dot(-incident, normal), 0.0, 1.0);
    let fresnel = material.rgb + (1.0 - material.rgb) * pow(1.0 - no_v, 5.0);
    let intensity = camera.extra.x;
    let weight = gloss * min(intensity, 1.0);
    let reflected = hit.rgb * fresnel * (material.a * max(intensity, 1.0));
    let color = scene.rgb + (reflected - environment.rgb * hit.a) * (weight * scene.a);
    return sanitize_post_color(vec4f(color, scene.a), 0.0);
}
