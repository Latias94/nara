import package::post::camera_inputs::{camera, depth_at, jittered_raster_pixel, linear_depth, scene_at};

const GOLDEN_ANGLE: f32 = 2.39996323;
const BOKEH_TAPS: u32 = 32u;

fn coc(z: f32) -> f32 {
    let focus = camera.parameters.x;
    let radius = camera.parameters.y * (1.0 - focus / z);
    return clamp(radius, -camera.parameters.z, camera.parameters.z);
}

fn disk(index: u32) -> vec2f {
    let angle = f32(index) * GOLDEN_ANGLE;
    return vec2f(cos(angle), sin(angle)) * sqrt((f32(index) + 0.5) / f32(BOKEH_TAPS));
}

fn gather_bokeh(position: vec2f) -> vec4f {
    let pixel = vec2i(position);
    let center = scene_at(pixel);
    let z = linear_depth(depth_at(jittered_raster_pixel(pixel, camera.extra.xy)));
    let center_coc = coc(z);
    let radius = abs(center_coc);
    let max_near = camera.parameters.z;

    var same_layer = center;
    var layer_weight = 1.0;
    var foreground = vec4f(0.0);
    var foreground_weight = 0.0;
    for (var i = 0u; i < BOKEH_TAPS; i++) {
        let offset = disk(i);
        if radius > 0.5 {
            let tap = vec2i(floor(position + offset * radius));
            let tap_coc = coc(linear_depth(depth_at(jittered_raster_pixel(tap, camera.extra.xy))));
            // Blur only compatible coverage on this layer. In-focus foreground
            // cannot contribute to the background's blur disk.
            let same_sign_radius = tap_coc * sign(center_coc);
            let weight = smoothstep(0.5, 1.5, same_sign_radius)
                * smoothstep(-0.75, 0.75, same_sign_radius - length(offset) * radius);
            same_layer += scene_at(tap) * weight;
            layer_weight += weight;
        }

        let near_offset = offset * max_near;
        let near_tap = vec2i(floor(position + near_offset));
        let near_z = linear_depth(depth_at(jittered_raster_pixel(near_tap, camera.extra.xy)));
        let near_radius = -coc(near_z);
        // Gather the forward scatter footprint of each defocused foreground tap.
        // Separate coverage lets a near disk soften over sharp or far pixels.
        let near_weight = smoothstep(-1.0, 1.0, near_radius - length(near_offset))
            * smoothstep(0.5, 1.5, near_radius)
            * smoothstep(0.0, max(z * 0.02, 0.01), z - near_z);
        foreground += scene_at(near_tap) * near_weight;
        foreground_weight += near_weight;
    }
    let sharp_or_blurred = mix(center, same_layer / layer_weight, smoothstep(0.5, 1.5, radius));
    // All averages operate on uncompressed HDR radiance so bright bokeh keeps its energy.
    return mix(sharp_or_blurred, foreground / max(foreground_weight, 1e-5),
        clamp(2.0 * foreground_weight / f32(BOKEH_TAPS), 0.0, 1.0));
}
