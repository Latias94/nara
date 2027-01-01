struct ClusterView {
    pixels: vec4f,
    near: vec4f, // Raster-relative near center and depth unit.
    depth: vec4f,
};

// Keep dimensions in sync with the CPU grid in nara_render_3d.
fn cluster_cell(pixel: vec2f, relative: vec3f, grid: ClusterView) -> u32 {
    let cell = vec2u(clamp((pixel - grid.pixels.xy) * grid.pixels.zw,
        vec2f(0.0), vec2f(15.0, 8.0)));
    let distance = max(dot(relative - grid.near.xyz, grid.depth.xyz), 0.0);
    let slice = u32(min(log2(1.0 + distance / grid.near.w) * grid.depth.w, 23.0));
    return (slice * 9u + cell.y) * 16u + cell.x;
}

// Optional tables encode their absolute word offset plus one. Guard zero at the call site.
fn cluster_table_start(encoded: u32) -> u32 {
    return encoded - 1u;
}
