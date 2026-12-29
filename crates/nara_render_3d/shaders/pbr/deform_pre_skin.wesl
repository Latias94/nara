import package::core::math::unit;
import package::pbr::bindings::{DrawData, Vertex, REFLECTED_SKIN};
import package::pbr::morph::morph_delta;
import package::pbr::skin::skin;

struct DeformedVertex {
    position: vec4f,
    normal: vec4f,
    tangent: vec4f,
};

// 16 words per vertex, with two pairs of packed u16 joint indices.
@group(0) @binding(0) var<storage, read> rest: array<u32>;
// Palette offset, joint count, draw flags and one weight per morph target.
@group(0) @binding(1) var<storage, read> pose_words: array<u32>;
@group(0) @binding(2) var<storage, read_write> deformed: array<DeformedVertex>;

fn rest3(i: u32) -> vec3f {
    return bitcast<vec3f>(vec3u(rest[i], rest[i+1u], rest[i+2u]));
}

@compute @workgroup_size(64)
fn pre_skin(@builtin(global_invocation_id) id: vec3u) {
    let index = id.x;
    if index >= arrayLength(&deformed) { return; }
    let base = index * 16u;
    var v: Vertex;
    v.position = rest3(base);
    v.normal = rest3(base+3u);
    v.tangent = vec4f(rest3(base+6u), bitcast<f32>(rest[base+9u]));
    let a = rest[base+10u];
    let b = rest[base+11u];
    v.joint_indices = vec4u(a & 65535u, a >> 16u, b & 65535u, b >> 16u);
    v.weights = vec4f(rest3(base+12u), bitcast<f32>(rest[base+15u]));
    for (var i = 3u; i < arrayLength(&pose_words); i++) {
        let weight = bitcast<f32>(pose_words[i]);
        if weight == 0.0 { continue; }
        let header = (i - 3u) * 6u;
        v.position += weight * morph_delta(0u, header, index);
        v.normal += weight * morph_delta(0u, header+2u, index);
        v.tangent = vec4f(v.tangent.xyz + weight * morph_delta(0u, header+4u, index), v.tangent.w);
    }
    var draw: DrawData;
    draw.skin_offset = pose_words[0];
    draw.skin_count = pose_words[1];
    draw.flags = pose_words[2];
    let pose = skin(v, draw);
    let cofactors = mat3x3f(cross(pose[1].xyz, pose[2].xyz), cross(pose[2].xyz, pose[0].xyz), cross(pose[0].xyz, pose[1].xyz));
    let skin_sign = select(1.0, -1.0, (draw.flags & REFLECTED_SKIN) != 0u);
    let normal = unit((cofactors * v.normal) * skin_sign, vec3f(0.0));
    let tangent = unit((pose * vec4f(v.tangent.xyz, 0.0)).xyz, vec3f(0.0));
    deformed[index] = DeformedVertex(vec4f((pose * vec4f(v.position, 1.0)).xyz, 0.0),
        vec4f(normal, 0.0), vec4f(tangent, v.tangent.w * skin_sign));
}
