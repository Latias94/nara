import package::render2d::vertex_output::VertexOutput;
@if(NORMAL_LIGHTING) import package::render2d::normal_basis::tangent_frame;

@if(SKINNED)
struct Joint2d {
    x: vec4f,
    y: vec4f,
};

@if(SKINNED)
@group(2) @binding(1) var<storage, read> joints: array<Joint2d>;

@if(DISPLACED)
fn mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f {
    return vec2f(0.0);
}

struct MeshInput {
    @location(0) position: vec2f,
    @location(1) uv: vec2f,
    @location(2) color: vec4f,
    @location(3) x: vec2f,
    @location(4) y: vec2f,
    @location(5) origin: vec2f,
    @location(6) tint: vec4f,
    @if(SKINNED) @location(7) joint_indices: vec4u,
    @if(SKINNED) @location(8) weights: vec4f,
    @location(9) cutoff: f32,
    @if(NORMAL_LIGHTING) @location(10) world_axes: vec4f,
    @if(NORMAL_LIGHTING) @location(11) normal_scale: f32,
    @if(NORMAL_LIGHTING) @location(12) normal_encoding: u32,
};

@if(!DISPLACED) @vertex
fn vs_mesh(input: MeshInput) -> VertexOutput {
    return project_mesh(input);
}

fn project_mesh(input: MeshInput) -> VertexOutput {
    var local = input.position;
    @if(SKINNED) var row_x = vec3f(0.0);
    @if(SKINNED) var row_y = vec3f(0.0);
    @if(SKINNED) {
        let normalized = input.weights / (((input.weights.x + input.weights.y) + input.weights.z) + input.weights.w);
        for (var i = 0u; i < 4u; i += 1u) {
            if normalized[i] > 0.0 {
                let joint = joints[input.joint_indices[i]];
                row_x += joint.x.xyz * normalized[i];
                row_y += joint.y.xyz * normalized[i];
            }
        }
        let axis_x = vec2f(row_x.x, row_y.x);
        let axis_y = vec2f(row_x.y, row_y.y);
        let translation = vec2f(row_x.z, row_y.z);
        local = (axis_x * input.position.x + axis_y * input.position.y) + translation;
    }
    // Skin in mesh space, apply the authored offset, then project. The tangent
    // derivatives and conservative CPU bounds both follow the final position.
    @if(DISPLACED) { local += mesh_vertex_displace(local, input.uv); }
    var output: VertexOutput;
    output.cutoff = input.cutoff;
    output.position = vec4f(input.x * local.x + input.y * local.y + input.origin, 0.0, 1.0);
    output.color = input.color * input.tint;
    output.uv = input.uv;
    @if(NORMAL_LIGHTING) {
        let world = mat2x2f(input.world_axes.xy, input.world_axes.zw);
        @if(SKINNED) let fallback = tangent_frame(
            world * vec2f(row_x.x, row_y.x),
            world * vec2f(row_x.y, row_y.y),
            vec3f(1.0, 0.0, 1.0),
        );
        @else let fallback = tangent_frame(world[0], world[1], vec3f(1.0, 0.0, 1.0));
        // Center the varying before interpolation so sub-texel differences survive camera shear.
        output.tangent_uv = input.uv - 0.5;
        output.normal_basis = vec4f(fallback, input.normal_scale);
        output.normal_encoding = input.normal_encoding;
        output.normal_uv_bounds = vec4f(0.0, 0.0, 1.0, 1.0);
    }
    return output;
}
