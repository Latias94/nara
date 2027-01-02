import package::post::camera_inputs::{aux_at, camera, clamp_pixel, depth_at, interleaved_gradient_noise,
    linear_depth, scene_sample, specular_environment_buffer, view_incident, view_position};
import package::post::finite::{finite_scalar, finite_vector};
import package::post::sanitize::sanitize_post_color;
import package::core::math::unit;
import package::core::region::{region_clamp_texel, region_is_in_bounds, region_uv_from_display_uv};
import package::pbr::reflection_basis::nara_surface_reflection_basis;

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

@group(0) @binding(7) var reflection_history: texture_2d<f32>;
@group(0) @binding(8) var reflection_current: texture_storage_2d<rgba16float, write>;
@group(0) @binding(9) var hiz_depth: texture_2d<f32>;

var<workgroup> has_reflector: atomic<u32>;

struct ReflectionHit {
    color: vec4f,
    position: vec3f,
};

fn eligible(z: f32, surface: vec4f) -> bool {
    return z > 0.0 && finite_vector(surface) && dot(surface.xyz, surface.xyz) >= 0.5
        && surface.w >= 0.0 && surface.w < camera.parameters.w;
}

// Reject rough hits before filtering. Mixing negative confidence across a
// material boundary would otherwise tint a neighboring glossy history sample.
fn glossy_at(pixel: vec2i) -> vec4f {
    let raw = textureLoad(reflection_history, region_clamp_texel(camera.previous, pixel), 0);
    if !finite_vector(raw) { return vec4f(0.0); }
    let value = sanitize_post_color(raw, 0.0);
    return select(vec4f(0.0), value, value.a > 0.0);
}

fn virtual_history(hit: ReflectionHit, origin: vec3f, normal: vec3f, reflection: vec4f) -> vec4f {
    if camera.extra.y == 0.0 || !(hit.color.a > 0.0) {
        return reflection;
    }
    // Mirror the hit across the receiver's plane. The virtual point remains behind the
    // reflector and projects to where the same reflected object appeared in the previous view.
    let image = hit.position - 2.0 * dot(hit.position - origin, normal) * normal;
    let clip = camera.view_to_prev_clip * vec4f(image, 1.0);
    if !finite_vector(clip) || !(clip.w > 1e-6) {
        return reflection;
    }
    let uv = viewport_uv(clip.xy / clip.w);
    let mapped = region_uv_from_display_uv(camera.previous, uv, vec2f(0.0));
    if !region_is_in_bounds(camera.previous, mapped) {
        return reflection;
    }
    let coord = mapped * vec2f(camera.previous.allocation.xy) - 0.5;
    let base = vec2i(floor(coord));
    let t = fract(coord);
    let history = mix(mix(glossy_at(base), glossy_at(base + vec2i(1, 0)), t.x),
        mix(glossy_at(base + vec2i(0, 1)), glossy_at(base + vec2i(1, 1)), t.x), t.y);
    if !(history.a > 0.0) { return reflection; }
    let color = reflection.rgb / max(reflection.a, 1e-5);
    let old_color = history.rgb / max(history.a, 1e-5);
    let radius = max(color * 0.25, vec3f(0.015));
    let bounded = clamp(old_color, max(color - radius, vec3f(0.0)), color + radius);
    let weight = 0.65 * min(reflection.a, history.a);
    return vec4f(mix(color, bounded, weight) * reflection.a, reflection.a);
}

fn signed_confidence(weight: f32, roughness: f32) -> f32 {
    return select(-weight, weight, roughness <= 0.28);
}

// Filter both backends in view space before encoding the confidence sign.
// Rough hits contribute to this frame only, including on the first frame after a cut.
fn filter_reflection(hit: ReflectionHit, origin: vec3f, normal: vec3f, color: vec4f, roughness: f32) -> vec4f {
    var reflection = color;
    if roughness <= 0.28 {
        reflection = virtual_history(hit, origin, normal, reflection);
    }
    return sanitize_post_color(reflection, 0.0);
}

