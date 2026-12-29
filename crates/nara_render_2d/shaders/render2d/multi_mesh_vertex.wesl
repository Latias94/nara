import package::render2d::vertex_output::VertexOutput;
@if(NORMAL_LIGHTING) import package::render2d::normal_basis::tangent_frame;

struct MultiMeshView {
    clip_axes: vec4<f32>,
    clip_center_and_half_size: vec4<f32>,
    world_axes: vec4<f32>,
    normal_scale: f32,
    normal_encoding: u32,
};

@group(2) @binding(0) var<uniform> mesh_view: MultiMeshView;

@vertex
fn vs_multi_mesh(
    @builtin(vertex_index) index: u32,
    @location(0) center: vec2<f32>,
    @location(1) x_axis: vec2<f32>,
    @location(2) y_axis: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) uv_min: vec2<f32>,
    @location(5) uv_size: vec2<f32>,
    @location(6) custom_data: vec4<f32>,
    @location(9) cutoff: f32,
) -> VertexOutput {
    let corners = array<vec2<f32>, 6>(
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0),
    );
    let corner = corners[index];
    let x = x_axis * mesh_view.clip_center_and_half_size.z;
    let y = y_axis * mesh_view.clip_center_and_half_size.w;
    let clip = mat2x2(mesh_view.clip_axes.xy, mesh_view.clip_axes.zw);
    let position = mesh_view.clip_center_and_half_size.xy + clip * center + (clip * x) * corner.x + (clip * y) * corner.y;
    var output: VertexOutput;
    output.cutoff = cutoff;
    output.position = vec4(position, 0.0, 1.0);
    output.color = color;
    output.uv = uv_min + vec2((corner.x + 1.0) * 0.5, (1.0 - corner.y) * 0.5) * uv_size;
    let bounds = vec4(min(uv_min, uv_min + uv_size), max(uv_min, uv_min + uv_size));
    // Full textures use ordinary gradient sampling, as in the quad shader.
    output.surface_atlas_bounds = select(vec4f(0.0), bounds, any(bounds != vec4f(0.0, 0.0, 1.0, 1.0)));
    @if(NORMAL_LIGHTING) {
        let world = mat2x2(mesh_view.world_axes.xy, mesh_view.world_axes.zw);
        let flip = select(vec2f(1.0), vec2f(-1.0), uv_size < vec2f(0.0));
        let basis = tangent_frame((world * x) * flip.x, (world * y) * flip.y, vec3f(1.0, 0.0, 1.0));
        output.normal_basis = vec4(basis, mesh_view.normal_scale);
        output.normal_encoding = mesh_view.normal_encoding;
        output.normal_uv_bounds = bounds;
    }
    return output;
}
