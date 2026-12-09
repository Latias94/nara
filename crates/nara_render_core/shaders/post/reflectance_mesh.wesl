import package::pbr::bindings::{MATERIAL_UNLIT, draws, surfaces};
import package::pbr::hooks::SurfaceOverrideOutput;
import package::pbr::mesh::{clip_alpha, clip_lod, coverage_surface};
import package::pbr::vertex::Varyings;
import package::post::surface_reflectance::nara_reflectance_pack;

// Material replay declarations.
fn nara_reflectance_value(input: Varyings, surface: SurfaceOverrideOutput) -> vec4f {
    if (surfaces[draws[input.draw_index].surface_index].flags.w & MATERIAL_UNLIT) != 0u {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let f0 = mix(vec3f(0.04), surface.base_color.rgb, surface.metallic);
    let luminance = dot(f0, vec3f(0.2126, 0.7152, 0.0722));
    return vec4f(0.0, 0.0, 0.0, nara_reflectance_pack(surface.roughness, luminance));
}

@fragment
fn nara_reflectance_fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_reflectance_value(input, coverage_surface(input, front));
}

@fragment
fn nara_reflectance_fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let surface = coverage_surface(input, front);
    clip_alpha(surface);
    return nara_reflectance_value(input, surface);
}

@fragment
fn nara_reflectance_fs_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let surface = coverage_surface(input, front);
    clip_lod(input);
    return nara_reflectance_value(input, surface);
}

@fragment
fn nara_reflectance_fs_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let surface = coverage_surface(input, front);
    clip_alpha(surface);
    clip_lod(input);
    return nara_reflectance_value(input, surface);
}
