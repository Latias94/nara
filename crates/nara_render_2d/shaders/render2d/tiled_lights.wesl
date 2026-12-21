import package::render2d::lighting_data::{lighting, lights, tile_columns, TILE_WIDTH, WORDS_PER_TILE};

@group(0) @binding(4) var<storage, read_write> tile_masks: array<u32>;

@compute @workgroup_size(1, 1, 16)
fn bin_lights(@builtin(global_invocation_id) invocation: vec3<u32>) {
    let tile = invocation.xy;
    let word = invocation.z;
    let viewport_size = lighting.viewport.zw;
    let lower = vec2<f32>(tile * TILE_WIDTH);
    let upper = min(lower + vec2(f32(TILE_WIDTH)), viewport_size);
    let to_pixels = vec2(0.5, -0.5) * viewport_size;
    let view = lighting.world_to_clip;
    // The row lengths project a world-space circle onto each screen axis even for a sheared view.
    let scale = vec2(length(vec2(view[0].x, view[1].x)), length(vec2(view[0].y, view[1].y)));
    var mask = 0u;
    let first = word * 32u;
    for (var i = first; i < min(first + 32u, lighting.light_count); i += 1u) {
        let light = lights[i];
        let clip = (view * vec3(light.position, 1.0)).xy;
        let center = clip * to_pixels + 0.5 * viewport_size;
        let radius = (light.radius + lighting.snap.z * 0.7071068) * scale * abs(to_pixels) + 0.5;
        if all(center + radius >= lower) && all(center - radius <= upper) {
            mask |= 1u << (i - first);
        }
    }
    tile_masks[(tile.y * tile_columns() + tile.x) * WORDS_PER_TILE + word] = mask;
}
