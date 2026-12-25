// ID zero is background. The top two bits of the vertex tag describe coverage.
struct IdVertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) tag: u32,
}

@group(0) @binding(0) var scene_depth: texture_depth_2d;

@vertex
fn vs_id(@location(0) position: vec4f, @location(1) tag: u32) -> IdVertex {
    return IdVertex(position, tag);
}

@fragment
fn fs_id(input: IdVertex, @builtin(front_facing) front: bool) -> @location(0) u32 {
    let depth = textureLoad(scene_depth, vec2i(input.position.xy), 0);
    let center = input.position.z;
    // The stock four-sample resolve keeps the nearest covered sample. Its depth can
    // differ from the pixel-center value by a fraction of one pixel's slope.
    let slope = abs(dpdx(center)) + abs(dpdy(center));
    let padding = select(0.0, slope * 0.45, (input.tag & 0x40000000u) != 0u);
    let tolerance = max(0.0000002, depth * 0.000002) + padding;
    if depth <= 0.0 || abs(depth - center) > tolerance || (!front && (input.tag & 0x80000000u) != 0u) {
        discard;
    }
    return input.tag & 0x3fffffffu;
}
