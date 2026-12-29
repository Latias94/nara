struct Interval {
    probes: vec2u,
    upper: vec2u,
    span: vec2f,
    texel: vec2f,
    near: f32,
    far: f32,
    rays: u32,
    last: u32,
};
@group(0) @binding(0) var<uniform> level: Interval;
@group(0) @binding(1) var shadow_field: texture_2d<f32>;
@group(0) @binding(2) var emission: texture_2d<f32>;
@group(0) @binding(3) var<storage, read> clearance: array<f32>;
@group(0) @binding(4) var parent: texture_2d_array<f32>;
@group(0) @binding(5) var intervals: texture_storage_2d_array<rgba16float,write>;
@group(0) @binding(6) var harmonics: texture_storage_2d_array<rgba16float,write>;

// March in world units relative to the shared field origin. A cell center
// can be half a diagonal from a subpixel contour. Dilate by that uncertainty
// and bound steps by BOTH fields so an isolated emitter cannot be skipped.
fn trace(a: vec2f, b: vec2f, incoming: vec3f) -> vec3f {
    let extent = textureDimensions(emission);
    let radius = 0.5 * length(level.texel);
    let stride = 0.5 * min(level.texel.x, level.texel.y);
    let distance = length(b-a);
    let direction = (b-a) / max(distance, 1e-12);
    var t = 0.0;
    for (var step = 0u; step < 512u; step++) {
        let pos = (a + t * direction) / level.texel;
        if any(pos < vec2f(0.0)) || any(pos >= vec2f(extent)) { return vec3f(0.0); }
        let cell = vec2u(pos);
        let wall = textureLoad(shadow_field, cell, 0).x;
        let emitter = clearance[cell.y * extent.x + cell.x];
        if emitter <= radius {
            let hit = textureLoad(emission, cell, 0);
            if hit.a > 0.0 { return hit.rgb; }
        }
        if wall <= radius + 0.5 * stride { return vec3f(0.0); }
        if t >= distance { return incoming; }
        let safe = min(wall, emitter) - 2.0 * radius;
        if t + safe > distance { return incoming; }
        t = min(t + max(stride, safe), distance);
    }
    return vec3f(0.0);
}

fn direction_of(ray: u32) -> vec2f {
    let theta = (f32(ray) + 0.5) * (6.28318530718 / f32(level.rays));
    return vec2f(cos(theta),sin(theta));
}

fn incident(probe: vec2u, ray: u32, dir: vec2f) -> vec3f {
    let uv = (vec2f(probe) + 0.5) / vec2f(level.probes);
    // Sibling rays share exactly the endpoint used by the child connector.
    let middle = f32((ray & ~1u) + 1u) * (6.28318530718 / f32(level.rays));
    let start = uv * level.span + level.near * vec2f(cos(middle),sin(middle));
    if level.last != 0u {
        return trace(start, uv * level.span + level.far * dir, vec3f(0.0));
    }
    // A conservative empty sphere covering all four connectors proves
    // visibility in one lookup, especially for the dense innermost probes.
    if any(start < vec2f(0.0)) || any(start >= level.span) { return vec3f(0.0); }
    let extent = textureDimensions(emission);
    let cell = min(vec2u(start / level.texel),extent-1u);
    let emitter = clearance[cell.y * extent.x + cell.x];
    let empty = min(textureLoad(shadow_field,cell,0).x,emitter);
    let reach = length(uv * level.span + level.far * dir - start) + length(level.span / vec2f(level.upper));
    let bound = reach + length(level.texel);
    let clear = empty > bound;
    // Bilinear fix: each parent has a different interval start. Visibility
    // belongs to that connector, before interpolation of the four results.
    let grid = uv * vec2f(level.upper) - 0.5;
    let w = fract(grid);
    var sum = vec3f(0.0);
    for (var i = 0u; i < 4u; i++) {
        let offset = vec2u(i & 1u, i >> 1u);
        let p = vec2u(clamp(vec2i(floor(grid)) + vec2i(offset), vec2i(0), vec2i(level.upper)-1));
        let weight = select(vec2f(1.0)-w,w,offset != vec2u(0u));
        let end = (vec2f(p) + 0.5) * level.span / vec2f(level.upper) + level.far * dir;
        let incoming = textureLoad(parent,p,i32(ray),0).rgb;
        var contribution = incoming;
        // A dark parent stays dark across an emitter-free connector, even
        // near a wall. Avoid grazing SDF marches in unilluminated regions.
        if !clear && (emitter <= bound || any(incoming > vec3f(0.0))) {
            contribution = trace(start,end,incoming);
        }
        sum += contribution * (weight.x * weight.y);
    }
    return sum;
}

// Average adjacent fine directions before storing the interval for its child.
// Doubling angular resolution while halving each axis bounds the total working set.
@compute @workgroup_size(8,8)
fn cascade(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= level.probes) { return; }
    let ray = id.z * 2u;
    let light = 0.5 * (incident(id.xy,ray,direction_of(ray)) +
        incident(id.xy,ray+1u,direction_of(ray+1u)));
    textureStore(intervals,id.xy,i32(id.z),vec4f(light,1.0));
}

@compute @workgroup_size(8,8)
fn resolve(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= level.probes) { return; }
    var l0 = vec3f(0.0);
    var l1x = vec3f(0.0);
    var l1y = vec3f(0.0);
    for (var i = 0u; i < level.rays; i++) {
        let dir = direction_of(i);
        let light = incident(id.xy, i, dir) / f32(level.rays);
        l0 += light;
        l1x += light * dir.x;
        l1y += light * dir.y;
    }
    textureStore(harmonics,id.xy,0,vec4f(l0,1.0));
    textureStore(harmonics,id.xy,1,vec4f(l1x,0.0));
    textureStore(harmonics,id.xy,2,vec4f(l1y,0.0));
}
