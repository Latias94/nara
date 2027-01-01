import package::post::camera_inputs::{camera, clamp_pixel, depth_at, jittered_raster_pixel, linear_depth, scene_at,
    auxiliary, scratch, specular_environment_buffer, linear_sampler};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};
import package::core::math::unit;
import package::post::finite::finite_scalar;

const GOLDEN_ANGLE: f32 = 2.39996323;
const BOKEH_TAPS: u32 = 32u;

fn focal_depth(uv: vec2f) -> f32 {
    let focus = camera.parameters.x;
    let angle = camera.tilt.x;
    if angle == 0.0 {
        return focus;
    }
    let ndc = vec2f(2.0 * uv.x - 1.0, 1.0 - 2.0 * uv.y);
    // Both reverse-Z samples are finite even for an infinite far clip plane.
    let p0 = camera.inverse_projection * vec4f(ndc, 1.0, 1.0);
    let p1 = camera.inverse_projection * vec4f(ndc, 0.5, 1.0);
    if !(finite_scalar(p0.w) && finite_scalar(p1.w) && abs(p0.w) > 1e-6 && abs(p1.w) > 1e-6) {
        return focus;
    }
    let origin = p0.xyz / p0.w;
    let dir = unit(p1.xyz / p1.w - origin, vec3f(0.0, 0.0, -1.0));
    // A positive X rotation brings the upper edge of the plane closer.
    let normal = vec3f(0.0, -sin(angle), cos(angle));
    let denom = dot(dir, normal);
    if abs(denom) > 1e-5 {
        let t = dot(vec3f(0.0, 0.0, -focus) - origin, normal) / denom;
        let hit_z = -(origin.z + t * dir.z);
        if t > 0.0 && hit_z > 1e-3 {
            return min(hit_z, 1e8);
        }
    }
    return 1e8;
}

fn coc(pixel: vec2i) -> f32 {
    let z = linear_depth(depth_at(jittered_raster_pixel(pixel, camera.extra.xy)));
    let uv = (vec2f(pixel) + 0.5 - camera.viewport.xy) / camera.viewport.zw;
    let limit = camera.parameters.z;
    let optical = camera.parameters.y * (1.0 - focal_depth(uv) / z);
    let depth_scale = select(camera.extra.w, camera.extra.z, optical < 0.0);
    var radius = optical * depth_scale;
    let weight = camera.parameters.w;
    if weight > 0.0 {
        let dy = uv.y - camera.tilt.y;
        let outside = abs(dy) - camera.tilt.z;
        let band = limit * weight * smoothstep(0.0, max(camera.tilt.w, 1.0 / camera.viewport.w), outside);
        // Blend only nonnegative scales so asymmetric settings stay continuous.
        // Interpolating opposite signs would cut a sharp stripe through the band.
        let band_scale = select(camera.extra.w, camera.extra.z, dy > 0.0);
        let magnitude = band * mix(band_scale, depth_scale, smoothstep(0.0, 0.5, abs(optical)));
        if magnitude > abs(radius) {
            let side = select(-sign(dy), sign(optical), abs(optical) >= 0.5);
            radius = side * magnitude;
        }
    }
    return clamp(select(0.0, radius, finite_scalar(radius)), -limit, limit);
}

struct Prefilter {
    @location(0) near: vec4f,
    @location(1) far: vec4f,
    @location(2) radii: vec2f,
};

struct Layers {
    @location(0) near: vec4f,
    @location(1) far: vec4f,
};

// RGB and coverage round independently in the half-float attachments.
fn bokeh_layer(value: vec4f) -> vec4f {
    let layer = sanitize_post_color(value, 0.0);
    return vec4f(min(layer.rgb, vec3f(POST_HALF_FLOAT_MAX * layer.a)), layer.a);
}

fn bokeh_radii(value: vec2f) -> vec2f {
    return min(sanitize_post_color(vec4f(value, 0.0, 1.0), 0.0).rg, vec2f(camera.parameters.z));
}

