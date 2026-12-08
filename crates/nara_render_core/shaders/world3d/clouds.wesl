import package::pbr::fog_profile::{ViewFog, fog_path};
import package::core::math::PI;
import package::post::fullscreen::fullscreen_position;

// Cloud and shaft passes map their local image rectangle to the same reverse-Z depth snapshot.
public struct VolumeView {
    clip_to_world: mat4x4f,
    viewport: vec4f,
    scene_bounds: vec4f,
    image_size: vec4u,
    eye: vec4f,
    forward: vec4f,
    fog: ViewFog,
}

public struct VolumeRay {
    origin: vec3f,
    direction: vec3f,
    near_w: f32,
    far_w: f32,
    far_length: f32,
}

public fn volume_texel(view: VolumeView, full_size: vec2u, uv: vec2f) -> vec2i {
    let extent = vec2f(full_size);
    let sample_uv = (view.viewport.xy + uv * view.viewport.zw) / extent;
    return vec2i(clamp(sample_uv, view.scene_bounds.xy, view.scene_bounds.zw) * extent);
}

public fn volume_ray(view: VolumeView, texel: vec2i) -> VolumeRay {
    let uv = (vec2f(texel) + 0.5 - view.viewport.xy) / view.viewport.zw;
    let clip = uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let near = view.clip_to_world * vec4f(clip, 1.0, 1.0);
    let far = view.clip_to_world * vec4f(clip, 0.0, 1.0);
    let origin = near.xyz / near.w;
    let delta = far.xyz - origin * far.w;
    let scale = length(delta);
    return VolumeRay(origin, delta / scale, near.w, far.w, scale);
}

public fn volume_fog_transmission(view: VolumeView, point: vec3f) -> f32 {
    return fog_path(point, view.fog, view.eye, view.forward.xyz).w * view.fog.near_center.w;
}

public fn volume_end(ray: VolumeRay, depth: f32, distance_cap: f32) -> f32 {
    // Homogeneous interpolation also handles an infinite far plane (far_w == 0).
    let w = mix(ray.far_w, ray.near_w, depth);
    if w <= 0.0 {
        return distance_cap;
    }
    return min((1.0 - depth) * ray.far_length / w, distance_cap);
}

public fn interleaved_gradient_noise(pixel: vec2i) -> f32 {
    return fract(52.9829189 * fract(dot(vec2f(pixel), vec2f(0.06711056, 0.00583715))));
}

public fn henyey_greenstein(cos_theta: f32, g: f32) -> f32 {
    let factor = max(1.0 + g * g - 2.0 * g * clamp(cos_theta, -1.0, 1.0), 0.001);
    return (1.0 - g * g) / (4.0 * PI * factor * sqrt(factor));
}

public fn upsample_volume(
    view: VolumeView,
    volume: texture_2d<f32>,
    depth_image: texture_depth_2d,
    ray: VolumeRay,
    pixel: vec2f,
    limit: f32,
    distance_cap: f32,
) -> vec4f {
    let uv = (pixel - view.viewport.xy) / view.viewport.zw;
    let size = view.image_size.xy;
    let p = uv * vec2f(size) - 0.5;
    let first = vec2i(floor(p));
    let f = fract(p);
    let taps = array(vec2i(0, 0), vec2i(1, 0), vec2i(0, 1), vec2i(1, 1));
    let weights = array((1.0 - f.x) * (1.0 - f.y), f.x * (1.0 - f.y), (1.0 - f.x) * f.y, f.x * f.y);
    let tolerance = max(0.35, limit * 0.08);
    var result = vec4f(0.0);
    var total = 0.0;
    var best_sample = vec4f(0.0);
    var best_limit = limit;
    var best_diff = 1.0e20;
    for (var i = 0u; i < 4u; i += 1u) {
        let coord = clamp(first + taps[i], vec2i(0), vec2i(size) - 1);
        let sample_uv = (vec2f(coord) + 0.5) / vec2f(size);
        let texel = volume_texel(view, textureDimensions(depth_image), sample_uv);
        let tap_ray = volume_ray(view, texel);
        let tap_limit = volume_end(tap_ray, textureLoad(depth_image, texel, 0), distance_cap);
        let sample_val = textureLoad(volume, coord, 0);
        let diff = abs(tap_limit - limit);
        if diff < best_diff {
            best_diff = diff;
            best_sample = sample_val;
            best_limit = tap_limit;
        }
        // Reject taps integrating significantly past the current pixel's foreground occluder.
        let behind_reject = select(1.0, 0.0, tap_limit > limit + tolerance);
        let weight = weights[i] * behind_reject * (1.0 - smoothstep(0.0, tolerance, diff));
        result += sample_val * weight;
        total += weight;
    }
    if total > 1e-4 {
        return result / total;
    }
    // Depth discontinuity fallback: preserve foreground scattering proportional to unoccluded depth.
    let scale = clamp(limit / max(best_limit, 1e-3), 0.0, 1.0);
    return best_sample * scale;
}

struct CloudUniform {
    view: VolumeView,
    sun_direction: vec4f,
    sun_radiance: vec4f,
    ambient: vec4f,
    layer: vec4f, // Base, thickness, coverage, density.
    noise: vec4f, // Wrapped wind offset (XZ), frequency, erosion.
    scattering: vec4f, // Forward lobe, silver lining, distance cap.
    steps: vec4u,
}

