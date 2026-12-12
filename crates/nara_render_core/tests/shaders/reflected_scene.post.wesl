import nara::post::{PostProcessView, post_pixel, post_viewport_uv};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(3) var depth_image: texture_depth_2d;
@group(0) @binding(4) var normal_image: texture_2d<f32>;
@group(0) @binding(6) var<uniform> view: PostProcessView;

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = post_pixel(position);
    let uv = post_viewport_uv(view, position);
    if any(uv < vec2f(0.0)) || any(uv >= vec2f(1.0)) {
        return textureLoad(source, pixel, 0);
    }
    let depth = textureLoad(depth_image, pixel, 0);
    let normal = textureLoad(normal_image, pixel, 0);
    let world = view.inv_view_proj * vec4f(0.0, 0.0, depth, 1.0);
    return vec4f(world.z / world.w + view.camera_position.x,
        -dot(normal.xyz, view.sun_direction), view.time_seconds + 0.125 * view.projection_params.x, normal.a);
}
