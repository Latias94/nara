struct Emitter {
    center: vec2f,
    half_extent: vec2f,
    inverse_x: vec2f,
    inverse_y: vec2f,
    shape: vec2f,
    escape: u32,
    padding: u32,
    color: vec4f,
    corners: vec4f,
};
struct Raster {
    count: u32,
    limit: f32,
    texel: vec2f,
};
@group(0) @binding(0) var<uniform> raster: Raster;
@group(0) @binding(1) var<storage, read> emitters: array<Emitter>;
@group(0) @binding(2) var emission: texture_storage_2d<rgba16float, write>;
// A conservative distance to emitting cells lets rays skip empty space even
// when the shadow field contains no occluders. Distances are in world units.
@group(0) @binding(3) var<storage, read_write> clearance: array<f32>;

fn covers(p: vec2f, kind: vec2f, corners: vec4f) -> bool {
    if kind.x == 2.0 { return all(p >= vec2f(0.0)) && p.x + p.y <= 1.0; }
    if !all(abs(p) <= vec2f(1.0)) { return false; }
    if kind.x == 0.0 { return true; }
    if kind.x == 1.0 { return length(p) <= 1.0 && length(p) >= kind.y; }
    if kind.x == 3.0 {
        return length(vec2f(max(0.0, abs(p.x)*(1.0+kind.y)-kind.y), p.y)) <= 1.0;
    }
    if kind.x == 5.0 {
        let top = select(corners.x, corners.y, p.x > 0.0);
        let bottom = select(corners.w, corners.z, p.x > 0.0);
        let radius = select(bottom, top, p.y > 0.0);
        let q = (abs(p) - 1.0) * vec2f(kind.y, 1.0) + radius;
        return length(max(q, vec2f(0.0))) <= radius;
    }
    let star = kind.x < 0.0;
    let wedge = 3.14159265 / max(select(kind.y, -kind.x, star), 3.0);
    let angle = abs(fract(atan2(p.x, select(p.y, 1.0, all(p == vec2f(0.0))))/(2.0*wedge)+0.5)-0.5)*2.0*wedge;
    let tip = select(2.0*wedge, wedge, star);
    let edge = vec2f(sin(tip),cos(tip))*select(1.0,kind.y,star);
    let q = vec2f(sin(angle),cos(angle))*length(p);
    return q.x*(1.0-edge.y) + q.y*edge.x <= edge.x;
}

@compute @workgroup_size(8,8)
fn radiance(@builtin(global_invocation_id) id: vec3u) {
    let extent = textureDimensions(emission);
    if any(id.xy >= extent) { return; }
    let p = (vec2f(id.xy) + 0.5)*raster.texel;
    var value = vec4f(0.0);
    var nearest = dot(vec2f(extent)*raster.texel, vec2f(extent)*raster.texel);
    var i = 0u;
    while i < raster.count {
        let e = emitters[i];
        i += 1u;
        let d = p - e.center;
        let gap = max(abs(d)-e.half_extent, vec2f(0.0));
        let distance_squared = dot(gap,gap);
        if e.escape != 0u {
            // A disjoint subtree farther than the nearest leaf can affect
            // neither clearance nor coverage. Overlapping leaves still add.
            if distance_squared > nearest { i = e.escape; }
            continue;
        }
        nearest = min(nearest, distance_squared);
        if any(gap > vec2f(0.0)) { continue; }
        if covers(vec2f(dot(d,e.inverse_x),dot(d,e.inverse_y)),e.shape,e.corners) {
            value += vec4f(e.color.rgb*e.color.a, e.color.a);
        }
    }
    clearance[id.y*extent.x+id.x] = sqrt(nearest);
    textureStore(emission, id.xy, min(value, vec4f(vec3f(raster.limit),1.0)));
}