fn reflect_scene(pixel: vec2f, z: f32, surface: vec4f) -> vec4f {
    let texel = clamp_pixel(vec2i(pixel));

    let uv = (pixel - camera.viewport.xy) / camera.viewport.zw;
    let origin = view_position(uv, z);
    let normal = unit(surface.xyz, vec3f(0.0, 0.0, 1.0));
    let incident = view_incident(origin);
    let width = length(surface.xyz) - 1.0;
    let hit = trace_reflection(pixel, origin, incident, normal);
    var reflection = hit.color;
    if width > 0.001 {
        let raw_angle = textureLoad(specular_environment_buffer, texel, 0).a;
        let angle = select(0.0, raw_angle, finite_scalar(raw_angle));
        let spread = nara_surface_reflection_basis(normal) * vec2f(cos(angle), sin(angle)) * width;
        let left = trace_reflection(pixel, origin, incident, unit(normal - spread, normal));
        let right = trace_reflection(pixel, origin, incident, unit(normal + spread, normal));
        reflection = 0.5 * reflection + 0.25 * (left.color + right.color);
    }
    reflection = filter_reflection(hit, origin, normal, reflection, surface.w);
    return vec4f(reflection.rgb, signed_confidence(reflection.a, surface.w));
}

fn reflection_hit(hit_uv: vec2f, separation: f32, thickness: f32, surface_depth: f32) -> ReflectionHit {
    let edges = min(hit_uv, 1.0 - hit_uv);
    let edge_fade = smoothstep(0.0, 0.08, min(edges.x, edges.y));
    let confidence = 1.0 - smoothstep(0.65 * thickness, thickness, separation);
    let weight = edge_fade * confidence;
    let hit_pixel = raster_pixel(hit_uv);
    return ReflectionHit(vec4f(scene_sample(hit_pixel).rgb * weight, weight),
        view_position(hit_uv, surface_depth));
}

fn hiz_cell(p: vec2f, positive: vec2<bool>, mip_dim: vec2i, cell_scale: f32) -> vec2i {
    let raw = vec2i(select(ceil(p / cell_scale) - 1.0, floor(p / cell_scale), positive));
    return clamp(raw, vec2i(0), mip_dim - 1);
}

