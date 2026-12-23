struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @if(NORMAL_LIGHTING && !(SKINNED || DISPLACED || MESH_NORMALS)) @location(2) @interpolate(flat) normal_basis: vec4<f32>,
    @if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS)) @location(2) normal_basis: vec4<f32>,
    @if(NORMAL_LIGHTING) @location(3) @interpolate(flat) normal_encoding: u32,
    @if(NORMAL_LIGHTING) @location(4) @interpolate(flat) normal_uv_bounds: vec4<f32>,
    @if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS)) @location(5) tangent_uv: vec2f,
    @location(6) @interpolate(flat) surface_atlas_bounds: vec4f,
    @location(7) @interpolate(flat) cutoff: f32,
};