fn prefilter(cell: vec2i) -> Prefilter {
    var result: Prefilter;
    for (var i = 0; i < 4; i++) {
        let pixel = clamp_pixel(vec2i(camera.viewport.xy) + 2 * cell + vec2i(i % 2, i / 2));
        let radius = coc(pixel);
        // Split before averaging so a focused cutout contributes to neither layer.
        let sample = vec4f(scene_at(pixel).rgb, 1.0) * (0.25 * smoothstep(0.5, 1.5, abs(radius)));
        if radius < 0.0 {
            result.near += sample;
        } else {
            result.far += sample;
        }
        result.radii = max(result.radii, vec2f(-radius, radius));
    }
    return Prefilter(bokeh_layer(result.near), bokeh_layer(result.far), bokeh_radii(result.radii));
}

fn gather_bokeh(position: vec2f) -> Layers {
    let cell = vec2i(position);
    let size = vec2f(textureDimensions(auxiliary));
    let center = bokeh_radii(textureLoad(specular_environment_buffer, cell, 0).rg);
    var near = bokeh_layer(textureLoad(auxiliary, cell, 0));
    var far = bokeh_layer(textureLoad(scratch, cell, 0));
    // Far gather follows the receiver. Near scatter must also reach far receivers.
    let extent = select(camera.parameters.z, center.x, center.x > 0.5);
    for (var i = 0u; i < BOKEH_TAPS; i++) {
        let angle = f32(i) * GOLDEN_ANGLE;
        let distance = sqrt((f32(i) + 0.5) / f32(BOKEH_TAPS));
        let offset = vec2f(cos(angle), sin(angle)) * (0.5 * distance);
        let uv = (position + offset * extent) / size;
        let r = bokeh_radii(textureSampleLevel(specular_environment_buffer, linear_sampler, uv, 0.0).rg).r;
        let foreground = bokeh_layer(textureSampleLevel(auxiliary, linear_sampler, uv, 0.0));
        near += foreground * smoothstep(-1.0, 1.0, r - distance * extent);
        if center.y > 0.5 {
            let far_uv = (position + offset * center.y) / size;
            let far_r = bokeh_radii(textureSampleLevel(specular_environment_buffer, linear_sampler, far_uv, 0.0).rg).g;
            let background = bokeh_layer(textureSampleLevel(scratch, linear_sampler, far_uv, 0.0));
            far += background * smoothstep(-1.0, 1.0, far_r - distance * center.y);
        }
    }
    let norm = 1.0 / f32(BOKEH_TAPS + 1u);
    return Layers(bokeh_layer(near * norm), bokeh_layer(far * norm));
}

fn composite(position: vec2f) -> vec4f {
    let pixel = vec2i(position);
    let center = scene_at(pixel);
    let radius = coc(pixel);
    let uv = (position - camera.viewport.xy) * 0.5 / vec2f(textureDimensions(auxiliary));
    let near = bokeh_layer(textureSampleLevel(auxiliary, linear_sampler, uv, 0.0));
    let far = bokeh_layer(textureSampleLevel(scratch, linear_sampler, uv, 0.0));
    return composite_bokeh(center, radius, near, far);
}

fn composite_bokeh(center: vec4f, radius: f32, near: vec4f, far: vec4f) -> vec4f {
    // Receiver blur and foreground coverage are independent.
    let layer = far;
    var background = center.rgb;
    if layer.a > 1e-4 {
        let color = min(layer.rgb / layer.a, vec3f(POST_HALF_FLOAT_MAX));
        background = mix(background, color, smoothstep(0.5, 1.5, radius));
    }
    // A near receiver needs at least its own blur coverage. Apply the near
    // layer only once, even when both gather and receiver contribute.
    var blurred = background * (1.0 - near.a) + near.rgb;
    let receiver = smoothstep(0.5, 1.5, -radius);
    if near.a > 1e-4 && receiver > near.a {
        blurred = mix(background, min(near.rgb / near.a, vec3f(POST_HALF_FLOAT_MAX)), receiver);
    }
    return sanitize_post_color(vec4f(blurred, center.a), 0.0);
}
