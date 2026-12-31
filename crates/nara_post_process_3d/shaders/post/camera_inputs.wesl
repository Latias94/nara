import package::post::finite::{finite_vector, unit_interval};
import package::post::sanitize::sanitize_post_color;
import package::core::math::unit;

struct CameraPost {
    projection: mat4x4f,
    inverse_projection: mat4x4f,
    view_to_prev_clip: mat4x4f,
    viewport: vec4f,
    bounds: vec4f,
    parameters: vec4f,
    extra: vec4f,
    tilt: vec4f,
};

@group(0) @binding(0) var<uniform> camera: CameraPost;
@group(0) @binding(1) var scene: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var depth: texture_depth_2d;
// Velocity for temporal effects, shading normal and roughness for SSR.
@group(0) @binding(4) var auxiliary: texture_2d<f32>;
// View-local color history for TAA tile velocities for motion blur, or RGB F0 and reflectance weight for SSR.
@group(0) @binding(5) var scratch: texture_2d<f32>;
// Reactive mask for TAA, or environment specular buffer for SSR.
@group(0) @binding(6) var specular_environment_buffer: texture_2d<f32>;

fn clamp_pixel(pixel: vec2i) -> vec2i {
    let edge = vec2i(camera.viewport.xy);
    return clamp(pixel, edge, edge + vec2i(camera.viewport.zw) - 1);
}

fn jittered_raster_pixel(pixel: vec2i, jitter: vec2f) -> vec2i {
    return vec2i(floor(vec2f(pixel) + vec2f(0.5) + jitter));
}

fn scene_at(pixel: vec2i) -> vec4f {
    return sanitize_post_color(textureLoad(scene, clamp_pixel(pixel), 0), 0.0);
}

fn scene_sample(pixel: vec2f) -> vec4f {
    let uv = pixel / vec2f(textureDimensions(scene));
    let color = textureSampleLevel(scene, linear_sampler, clamp(uv, camera.bounds.xy, camera.bounds.zw), 0.0);
    return sanitize_post_color(color, 0.0);
}

fn depth_at(pixel: vec2i) -> f32 {
    return unit_interval(textureLoad(depth, clamp_pixel(pixel), 0));
}

fn aux_at(pixel: vec2i) -> vec4f {
    return textureLoad(auxiliary, clamp_pixel(pixel), 0);
}

fn view_position(uv: vec2f, z: f32) -> vec3f {
    let pos = camera.inverse_projection * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), z, 1.0);
    if !finite_vector(pos) || !(pos.w > 0.0) { return vec3f(0.0); }
    return pos.xyz / pos.w;
}

fn view_incident(origin: vec3f) -> vec3f {
    let forward = vec3f(0.0, 0.0, -1.0);
    if camera.projection[2].w == 0.0 { return forward; }
    return unit(origin, forward);
}

fn reactive_at(pixel: vec2i) -> f32 {
    if camera.extra.w == 0.0 { return 0.0; }
    return unit_interval(textureLoad(specular_environment_buffer, clamp_pixel(pixel), 0).r);
}

fn reactive_footprint(raster: vec2f) -> f32 {
    // Scene sampling uses half-integer texel centers.
    let index = raster - 0.5;
    let lo = vec2i(floor(index));
    let hi = vec2i(ceil(index));
    return max(max(reactive_at(lo), reactive_at(vec2i(hi.x, lo.y))),
        max(reactive_at(vec2i(lo.x, hi.y)), reactive_at(hi)));
}

// Solve the actual reverse-Z projection for positive view-axis distance. This also
// covers orthographic and infinite-far perspective cameras.
fn linear_depth(z: f32) -> f32 {
    let p = camera.projection;
    return clamp((p[3].z - z * p[3].w) / max(p[2].z - z * p[2].w, 1e-12), 0.00001, 1e8);
}

fn luma(color: vec3f) -> f32 {
    return dot(color, vec3f(0.2126, 0.7152, 0.0722));
}

fn interleaved_gradient_noise(pixel: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(floor(pixel), vec2f(0.06711056, 0.00583715))));
}
