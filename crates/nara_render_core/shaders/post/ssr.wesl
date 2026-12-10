import package::post::camera_inputs::{aux_at, camera, clamp_pixel, depth_at, interleaved_gradient_noise,
    linear_depth, scene_at, scene_sample, scratch, specular_environment_buffer};
import package::post::reflection_basis::nara_surface_reflection_basis;

fn viewport_uv(ndc: vec2f) -> vec2f {
    return ndc * vec2f(0.5, -0.5) + 0.5;
}

fn raster_pixel(uv: vec2f) -> vec2f {
    return camera.viewport.xy + uv * camera.viewport.zw;
}

struct RaySegment {
    uv_start: vec2f,
    uv_end: vec2f,
    depth_over_w: vec2f,
    inverse_w: vec2f,
};

fn gap(ray: RaySegment, t: f32) -> f32 {
    let uv = mix(ray.uv_start, ray.uv_end, t);
    let depth = depth_at(vec2i(raster_pixel(uv)));
    if depth <= 0.0 {
        return -1e8;
    }
    let ray_depth = mix(ray.depth_over_w.x, ray.depth_over_w.y, t)
        / mix(ray.inverse_w.x, ray.inverse_w.y, t);
    return ray_depth - linear_depth(depth);
}

fn reflect_scene(pixel: vec2f) -> vec4f {
    let scene = scene_at(vec2i(pixel));
    let z = depth_at(vec2i(pixel));
    let surface = aux_at(vec2i(pixel));
    let cutoff = camera.parameters.w;
    if z <= 0.0 || dot(surface.xyz, surface.xyz) < 0.5 || surface.w >= cutoff {
        return scene;
    }
    let texel = clamp_pixel(vec2i(pixel));
    let material = textureLoad(scratch, texel, 0);

    let uv = (pixel - camera.viewport.xy) / camera.viewport.zw;
    let pos = camera.inverse_projection * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), z, 1.0);
    let origin = pos.xyz / pos.w;
    let normal = normalize(surface.xyz);
    let incident = select(vec3f(0.0, 0.0, -1.0), normalize(origin), camera.projection[2].w != 0.0);
    let environment = textureLoad(specular_environment_buffer, texel, 0);
    let width = length(surface.xyz) - 1.0;
    var reflection = trace_reflection(pixel, origin, incident, normal);
    if width > 0.001 {
        let angle = environment.a;
        let spread = nara_surface_reflection_basis(normal) * vec2f(cos(angle), sin(angle)) * width;
        let left = trace_reflection(pixel, origin, incident, normalize(normal - spread));
        let right = trace_reflection(pixel, origin, incident, normalize(normal + spread));
        reflection = 0.5 * reflection + 0.25 * (left + right);
    }
    let gloss = 1.0 - smoothstep(0.0, cutoff, surface.w);
    let no_v = clamp(dot(-incident, normal), 0.0, 1.0);
    let fresnel = material.rgb + (1.0 - material.rgb) * pow(1.0 - no_v, 5.0);
    let intensity = camera.extra.x;
    let weight = gloss * min(intensity, 1.0);
    let reflected = reflection.rgb * fresnel * (material.a * max(intensity, 1.0));
    let color = scene.rgb + (reflected - environment.rgb * reflection.a) * (weight * scene.a);
    return vec4f(clamp(color, vec3f(0.0), vec3f(65504.0)), scene.a);
}

fn trace_reflection(pixel: vec2f, origin: vec3f, incident: vec3f, normal: vec3f) -> vec4f {
    let direction = reflect(incident, normal);
    let thickness = camera.parameters.y;
    let start = origin + normal * min(thickness * 0.15, 0.025);
    var travel = camera.parameters.z;
    let near = linear_depth(1.0);
    let far = linear_depth(0.0);
    if direction.z > 0.0 {
        travel = min(travel, (-near - start.z) / direction.z);
    } else if direction.z < 0.0 {
        travel = min(travel, (-far - start.z) / direction.z);
    }
    if travel <= 0.0 {
        return vec4f(0.0);
    }

    let end = start + direction * travel;
    let a = camera.projection * vec4f(start, 1.0);
    let b = camera.projection * vec4f(end, 1.0);
    let inverse_w = 1.0 / vec2f(a.w, b.w);
    let ray = RaySegment(viewport_uv(a.xy * inverse_w.x), viewport_uv(b.xy * inverse_w.y),
        -vec2f(start.z, end.z) * inverse_w, inverse_w);
    let raster_delta = (ray.uv_end - ray.uv_start) * camera.viewport.zw;
    let pixel_length = max(abs(raster_delta.x), abs(raster_delta.y));
    if pixel_length <= 2.0 {
        return vec4f(0.0);
    }
    // Shorten the screen-space interval to the view before choosing a stride.
    let uv_delta = ray.uv_end - ray.uv_start;
    let edge = select(vec2f(0.0), vec2f(1.0), uv_delta >= vec2f(0.0));
    let boundary = select(vec2f(1e8), (edge - ray.uv_start) / uv_delta, abs(uv_delta) > vec2f(1e-8));
    let limit = min(1.0, min(boundary.x, boundary.y));
    let start_t = 1.5 / pixel_length;
    let count = min(u32(camera.parameters.x), u32(ceil(max(0.0, limit - start_t) * pixel_length)));
    if count == 0u {
        return vec4f(0.0);
    }

    let stride = (limit - start_t) / f32(count);
    let noise = interleaved_gradient_noise(pixel - camera.viewport.xy);
    var before = start_t;
    var previous_gap = gap(ray, before);
    for (var step = 0u; step <= count; step++) {
        let after = min(limit, start_t + (f32(step) + noise) * stride);
        let after_gap = gap(ray, after);
        if previous_gap < 0.0 && after_gap >= 0.0 {
            var lo = before;
            var hi = after;
            for (var refine = 0u; refine < 5u; refine++) {
                let mid = 0.5 * (lo + hi);
                if gap(ray, mid) >= 0.0 {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            let separation = gap(ray, hi);
            if separation <= thickness {
                let hit_uv = mix(ray.uv_start, ray.uv_end, hi);
                let edges = min(hit_uv, 1.0 - hit_uv);
                let edge_fade = smoothstep(0.0, 0.08, min(edges.x, edges.y));
                let confidence = 1.0 - smoothstep(0.65 * thickness, thickness, separation);
                let weight = edge_fade * confidence;
                return vec4f(scene_sample(raster_pixel(hit_uv)).rgb * weight, weight);
            }
        }
        before = after;
        previous_gap = after_gap;
    }
    return vec4f(0.0);
}