@group(0) @binding(0) var<uniform> clouds: CloudUniform;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var cloud_color: texture_2d<f32>;
@group(0) @binding(3) var cloud_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(4) var noise_shape: texture_3d<f32>;
@group(0) @binding(5) var noise_sampler: sampler;

fn cloud_range(ray: VolumeRay, limit: f32) -> vec2f {
    let bottom = clouds.layer.x;
    let top = bottom + clouds.layer.y;
    if abs(ray.direction.y) < 1e-5 {
        return vec2f(0.0, select(0.0, limit, ray.origin.y >= bottom && ray.origin.y <= top));
    }
    let a = (bottom - ray.origin.y) / ray.direction.y;
    let b = (top - ray.origin.y) / ray.direction.y;
    return vec2f(max(min(a, b), 0.0), min(max(a, b), limit));
}

fn cloud_density(point: vec3f) -> f32 {
    let height = (point.y - clouds.layer.x) / clouds.layer.y;
    let profile = smoothstep(0.0, 0.19, height) * (1.0 - smoothstep(0.53, 1.0, height));
    if profile <= 0.0 {
        return 0.0;
    }
    let uvw = point * clouds.noise.z - vec3f(clouds.noise.x, 0.0, clouds.noise.y);
    let detail = textureSampleLevel(noise_shape, noise_sampler, uvw, 0.0);
    let threshold = mix(0.83, 0.27, clouds.layer.z);
    let shape = smoothstep(threshold, threshold + 0.27, detail.r);
    let edge = dot(1.0 - detail.gba, vec3f(0.35, 0.40, 0.25));
    let erosion = clouds.noise.w * edge * (1.0 - shape);
    return clouds.layer.w * profile * clamp(shape - erosion, 0.0, 1.0);
}

fn light_transmission(point: vec3f, direction: vec3f) -> f32 {
    let ceiling = clouds.layer.x + clouds.layer.y;
    let distance = min(max(ceiling - point.y, 0.0) / max(direction.y, 0.02), clouds.layer.y * 2.5);
    let step_length = distance / f32(clouds.steps.y);
    var optical_depth = 0.0;
    for (var i = 0u; i < clouds.steps.y; i += 1u) {
        optical_depth += cloud_density(point + direction * ((f32(i) + 0.5) * step_length)) * step_length;
    }
    let beer = exp(-optical_depth);
    let powder = 1.0 - exp(-2.0 * optical_depth);
    return beer + 0.45 * exp(-0.35 * optical_depth) * powder;
}

@compute @workgroup_size(8, 8)
fn raymarch(@builtin(global_invocation_id) id: vec3u) {
    let size = clouds.view.image_size.xy;
    if any(id.xy >= size) {
        return;
    }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let texel = volume_texel(clouds.view, textureDimensions(opaque_depth), uv);
    let ray = volume_ray(clouds.view, texel);
    let limit = volume_end(ray, textureLoad(opaque_depth, texel, 0), clouds.scattering.z);
    let segment = cloud_range(ray, limit);
    let length = segment.y - segment.x;
    if length <= 0.0 {
        textureStore(cloud_output, id.xy, vec4f(0.0));
        return;
    }
    let step_length = length / f32(clouds.steps.x);
    let jitter = interleaved_gradient_noise(texel);
    let sun = clouds.sun_direction.xyz;
    let elevation = smoothstep(-0.08, 0.22, sun.y);
    let weather_tint = mix(vec3f(1.0, 0.53, 0.29), vec3f(0.92, 0.96, 1.0), elevation);
    let angle = clamp(dot(ray.direction, sun), -1.0, 1.0);
    let phase = mix(henyey_greenstein(angle, -0.22), henyey_greenstein(angle, clouds.scattering.x), 0.80);
    let rim = clouds.scattering.y * pow(max(angle, 0.0), 8.0);
    let sunlight = clouds.sun_radiance.rgb * weather_tint * smoothstep(-0.08, 0.06, sun.y);
    var color = vec3f(0.0);
    var transmittance = 1.0;
    for (var i = 0u; i < clouds.steps.x; i += 1u) {
        let distance = segment.x + (f32(i) + jitter) * step_length;
        let point = ray.origin + ray.direction * distance;
        let density = cloud_density(point);
        if density > 0.0 {
            let step_transmittance = exp(-density * step_length);
            var light = clouds.ambient.rgb;
            if any(sunlight > vec3f(0.0)) {
                let visibility = light_transmission(point, sun);
                light += sunlight * (4.0 * phase + rim * (1.0 - clamp(density / clouds.layer.w, 0.0, 1.0))) * visibility;
            }
            color += volume_fog_transmission(clouds.view, point) * light * (transmittance * (1.0 - step_transmittance));
            transmittance *= step_transmittance;
            if transmittance < 0.005 {
                break;
            }
        }
    }
    let horizon_fade = 1.0 - smoothstep(0.45, 0.95, segment.x / clouds.scattering.z);
    let result = vec4f(min(color, vec3f(65504.0)), 1.0 - transmittance) * horizon_fade;
    textureStore(cloud_output, id.xy, result);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let texel = vec2i(pixel.xy);
    let ray = volume_ray(clouds.view, texel);
    let limit = volume_end(ray, textureLoad(opaque_depth, texel, 0), clouds.scattering.z);
    let segment = cloud_range(ray, limit);
    if segment.y <= segment.x {
        return vec4f(0.0);
    }
    return upsample_volume(clouds.view, cloud_color, opaque_depth, ray, pixel.xy, limit, clouds.scattering.z);
}
