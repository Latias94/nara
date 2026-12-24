import package::pbr::view_lighting::hemisphere_radiance;

struct SpriteViewUniform {
    view_proj: mat4x4f,
    sky_horizon: vec4f,
    sky_zenith: vec4f,
}

@group(0) @binding(0) var<uniform> sprite_view: SpriteViewUniform;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4f {
    let pos = array<vec2f, 3>(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return sprite_view.view_proj * vec4f(pos[idx], 0.0, 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4f {
    let sky = hemisphere_radiance(sprite_view.sky_horizon.rgb, sprite_view.sky_zenith.rgb, vec3f(0.0, 1.0, 0.0));
    return vec4f(sky, 1.0);
}
