const MAX_MARCH_STEPS = 96u;

struct ShadowRay {
    length: f32,
    source_radius: f32,
    angular_slope: f32,
    min_step: f32,
    uncertainty: f32,
};

fn shadow_visibility(ray: ShadowRay, travelled: f32, distance: f32, visibility: f32) -> f32 {
    if (ray.source_radius > 0.0 || ray.angular_slope > 0.0) && ray.length > 0.0 {
        let penumbra = ray.source_radius * (travelled / ray.length) + ray.angular_slope * travelled;
        return min(visibility, distance / max(ray.min_step, penumbra));
    }
    return visibility;
}

// Visit the remaining cells in ray order when distance stepping reaches its budget.
fn shadow_tail(field: texture_2d<f32>, extent: vec2<i32>, start: vec2<f32>, velocity: vec2<f32>,
               ray: ShadowRay, travelled: f32, initial_visibility: f32) -> f32 {
    var visibility = initial_visibility;
    var offset = 0.0;
    var cell = vec2<i32>(floor(start));
    let direction = vec2<i32>(sign(velocity));
    let boundary = vec2<f32>(cell + max(direction, vec2(0)));
    var next = vec2(3.402823e38);
    var stride = next;
    if direction.x != 0 {
        next.x = (boundary.x - start.x) / velocity.x;
        stride.x = abs(1.0 / velocity.x);
    }
    if direction.y != 0 {
        next.y = (boundary.y - start.y) / velocity.y;
        stride.y = abs(1.0 / velocity.y);
    }
    for (var i = 0; i <= extent.x + extent.y; i += 1) {
        if any(cell < vec2(0)) || any(cell >= extent) {
            return visibility;
        }
        let distance = textureLoad(field, cell, 0).x - ray.uncertainty;
        if distance <= 0.0 {
            return 0.0;
        }
        visibility = shadow_visibility(ray, travelled + offset, distance, visibility);
        offset = min(next.x, next.y);
        if offset > ray.length - travelled {
            return visibility;
        }
        if next.x <= next.y {
            cell.x += direction.x;
            next.x += stride.x;
        } else {
            cell.y += direction.y;
            next.y += stride.y;
        }
    }
    return visibility;
}

fn soft_shadow(field: texture_2d<f32>, grid: vec4<f32>, active_extent: vec2<u32>, world: vec2<f32>, delta: vec2<f32>, ray_length: f32, source_radius: f32) -> f32 {
    var ray = vec2(0.0);
    if ray_length > 0.0 {
        ray = delta / ray_length;
    }
    return shadow_ray(field, grid, active_extent, world, ray, ray_length, source_radius, 0.0);
}

// Parallel sources have a constant angular spread independent of the trace limit.
fn shadow_ray(field: texture_2d<f32>, grid: vec4<f32>, active_extent: vec2<u32>, world: vec2<f32>, ray: vec2<f32>, ray_length: f32, source_radius: f32, angular_slope: f32) -> f32 {
    let extent = vec2<i32>(active_extent);
    let texel = grid.zw;
    let uncertainty = 0.5 * length(texel);
    let min_step = 0.5 * min(texel.x, texel.y);
    let trace = ShadowRay(ray_length, source_radius, angular_slope, min_step, uncertainty);
    var visibility = 1.0;
    var travelled = 0.0;
    for (var i = 0u; i < MAX_MARCH_STEPS; i += 1u) {
        let sample_world = world + ray * travelled;
        let coord = vec2<i32>(floor((sample_world - grid.xy) / texel));
        // Rays from inside the view cannot reenter the field after crossing its boundary.
        if any(coord < vec2(0)) || any(coord >= extent) {
            return visibility;
        }
        let distance = textureLoad(field, coord, 0).x - uncertainty;
        if distance <= 0.0 {
            return 0.0;
        }
        visibility = shadow_visibility(trace, travelled, distance, visibility);
        if travelled >= ray_length {
            return visibility;
        }
        travelled = min(ray_length, travelled + max(min_step, distance * 0.8));
    }
    let start = (world + ray * travelled - grid.xy) / texel;
    return shadow_tail(field, extent, start, ray / texel, trace, travelled, visibility);
}
