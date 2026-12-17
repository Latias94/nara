// All hull finishes share a local origin. Rotate about the reactor axis.
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let data = input.instance_custom;
    let angle = data.w + input.time_seconds * 0.85;
    let s = sin(angle);
    let c = cos(angle);
    let turn = mat3x3f(vec3f(c, 0., -s), vec3f(0., 1., 0.), vec3f(s, 0., c));
    let p = input.local_position + data.xyz;
    return VertexDisplacement(turn * p - input.local_position, turn * input.world_normal,
        vec4f(turn * input.world_tangent.xyz, input.world_tangent.w));
}
