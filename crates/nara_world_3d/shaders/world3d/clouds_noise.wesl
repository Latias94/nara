fn cell_hash(cell: vec3i, period: u32) -> u32 {
    let wrapped = bitcast<vec3u>(cell) & vec3u(period - 1u);
    var h = (wrapped.x * 0x8da6b343u) ^ (wrapped.y * 0xd8163841u) ^ (wrapped.z * 0xcb1ab31fu);
    h = (h ^ (h >> 16u)) * 0x7feb352du;
    h = (h ^ (h >> 15u)) * 0x846ca68bu;
    return h ^ (h >> 16u);
}

fn random_vector(key: u32) -> vec3f {
    return (vec3f(vec3u(key, key >> 8u, key >> 16u) & vec3u(255u)) + 0.5) / 256.0;
}

fn gradient(cell: vec3i, offset: vec3f, period: u32) -> f32 {
    let direction = normalize(random_vector(cell_hash(cell, period)) * 2.0 - 1.0);
    return dot(direction, offset);
}

fn perlin(uv: vec3f, period: u32) -> f32 {
    let p = uv * f32(period);
    let cell = vec3i(floor(p));
    let f = fract(p);
    let fade = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
    var result = 0.0;
    for (var z = 0; z <= 1; z += 1) {
        for (var y = 0; y <= 1; y += 1) {
            for (var x = 0; x <= 1; x += 1) {
                let corner = vec3i(x, y, z);
                let w = select(1.0 - fade, fade, corner == vec3i(1));
                result += gradient(cell + corner, f - vec3f(corner), period) * w.x * w.y * w.z;
            }
        }
    }
    return result;
}

fn worley(uv: vec3f, period: u32) -> f32 {
    let p = uv * f32(period);
    let cell = vec3i(floor(p));
    let f = fract(p);
    var nearest = 3.0;
    for (var z = -1; z <= 1; z += 1) {
        for (var y = -1; y <= 1; y += 1) {
            for (var x = -1; x <= 1; x += 1) {
                let neighbor = vec3i(x, y, z);
                let offset = vec3f(neighbor) + random_vector(cell_hash(cell + neighbor, period)) - f;
                nearest = min(nearest, dot(offset, offset));
            }
        }
    }
    return 1.0 - min(sqrt(nearest), 1.0);
}

@group(0) @binding(0) var noise_volume: texture_storage_3d<rgba8unorm, write>;

@compute @workgroup_size(4, 4, 4)
fn generate_noise(@builtin(global_invocation_id) id: vec3u) {
    let dimensions = textureDimensions(noise_volume);
    if any(id >= dimensions) {
        return;
    }
    let uv = (vec3f(id) + 0.5) / vec3f(dimensions);
    let gradient_noise = 0.5 + 0.66 * perlin(uv, 4u) + 0.30 * perlin(uv, 8u) + 0.14 * perlin(uv, 16u);
    let cells = vec3f(worley(uv, 4u), worley(uv, 8u), worley(uv, 16u));
    let base = gradient_noise * (0.67 + 0.68 * cells.x);
    textureStore(noise_volume, id, vec4f(base, cells));
}
