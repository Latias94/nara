const MAX_MARCH_STEPS = 96u;

// Visit the remaining cells in ray order when distance stepping reaches its budget.
fn hard_shadow_tail(field: texture_2d<f32>, extent: vec2<i32>, start: vec2<f32>, velocity: vec2<f32>, remaining: f32, uncertainty: f32) -> f32 {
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
            return 1.0;
        }
        if textureLoad(field, cell, 0).x <= uncertainty {
            return 0.0;
        }
        if min(next.x, next.y) > remaining {
            return 1.0;
        }
        if next.x <= next.y {
            cell.x += direction.x;
            next.x += stride.x;
        } else {
            cell.y += direction.y;
            next.y += stride.y;
        }
    }
    return 1.0;
}

fn soft_shadow(field: texture_2d<f32>, grid: vec4<f32>, active_extent: vec2<u32>, world: vec2<f32>, delta: vec2<f32>, ray_length: f32, source_radius: f32) -> f32 {
    var ray = vec2(0.0);
    if ray_length > 0.0 {
        ray = delta / ray_length;
    }
    let extent = vec2<i32>(active_extent);
    let texel = grid.zw;
    let uncertainty = 0.5 * length(texel);
    let min_step = 0.5 * min(texel.x, texel.y);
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
        if source_radius > 0.0 && ray_length > 0.0 {
            let penumbra = source_radius * (travelled / ray_length);
            visibility = min(visibility, distance / max(min_step, penumbra));
        }
        if travelled >= ray_length {
            return visibility;
        }
        travelled = min(ray_length, travelled + max(min_step, distance * 0.8));
    }
    if source_radius == 0.0 {
        let start = (world + ray * travelled - grid.xy) / texel;
        return hard_shadow_tail(field, extent, start, ray / texel, ray_length - travelled, uncertainty);
    }
    return visibility;
}
