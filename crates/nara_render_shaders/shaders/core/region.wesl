// Two 16-byte lanes, matching nara_render_core::gpu::RegionUniform.
public struct ImageRegionUniform {
    active_rect: vec4u, // origin.xy, size.zw in physical texels
    allocation: vec4u, // physical size.xy, reserved.zw
}

// Input is viewport-local stable UV. Pass zero jitter for display histories.
public fn region_uv_from_display_uv(region: ImageRegionUniform, uv: vec2f, jitter_pixels: vec2f) -> vec2f {
    let pixel = vec2f(region.active_rect.xy) + uv * vec2f(region.active_rect.zw) + jitter_pixels;
    return pixel / vec2f(region.allocation.xy);
}

// Reject history outside the half-open region before clamping individual filter taps.
public fn region_is_in_bounds(region: ImageRegionUniform, uv: vec2f) -> bool {
    let size = vec2f(region.allocation.xy);
    let lo = vec2f(region.active_rect.xy) / size;
    let hi = vec2f(region.active_rect.xy + region.active_rect.zw) / size;
    return all(uv >= lo) && all(uv < hi);
}

public fn region_clamp_uv(region: ImageRegionUniform, uv: vec2f) -> vec2f {
    let size = vec2f(region.allocation.xy);
    let lo = vec2f(region.active_rect.xy) + vec2f(0.5);
    let hi = vec2f(region.active_rect.xy + region.active_rect.zw) - vec2f(0.5);
    return clamp(uv, lo / size, hi / size);
}

public fn region_clamp_texel(region: ImageRegionUniform, texel: vec2i) -> vec2i {
    let origin = vec2i(region.active_rect.xy);
    return clamp(texel, origin, origin + vec2i(region.active_rect.zw) - vec2i(1));
}
