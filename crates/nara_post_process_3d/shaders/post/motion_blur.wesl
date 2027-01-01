import package::post::camera_inputs::{aux_at, camera, interleaved_gradient_noise, depth_at, jittered_raster_pixel, linear_depth, scene_at, scratch};
import package::post::finite::finite_pair;
import package::post::sanitize::sanitize_post_color;

fn screen_motion(pixel: vec2i) -> vec2f {
    let motion = aux_at(jittered_raster_pixel(pixel, camera.extra.yz)).xy;
    if !finite_pair(motion) { return vec2f(0.0); }
    let velocity = motion * camera.viewport.zw * camera.parameters.x;
    if !finite_pair(velocity) { return vec2f(0.0); }
    let speed = length(velocity);
    if !(speed >= max(camera.parameters.w, 1e-5)) {
        return vec2f(0.0);
    }
    return velocity * min(1.0, camera.parameters.y / speed);
}

fn tile_motion(tile: vec2i) -> vec2f {
    let stride = i32(camera.extra.x);
    let start = tile * stride;
    let end = min(start + stride, vec2i(camera.viewport.zw));
    let origin = vec2i(camera.viewport.xy);
    var fastest = vec2f(0.0);
    for (var y = start.y; y < end.y; y++) {
        for (var x = start.x; x < end.x; x++) {
            let velocity = screen_motion(origin + vec2i(x, y));
            if dot(velocity, velocity) > dot(fastest, fastest) {
                fastest = velocity;
            }
        }
    }
    return fastest;
}

fn neighborhood_motion(pixel: vec2i) -> vec2f {
    let stride = i32(camera.extra.x);
    let tile = (pixel - vec2i(camera.viewport.xy)) / stride;
    let last = (vec2i(camera.viewport.zw) - 1) / stride;
    var fastest = vec2f(0.0);
    for (var y = max(0, tile.y - 1); y <= min(last.y, tile.y + 1); y++) {
        for (var x = max(0, tile.x - 1); x <= min(last.x, tile.x + 1); x++) {
            let velocity = textureLoad(scratch, vec2i(x, y), 0).xy;
            if !finite_pair(velocity) { continue; }
            if dot(velocity, velocity) > dot(fastest, fastest) {
                fastest = velocity;
            }
        }
    }
    return fastest;
}

fn blur_motion(position: vec2f) -> vec4f {
    let pixel = vec2i(position);
    let center = scene_at(pixel);
    if camera.parameters.x == 0.0 { return center; }
    let own = screen_motion(pixel);
    let moving = dot(own, own) > 0.0;
    let ray = select(neighborhood_motion(pixel), own, moving);
    let speed = length(ray);
    if speed < 0.5 {
        return center;
    }

    let z = linear_depth(depth_at(jittered_raster_pixel(pixel, camera.extra.yz)));
    let count = max(2, min(i32(camera.parameters.z), i32(ceil(speed)) + 1));
    let direction = ray / speed;
    var color = vec4f(0.0);
    var weight = 0.0;
    let jitter = interleaved_gradient_noise(position - camera.viewport.xy) - 0.5;
    for (var i = 1; i < count; i++) {
        let distance = speed * (f32(i) + jitter) / (f32(count) - 0.5);
        let offset = direction * distance;
        let tap = pixel + vec2i(floor(vec2f(0.5) + offset));
        let tap_depth = linear_depth(depth_at(jittered_raster_pixel(tap, camera.extra.yz)));
        let soft_z = max(0.015, min(z, tap_depth) * 0.025);
        let foreground = 1.0 - smoothstep(-soft_z, soft_z, tap_depth - z);
        let velocity = screen_motion(tap);
        let along = dot(velocity, direction);
        let across = abs(direction.x * velocity.y - direction.y * velocity.x);
        let reaches = smoothstep(distance - 0.75, distance + 0.75, along)
            * (1.0 - smoothstep(0.5, 2.0, across));
        let bilateral = select(reaches * foreground,
            max(reaches * foreground, (1.0 - smoothstep(soft_z, soft_z * 3.0, abs(tap_depth - z)))
                * smoothstep(0.0, 0.75, along)), moving);
        color += scene_at(tap) * bilateral;
        weight += bilateral;
    }
    // Moving foreground can spread onto a stationary surface behind it. Background
    // taps lack the velocity to cover a moving foreground pixel and are rejected.
    // The weighted sum already includes coverage. Avoid dividing by tiny weights.
    let coverage = saturate(weight / f32(count));
    return sanitize_post_color(center * (1.0 - coverage) + color / f32(count), 0.0);
}
