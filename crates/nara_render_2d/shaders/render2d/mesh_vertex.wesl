import package::render2d::vertex_output::VertexOutput;

@if(SKINNED)
struct Joint2d {
    x: vec4f,
    y: vec4f,
};

@if(SKINNED)
@group(2) @binding(0) var<storage, read> joints: array<Joint2d>;

@vertex
fn vs_main(
    @location(0) position: vec2f,
    @location(1) uv: vec2f,
    @location(2) color: vec4f,
    @location(3) x: vec2f,
    @location(4) y: vec2f,
    @location(5) origin: vec2f,
    @location(6) tint: vec4f,
    @if(SKINNED) @location(7) joint_indices: vec4u,
    @if(SKINNED) @location(8) weights: vec4f,
    @if(NORMAL_LIGHTING) @location(9) bind_basis: vec4f,
    @if(NORMAL_LIGHTING) @location(10) world_axes: vec4f,
    @if(NORMAL_LIGHTING) @location(11) normal_scale: f32,
    @if(NORMAL_LIGHTING) @location(12) normal_encoding: u32,
) -> VertexOutput {
    var local = position;
    @if(SKINNED) var row_x = vec3f(0.0);
    @if(SKINNED) var row_y = vec3f(0.0);
    @if(SKINNED) {
        let normalized = weights / (weights.x + weights.y + weights.z + weights.w);
        for (var i = 0u; i < 4u; i += 1u) {
            if normalized[i] > 0.0 {
                let joint = joints[joint_indices[i]];
                row_x += joint.x.xyz * normalized[i];
                row_y += joint.y.xyz * normalized[i];
            }
        }
        local = vec2f(dot(row_x, vec3f(position, 1.0)), dot(row_y, vec3f(position, 1.0)));
    }
    var output: VertexOutput;
    output.position = vec4f(x * local.x + y * local.y + origin, 0.0, 1.0);
    output.color = color * tint;
    output.uv = uv;
    @if(NORMAL_LIGHTING) {
        let world = mat2x2f(world_axes.xy, world_axes.zw);
        let skin = mat2x2f(vec2f(row_x.x, row_y.x), vec2f(row_x.y, row_y.y));
        let world_tangent = world * (skin * bind_basis.xy);
        let world_bitangent = world * (skin * bind_basis.zw);
        let t_scale = max(abs(world_tangent.x), abs(world_tangent.y));
        let b_scale = max(abs(world_bitangent.x), abs(world_bitangent.y));
        var tangent = vec2f(1.0, 0.0);
        var handedness = 1.0;
        if t_scale > 0.0 {
            tangent = normalize(world_tangent / t_scale);
            if b_scale > 0.0 {
                let bitangent = world_bitangent / b_scale;
                handedness = select(1.0, -1.0, tangent.x * bitangent.y < tangent.y * bitangent.x);
            }
        }
        output.normal_basis = vec4f(tangent, handedness, normal_scale);
        output.normal_encoding = normal_encoding;
        output.normal_uv_bounds = vec4f(0.0, 0.0, 1.0, 1.0);
    }
    return output;
}
