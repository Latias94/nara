import package::gi::numeric::{finite, finite_channels};

// GPU ABI of nara_render_core::gpu::RegionUniform.
struct ImageRegionUniform { active_rect: vec4u, allocation: vec4u }

struct ScreenCamera {
    relative_to_clip: mat4x4f,
    clip_to_relative: mat4x4f,
    region: ImageRegionUniform,
    forward: vec4f,
    eye: vec4f,
}

fn on_screen(camera: ScreenCamera, pixel: vec2i) -> bool {
    let local = pixel - vec2i(camera.region.active_rect.xy);
    return all(local >= vec2i(0)) && all(local < vec2i(camera.region.active_rect.zw));
}

fn raster_position(camera: ScreenCamera, clip: vec4f) -> vec3f {
    if !all(finite_channels(clip)) || !(clip.w > 0.0 && clip.z > 0.0 && clip.z <= clip.w)
        || any(abs(clip.xy) > vec2f(clip.w)) {
        return vec3f(-1.0);
    }
    let ndc = clip.xyz / clip.w;
    let uv = ndc.xy * vec2f(0.5, -0.5) + 0.5;
    return vec3f(vec2f(camera.region.active_rect.xy) + uv * vec2f(camera.region.active_rect.zw), ndc.z);
}

fn project(camera: ScreenCamera, position: vec3f) -> vec3f {
    return raster_position(camera, camera.relative_to_clip * vec4f(position, 1.0));
}

fn unproject(camera: ScreenCamera, pixel: vec2i, depth: f32) -> vec3f {
    let local = vec2f(pixel - vec2i(camera.region.active_rect.xy)) + 0.5;
    let ndc = local / vec2f(camera.region.active_rect.zw) * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let h = camera.clip_to_relative * vec4f(ndc, depth, 1.0);
    if !(finite(h.w) && abs(h.w) > 1e-12) { return vec3f(0.0); }
    return h.xyz / h.w;
}

fn depth_at(camera: ScreenCamera, depth: texture_depth_2d, pixel: vec2i) -> f32 {
    if !on_screen(camera, pixel) {
        return 0.0;
    }
    let z = textureLoad(depth, pixel, 0);
    return select(0.0, z, finite(z) && z > 0.0 && z <= 1.0);
}

fn surface_tangent(camera: ScreenCamera, depth: texture_depth_2d, pixel: vec2i, z: f32, center: vec3f, axis: vec2i) -> vec3f {
    let before = depth_at(camera, depth, pixel - axis);
    let after = depth_at(camera, depth, pixel + axis);
    if before > 0.0 && (after <= 0.0 || abs(before - z) < abs(after - z)) {
        return center - unproject(camera, pixel - axis, before);
    }
    if after > 0.0 {
        return unproject(camera, pixel + axis, after) - center;
    }
    return vec3f(0.0);
}

fn facing_normal(camera: ScreenCamera, depth: texture_depth_2d, pixel: vec2i, z: f32, center: vec3f) -> vec3f {
    let x = surface_tangent(camera, depth, pixel, z, center, vec2i(1, 0));
    let y = surface_tangent(camera, depth, pixel, z, center, vec2i(0, 1));
    let area = cross(y, x);
    let length_squared = dot(area, area);
    if !finite(length_squared) || !(length_squared > 1e-20) {
        return vec3f(0.0);
    }
    let normal = area * inverseSqrt(length_squared);
    let toward_eye = select(-camera.forward.xyz, camera.eye.xyz - center, camera.eye.w != 0.0);
    return select(-normal, normal, dot(normal, toward_eye) >= 0.0);
}
