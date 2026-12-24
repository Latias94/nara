import package::post::camera_inputs::{camera, clamp_pixel, depth_at, jittered_raster_pixel, linear_depth, scene_at,
    auxiliary, scratch, specular_environment_buffer, linear_sampler};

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
    let origin = p0.xyz / p0.w;
    let dir = normalize(p1.xyz / p1.w - origin);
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
    var radius = camera.parameters.y * (1.0 - focal_depth(uv) / z);
    let weight = camera.parameters.w;
    if weight > 0.0 {
        let dy = uv.y - camera.tilt.y;
        let outside = abs(dy) - camera.tilt.z;
        let band = limit * weight * smoothstep(0.0, max(camera.tilt.w, 1.0 / camera.viewport.w), outside);
        // A focused surface follows the screen band. By half a pixel the depth
        // layer takes precedence, so a far backdrop cannot cancel near blur.
        let side = mix(-sign(dy), sign(radius), smoothstep(0.0, 0.5, abs(radius)));
        radius += side * max(0.0, band - abs(radius));
    }
    return clamp(radius * select(camera.extra.w, camera.extra.z, radius < 0.0), -limit, limit);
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
    return result;
}

fn gather_bokeh(position: vec2f) -> Layers {
    let cell = vec2i(position);
    let size = vec2f(textureDimensions(auxiliary));
    let center = textureLoad(specular_environment_buffer, cell, 0).rg;
    var near = textureLoad(auxiliary, cell, 0);
    var far = textureLoad(scratch, cell, 0);
    // Far gather follows the receiver. Near scatter must also reach far receivers.
    let extent = select(camera.parameters.z, center.x, center.x > 0.5);
    for (var i = 0u; i < BOKEH_TAPS; i++) {
        let angle = f32(i) * GOLDEN_ANGLE;
        let distance = sqrt((f32(i) + 0.5) / f32(BOKEH_TAPS));
        let offset = vec2f(cos(angle), sin(angle)) * (0.5 * distance);
        let uv = (position + offset * extent) / size;
        let r = textureSampleLevel(specular_environment_buffer, linear_sampler, uv, 0.0).r;
        near += textureSampleLevel(auxiliary, linear_sampler, uv, 0.0) * smoothstep(-1.0, 1.0, r - distance * extent);
        if center.y > 0.5 {
            let far_uv = (position + offset * center.y) / size;
            let far_r = textureSampleLevel(specular_environment_buffer, linear_sampler, far_uv, 0.0).g;
            far += textureSampleLevel(scratch, linear_sampler, far_uv, 0.0) * smoothstep(-1.0, 1.0, far_r - distance * center.y);
        }
    }
    let norm = 1.0 / f32(BOKEH_TAPS + 1u);
    return Layers(near * norm, far * norm);
}

fn composite(position: vec2f) -> vec4f {
    let pixel = vec2i(position);
    let center = scene_at(pixel);
    let radius = coc(pixel);
    if abs(radius) <= 0.5 {
        return center;
    }
    let uv = (position - camera.viewport.xy) * 0.5 / vec2f(textureDimensions(auxiliary));
    let near = textureSampleLevel(auxiliary, linear_sampler, uv, 0.0);
    let far = textureSampleLevel(scratch, linear_sampler, uv, 0.0);
    let layer = select(far, near, radius < 0.0);
    var color = layer.rgb / max(layer.a, 1e-5);
    if radius > 0.0 {
        color = color * (1.0 - near.a) + near.rgb;
    }
    return vec4f(mix(center.rgb, color, smoothstep(0.5, 1.5, abs(radius))), center.a);
}
