public fn fullscreen_position(index: u32) -> vec2f {
    let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return positions[index];
}
