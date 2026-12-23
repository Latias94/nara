struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @location(6) @interpolate(flat) surface_atlas_bounds: vec4f,
    @location(7) @interpolate(flat) cutoff: f32,
};

@vertex
fn vs_main(
    @builtin(vertex_index) vertex: u32,
    @location(0) start_center: vec2<f32>,
    @location(1) start_offset: vec2<f32>,
    @location(2) end_center: vec2<f32>,
    @location(3) end_offset: vec2<f32>,
    @location(4) start_color: vec4<f32>,
    @location(5) end_color: vec4<f32>,
    @location(9) cutoff: f32,
) -> VertexOutput {
    let at_end = vertex == 1u || vertex >= 4u;
    let side = select(-1.0, 1.0, vertex == 2u || vertex == 3u || vertex == 5u);
    let center = select(start_center, end_center, at_end);
    let offset = select(start_offset, end_offset, at_end);
    return VertexOutput(vec4(center + offset * side, 0.0, 1.0),
                        select(start_color, end_color, at_end), vec2(0.5), vec4f(0.0), cutoff);
}
