import package::render2d::vertex_output::VertexOutput;

@if(TILE_IMMEDIATE)
struct TileView {
    linear: vec4<f32>,
    translation: vec4<f32>,
};
@else
// The leading matrix of the same View uniform that custom fragments use.
struct TileView {
    world_to_clip: mat3x3<f32>,
};

@if(TILE_IMMEDIATE)
// Build-time lowering converts this WESL 0.3 placeholder to Naga 30's immediate address space.
var<private> tile_view: TileView;
@else
@group(2) @binding(0) var<uniform> tile_view: TileView;

@if(TILE_IMMEDIATE)
fn tile_projection() -> mat3x2<f32> {
    return mat3x2<f32>(tile_view.linear.xy, tile_view.linear.zw, tile_view.translation.xy);
}
@else
fn tile_projection() -> mat3x2<f32> {
    let m = tile_view.world_to_clip;
    return mat3x2<f32>(m[0].xy, m[1].xy, m[2].xy);
}

@vertex
fn vs_tile(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) center: vec2<f32>,
    @location(1) x_axis: vec2<f32>,
    @location(2) y_axis: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) uv_min: vec2<f32>,
    @location(5) uv_size: vec2<f32>,
) -> VertexOutput {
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

    var output: VertexOutput;
    output.position = vec4<f32>(clip_center + clip_x * corner.x + clip_y * corner.y, 0.0, 1.0);
    output.color = color;
    output.uv = uv_min + vec2<f32>((corner.x + 1.0) * 0.5, (1.0 - corner.y) * 0.5) * uv_size;
    return output;
}
