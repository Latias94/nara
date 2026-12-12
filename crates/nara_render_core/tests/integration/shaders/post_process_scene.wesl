@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(3) var depth_image: texture_depth_2d;
@group(0) @binding(4) var normal_image: texture_2d<f32>;

struct PostProcessView {
    inv_view_proj: mat4x4f,
    projection_params: vec4f,
    camera_position: vec3f,
    time_seconds: f32,
    sun_direction: vec3f,
    viewport_rect: vec4u,
}
@group(0) @binding(6) var<uniform> view: PostProcessView;

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let viewport_uv = (position.xy - vec2f(view.viewport_rect.xy)) / vec2f(view.viewport_rect.zw);
    if any(viewport_uv < vec2f(0.0)) || any(viewport_uv >= vec2f(1.0)) {
        return textureLoad(source, pixel, 0);
    }
    let depth = textureLoad(depth_image, pixel, 0);
    let normal = textureLoad(normal_image, pixel, 0);
    let world = view.inv_view_proj * vec4f(0.0, 0.0, depth, 1.0);
    return vec4f(world.z / world.w + view.camera_position.x,
        -dot(normal.xyz, view.sun_direction), view.time_seconds + 0.125 * view.projection_params.x, normal.a);
}
