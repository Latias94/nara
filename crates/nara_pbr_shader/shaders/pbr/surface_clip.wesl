fn nara_surface_clip(input: Varyings, surface: SurfaceOverrideOutput, masked: bool, dithered: bool) {
    if masked {
        clip_alpha(surface);
    }
    if dithered {
        clip_lod(input);
    }
}