fn trace_reflection_hiz(
    start_ss: vec3f,
    dir_ss: vec3f,
    extent: vec2f,
    max_steps: u32,
    thickness: f32,
) -> ReflectionHit {
    let active_dim = max(vec2u(extent), vec2u(1u));
    let active_max_mip = i32(firstLeadingBit(max(active_dim.x, active_dim.y)));
    let max_mip = min(min(i32(textureNumLevels(hiz_depth)) - 1, active_max_mip), 6);
    let moving = abs(dir_ss.xy) > vec2f(1e-8);
    let positive = dir_ss.xy >= vec2f(0.0);
    let inv_dir = select(vec2f(0.0), 1.0 / select(vec2f(1.0), dir_ss.xy, moving), moving);
    let step_dir = select(vec2i(-1), vec2i(1), positive);
    let clipped_length = max(abs(dir_ss.x), abs(dir_ss.y));
    let t_eps = max(2e-6, 0.001 / max(clipped_length, 1.0));

    var t = 0.0;
    var level = 0;
    var has_pending = false;
    var pending_uv = vec2f(0.0);
    var pending_sep = 1e8;
    var pending_depth = 0.0;
    for (var step = 0u; step < max_steps && t < 1.0; step++) {
        let p_xy = start_ss.xy + dir_ss.xy * t;
        // Derive mip dimensions from the active render viewport rather than the
        // physical pyramid allocation so DRS sub-extents fold at the active edge.
        let mip_dim = max(vec2i(active_dim >> vec2u(u32(level))), vec2i(1));
        let cell_scale = f32(1u << u32(level));
        var cell = hiz_cell(p_xy, positive, mip_dim, cell_scale);
        var cell_min = vec2f(cell) * cell_scale;
        var cell_max = select(vec2f(cell + 1) * cell_scale, extent, cell == mip_dim - 1);
        var exit_edge = select(cell_min, cell_max, positive);
        var t_axes = select(vec2f(1e8), (exit_edge - start_ss.xy) * inv_dir, moving);

        let stalled = vec2<bool>(moving.x && t_axes.x <= t, moving.y && t_axes.y <= t);
        if any(stalled) {
            cell = clamp(cell + select(vec2i(0), step_dir, stalled), vec2i(0), mip_dim - 1);
            cell_min = vec2f(cell) * cell_scale;
            cell_max = select(vec2f(cell + 1) * cell_scale, extent, cell == mip_dim - 1);
            exit_edge = select(cell_min, cell_max, positive);
            t_axes = select(vec2f(1e8), (exit_edge - start_ss.xy) * inv_dir, moving);
        }

        let t_exit = max(t, min(1.0, min(t_axes.x, t_axes.y)));
        let z_enter = start_ss.z + dir_ss.z * t;
        let z_exit = start_ss.z + dir_ss.z * t_exit;
        let cell_z = textureLoad(hiz_depth, cell, level).r;

        if cell_z <= 0.0 {
            if has_pending {
                return reflection_hit(pending_uv, pending_sep, thickness, pending_depth);
            }
            t = t_exit + t_eps;
            level = min(level + 1, max_mip);
        } else if dir_ss.z <= 0.0 {
            if z_exit > cell_z {
                t = t_exit + t_eps;
                level = min(level + 1, max_mip);
            } else if level > 0 {
                if z_enter > cell_z && abs(dir_ss.z) > 1e-7 {
                    let t_plane = (cell_z - start_ss.z) / dir_ss.z;
                    t = max(t, min(t_plane, t_exit) - t_eps);
                }
                level -= 1;
            } else {
                var t_hit = 0.5 * (t + t_exit);
                var ray_z = z_enter;
                if z_enter >= cell_z {
                    if abs(dir_ss.z) > 1e-7 {
                        t_hit = clamp((cell_z - start_ss.z) / dir_ss.z, t, t_exit);
                    }
                    ray_z = cell_z;
                }
                let sep = linear_depth(ray_z) - linear_depth(cell_z);
                if sep >= 0.0 && sep <= thickness {
                    let hit_uv = (start_ss.xy + dir_ss.xy * t_hit) / extent;
                    return reflection_hit(hit_uv, sep, thickness, cell_z);
                }
                t = t_exit + t_eps;
            }
        } else {
            if z_enter > cell_z {
                if has_pending {
                    return reflection_hit(pending_uv, pending_sep, thickness, pending_depth);
                }
                t = t_exit + t_eps;
                level = min(level + 1, max_mip);
            } else if level > 0 {
                level -= 1;
            } else {
                if z_exit >= cell_z {
                    var t_hit = 0.5 * (t + t_exit);
                    if dir_ss.z > 1e-7 {
                        t_hit = clamp((cell_z - start_ss.z) / dir_ss.z, t, t_exit);
                    }
                    let hit_uv = (start_ss.xy + dir_ss.xy * t_hit) / extent;
                    return reflection_hit(hit_uv, 0.0, thickness, cell_z);
                }
                let sep = linear_depth(z_exit) - linear_depth(cell_z);
                if sep >= 0.0 && sep <= thickness {
                    if !has_pending || sep < pending_sep {
                        has_pending = true;
                        pending_uv = (start_ss.xy + dir_ss.xy * (0.5 * (t + t_exit))) / extent;
                        pending_sep = sep;
                        pending_depth = cell_z;
                    }
                } else if has_pending {
                    return reflection_hit(pending_uv, pending_sep, thickness, pending_depth);
                }
                t = t_exit + t_eps;
            }
        }
    }
    if has_pending {
        return reflection_hit(pending_uv, pending_sep, thickness, pending_depth);
    }
    return ReflectionHit(vec4f(0.0), vec3f(0.0));
}

fn trace_reflection_linear(
    pixel: vec2f,
    ray: RaySegment,
    t_start: f32,
    t_limit: f32,
    pixel_length: f32,
    max_steps: u32,
    thickness: f32,
) -> ReflectionHit {
    let count = min(max_steps, u32(ceil(max(0.0, t_limit - t_start) * pixel_length)));
    if count == 0u {
        return ReflectionHit(vec4f(0.0), vec3f(0.0));
    }

    let stride = (t_limit - t_start) / f32(count);
    let noise = interleaved_gradient_noise(pixel - camera.viewport.xy);
    var before = t_start;
    var previous_gap = gap(ray, before);
    for (var step = 0u; step <= count; step++) {
        let after = min(t_limit, t_start + (f32(step) + noise) * stride);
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
                let surface_depth = depth_at(vec2i(raster_pixel(hit_uv)));
                return reflection_hit(hit_uv, separation, thickness, surface_depth);
            }
        }
        before = after;
        previous_gap = after_gap;
    }
    return ReflectionHit(vec4f(0.0), vec3f(0.0));
}

