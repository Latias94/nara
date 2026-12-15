struct Draw { clip: mat4x4f, skin: vec4u }
struct Vertex { @builtin(position) clip: vec4f, @location(0) coverage: f32 }
@group(0) @binding(0) var<storage, read> draws: array<Draw>;
@group(0) @binding(1) var<storage, read> joints: array<mat4x4f>;

@vertex fn vs(@location(0) position: vec3f, @location(6) ids: vec4u,
              @location(7) weights: vec4f, @builtin(instance_index) index: u32) -> Vertex {
    let draw = draws[index];
    let bind = vec4f(position, 1.0);
    var p = bind;
    if draw.skin.y > 0u {
        for (var i = 0u; i < 4u; i++) {
            if ids[i] < draw.skin.y {
                p += weights[i] * (joints[draw.skin.x + ids[i]] * bind - bind);
            }
        }
    }
    return Vertex(draw.clip * p, f32(draw.skin.z));
}

@fragment fn fs(vertex: Vertex) -> @location(0) vec4f {
    return vec4f(vertex.coverage, 0.0, 0.0, 1.0);
}
