struct TileVertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
};

@vertex
fn vs_tile(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) center: vec2<f32>,
    @location(1) x_axis: vec2<f32>,
    @location(2) y_axis: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) uv_min: vec2<f32>,
    @location(5) uv_size: vec2<f32>,
) -> TileVertexOutput {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = corners[vertex_index];
    let view = tile_projection();
    let linear = mat2x2<f32>(view[0], view[1]);
    let clip_center = linear * center + view[2];
    let clip_x = linear * x_axis;
    let clip_y = linear * y_axis;

    var output: TileVertexOutput;
    output.position = vec4<f32>(clip_center + clip_x * corner.x + clip_y * corner.y, 0.0, 1.0);
    output.color = color;
    output.uv = uv_min + vec2<f32>((corner.x + 1.0) * 0.5, (1.0 - corner.y) * 0.5) * uv_size;
    return output;
}
