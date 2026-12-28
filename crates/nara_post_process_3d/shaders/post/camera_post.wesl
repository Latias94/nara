import package::post::fullscreen::fullscreen_position;
import package::post::taa::{resolve_taa, sharpen_taa};
import package::post::motion_blur::{blur_motion, tile_motion};
import package::post::depth_of_field::{Prefilter, Layers, prefilter, gather_bokeh, composite};
import package::post::camera_inputs::{camera, scratch, scene_at, depth_at, aux_at, specular_environment_buffer};

@group(0) @binding(7) var traced_reflection: texture_2d<f32>;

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
    let texel = vec2i(position.xy);
    let scene = scene_at(texel);
    let hit = textureLoad(traced_reflection, texel - vec2i(camera.viewport.xy), 0);
    if hit.a == 0.0 { return scene; }
    let reflection = vec4f(hit.rgb, abs(hit.a));
    let surface = aux_at(texel);
    let material = textureLoad(scratch, texel, 0);
    let environment = textureLoad(specular_environment_buffer, texel, 0);
    let uv = (position.xy - camera.viewport.xy) / camera.viewport.zw;
    let pos = camera.inverse_projection * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), depth_at(texel), 1.0);
    let incident = select(vec3f(0.0, 0.0, -1.0), normalize(pos.xyz / pos.w), camera.projection[2].w != 0.0);
    let normal = normalize(surface.xyz);
    let cutoff = camera.parameters.w;
    let gloss = 1.0 - smoothstep(0.0, cutoff, surface.w);
    let no_v = clamp(dot(-incident, normal), 0.0, 1.0);
    let fresnel = material.rgb + (1.0 - material.rgb) * pow(1.0 - no_v, 5.0);
    let intensity = camera.extra.x;
    let weight = gloss * min(intensity, 1.0);
    let reflected = reflection.rgb * fresnel * (material.a * max(intensity, 1.0));
    let color = scene.rgb + (reflected - environment.rgb * reflection.a) * (weight * scene.a);
    return vec4f(clamp(color, vec3f(0.0), vec3f(65504.0)), scene.a);
}