fn trace_reflection(pixel: vec2f, origin: vec3f, incident: vec3f, normal: vec3f) -> ReflectionHit {
    let direction = reflect(incident, normal);
    let thickness = camera.parameters.y;
    let bias = max(min(thickness * 0.15, 0.025), 0.002 * max(-origin.z, 1.0));
    let start = origin + normal * bias;
    var travel = camera.parameters.z;
    let near = linear_depth(1.0);
    let far = linear_depth(0.0);
    if direction.z > 0.0 {
        travel = min(travel, (-near - start.z) / direction.z);
    } else if direction.z < 0.0 {
        travel = min(travel, (-far - start.z) / direction.z);
    }
    if !(travel > 0.0) {
        return ReflectionHit(vec4f(0.0), vec3f(0.0));
    }

    let end = start + direction * travel;
    let a = camera.projection * vec4f(start, 1.0);
    let b = camera.projection * vec4f(end, 1.0);
    if !finite_vector(a) || !finite_vector(b) || !(a.w > 1e-6 && b.w > 1e-6) {
        return ReflectionHit(vec4f(0.0), vec3f(0.0));
    }
    let inverse_w = 1.0 / vec2f(a.w, b.w);
    let uv_start = viewport_uv(a.xy * inverse_w.x);
    let uv_end = viewport_uv(b.xy * inverse_w.y);
    let extent = camera.viewport.zw;
    let start_ss = vec3f(uv_start * extent, a.z * inverse_w.x);
    let end_ss = vec3f(uv_end * extent, b.z * inverse_w.y);
    let dir_ss = end_ss - start_ss;
    let pixel_length = max(abs(dir_ss.x), abs(dir_ss.y));
    if pixel_length <= 2.0 {
        return ReflectionHit(vec4f(0.0), vec3f(0.0));
    }
    // Clip the screen-space interval to the active viewport before marching.
    let moving = abs(dir_ss.xy) > vec2f(1e-8);
    if (!moving.x && (start_ss.x < 0.0 || start_ss.x >= extent.x))
        || (!moving.y && (start_ss.y < 0.0 || start_ss.y >= extent.y)) {
        return ReflectionHit(vec4f(0.0), vec3f(0.0));
    }
    let inv_dir = select(vec2f(0.0), 1.0 / select(vec2f(1.0), dir_ss.xy, moving), moving);
    let t0 = (vec2f(0.0) - start_ss.xy) * inv_dir;
    let t1 = (extent - start_ss.xy) * inv_dir;
    let t_min_axes = select(vec2f(0.0), min(t0, t1), moving);
    let t_max_axes = select(vec2f(1.0), max(t0, t1), moving);
    let t_start = max(1.5 / pixel_length, max(t_min_axes.x, t_min_axes.y));
    let t_limit = min(1.0, min(t_max_axes.x, t_max_axes.y));
    // The low eight fractional bits carry the RT instance mask.
    let max_steps = u32(floor(camera.parameters.x));
    if !(t_start < t_limit) || max_steps == 0u {
        return ReflectionHit(vec4f(0.0), vec3f(0.0));
    }

    if textureNumLevels(hiz_depth) > 1u {
        let span = t_limit - t_start;
        let clipped_start = start_ss + dir_ss * t_start;
        let clipped_dir = dir_ss * span;
        return trace_reflection_hiz(clipped_start, clipped_dir, extent, max_steps, thickness);
    }
    let ray = RaySegment(uv_start, uv_end, -vec2f(start.z, end.z) * inverse_w, inverse_w);
    return trace_reflection_linear(pixel, ray, t_start, t_limit, pixel_length, max_steps, thickness);
}

@compute @workgroup_size(8, 8)
fn cs_ssr(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32) {
    if lane == 0u {
        atomicStore(&has_reflector, 0u);
    }
    workgroupBarrier();
    let inside = all(id.xy < vec2u(camera.viewport.zw));
    let texel = vec2i(id.xy);
    let pixel = texel + vec2i(camera.viewport.xy);
    var z = 0.0;
    var surface = vec4f(0.0);
    if inside {
        z = depth_at(pixel);
        surface = aux_at(pixel);
        if eligible(z, surface) {
            atomicOr(&has_reflector, 1u);
        }
    }
    workgroupBarrier();
    if !inside {
        return;
    }
    var reflection = vec4f(0.0);
    if atomicLoad(&has_reflector) != 0u && eligible(z, surface) {
        reflection = reflect_scene(vec2f(pixel) + 0.5, z, surface);
    }
    textureStore(reflection_current, texel, reflection);
}
