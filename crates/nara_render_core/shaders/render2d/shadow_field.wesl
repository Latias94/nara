import package::render2d::lighting_data::lighting;

struct Polygon {
    bounds: vec4<f32>,
    start: u32,
    count: u32,
    _padding: vec2<u32>,
};

@group(0) @binding(0) var<storage, read> polygons: array<Polygon>;
@group(0) @binding(2) var<storage, read> vertices: array<vec2<f32>>;
@group(0) @binding(3) var destination: texture_storage_2d<rgba32float, write>;
@group(0) @binding(4) var previous: texture_2d<f32>;
@group(0) @binding(5) var<uniform> jump: u32;
@group(0) @binding(6) var sdf: texture_storage_2d<r32float, write>;

fn nearest_on_segment(point: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> vec2<f32> {
    let edge = b - a;
    let squared = dot(edge, edge);
    if squared == 0.0 {
        return a;
    }
    return a + edge * clamp(dot(point - a, edge) / squared, 0.0, 1.0);
}

@compute @workgroup_size(8, 8)
fn seed(@builtin(global_invocation_id) invocation: vec3<u32>) {
    if any(invocation.xy >= textureDimensions(destination)) {
        return;
    }
    let p = vec2<f32>(invocation.xy) + 0.5;
    let texel = lighting.field.zw;
    let world = lighting.field.xy + p * texel;
    // Test edges conservatively against the circumscribed circle of the texel. Store an
    // actual point on the edge so subpixel polygons still seed a silhouette.
    var limit = dot(texel, texel) * 0.25;
    let margin = sqrt(limit);
    var nearest = vec2(0.0);
    var found = false;
    var inside = false;
    for (var i = 0u; i < lighting.polygon_count; i += 1u) {
        let polygon = polygons[i];
        if any(world < polygon.bounds.xy - margin) || any(world > polygon.bounds.zw + margin) {
            continue;
        }
        var parity = false;
        var a = vertices[polygon.start + polygon.count - 1u];
        for (var j = 0u; j < polygon.count; j += 1u) {
            let b = vertices[polygon.start + j];
            if (a.y > world.y) != (b.y > world.y) {
                let crossing = a.x + (b.x - a.x) * ((world.y - a.y) / (b.y - a.y));
                parity = parity != (world.x < crossing);
            }
            let closest = nearest_on_segment(world, a, b);
            let offset = closest - world;
            let distance = dot(offset, offset);
            if distance <= limit {
                nearest = (closest - lighting.field.xy) / texel;
                limit = distance;
                found = true;
            }
            a = b;
        }
        inside = inside || parity;
    }
    textureStore(destination, vec2<i32>(invocation.xy), vec4(nearest, select(0.0, 1.0, found), select(0.0, 1.0, inside)));
}

@compute @workgroup_size(8, 8)
fn flood(@builtin(global_invocation_id) invocation: vec3<u32>) {
    let extent = vec2<i32>(textureDimensions(destination));
    let pixel = vec2<i32>(invocation.xy);
    if any(pixel >= extent) {
        return;
    }
    var best = textureLoad(previous, pixel, 0);
    let inside = best.w;
    let p = vec2<f32>(pixel) + 0.5;
    let texel = lighting.field.zw;
    let initial = (best.xy - p) * texel;
    var distance = select(3.402823e38, dot(initial, initial), best.z > 0.0);
    for (var y = -1; y <= 1; y += 1) {
        for (var x = -1; x <= 1; x += 1) {
            let neighbor = pixel + vec2(x, y) * i32(jump);
            if any(neighbor < vec2(0)) || any(neighbor >= extent) {
                continue;
            }
            let candidate = textureLoad(previous, neighbor, 0);
            let delta = (candidate.xy - p) * texel;
            let squared = dot(delta, delta);
            if candidate.z > 0.0 && squared < distance {
                best = candidate;
                distance = squared;
            }
        }
    }
    textureStore(destination, pixel, vec4(best.xyz, inside));
}

@compute @workgroup_size(8, 8)
fn evaluate(@builtin(global_invocation_id) invocation: vec3<u32>) {
    let extent = textureDimensions(sdf);
    if any(invocation.xy >= extent) {
        return;
    }
    let pixel = vec2<i32>(invocation.xy);
    let seed = textureLoad(previous, pixel, 0);
    let texel = lighting.field.zw;
    var distance = length(vec2<f32>(extent) * texel);
    if seed.z > 0.0 {
        distance = length((seed.xy - vec2<f32>(pixel) - 0.5) * texel);
    }
    let signed_distance = select(distance, -distance, seed.w > 0.0);
    textureStore(sdf, pixel, vec4(signed_distance, 0.0, 0.0, 0.0));
}
