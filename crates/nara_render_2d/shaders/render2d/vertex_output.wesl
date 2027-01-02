struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @if(NORMAL_LIGHTING && !(SKINNED || DISPLACED || MESH_NORMALS)) @location(2) @interpolate(flat) normal_basis: vec4<f32>,
    @if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS)) @location(2) normal_basis: vec4<f32>,
    @if(NORMAL_LIGHTING) @location(3) @interpolate(flat) normal_encoding: u32,
    @if(NORMAL_LIGHTING) @location(4) @interpolate(flat) normal_uv_bounds: vec4<f32>,
    @if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS) && !CLIP_MASK) @location(5) tangent_uv: vec2f,
    @if(TWO_COLOR && CLIP_MASK) @location(5) mask_and_tangent_uv: vec4f,
    @location(6) @interpolate(flat) surface_atlas_bounds: vec4f,
    @if(!TWO_COLOR) @location(7) @interpolate(flat) cutoff: f32,
    @if(TWO_COLOR) @location(7) dark_color: vec4f,
};
