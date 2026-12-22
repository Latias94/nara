public fn fullscreen_position(index: u32) -> vec2f {
    let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return positions[index];
}

// Both final-output paths sample the completed virtual raster in linear light.
public fn canvas_pixel(position: vec2f, physical_rect: vec4f, size: vec2u) -> vec2i {
    let span = physical_rect.zw - physical_rect.xy;
    let scaled = (position - physical_rect.xy) * vec2f(size);
    // Correct reciprocal rounding at exact texel boundaries, including downscales.
    let lower = floor(scaled / span);
    let texel = lower + select(vec2f(0.0), vec2f(1.0), (lower + 1.0) * span <= scaled)
                      - select(vec2f(0.0), vec2f(1.0), lower * span > scaled);
    let pixel = clamp(vec2i(texel), vec2i(0), vec2i(size) - 1);
    return pixel;
}

public fn canvas_linear(world_canvas: texture_2d<f32>, position: vec2f, physical_rect: vec4f) -> vec4f {
    let size = textureDimensions(world_canvas);
    let uv = (position - physical_rect.xy) / (physical_rect.zw - physical_rect.xy);
    let p = uv * vec2f(size) - 0.5;
    let base = vec2i(floor(p));
    let last = vec2i(size) - 1;
    let lo = clamp(base, vec2i(0), last);
    let hi = clamp(base + 1, vec2i(0), last);
    let w = fract(p);
    let top = mix(textureLoad(world_canvas, lo, 0), textureLoad(world_canvas, vec2i(hi.x, lo.y), 0), w.x);
    let bottom = mix(textureLoad(world_canvas, vec2i(lo.x, hi.y), 0), textureLoad(world_canvas, hi, 0), w.x);
    return mix(top, bottom, w.y);
}
