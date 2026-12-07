const MAX_MARCH_STEPS = 96u;

fn soft_shadow(field: texture_2d<f32>, grid: vec4<f32>, world: vec2<f32>, delta: vec2<f32>, ray_length: f32, source_radius: f32) -> f32 {
    var ray = vec2(0.0);
    if ray_length > 0.0 {
        ray = delta / ray_length;
    }
    let extent = vec2<i32>(textureDimensions(field));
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
            break;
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
            break;
        }
        travelled = min(ray_length, travelled + max(min_step, distance * 0.8));
    }
    return visibility;
}
