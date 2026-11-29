@fragment
fn fs_depth_mask(input: Varyings) {
    let draw = draws[input.draw_index];
    if base_color(input, draw).a < draw.emissive_cutoff.w {
        discard;
    }
}
