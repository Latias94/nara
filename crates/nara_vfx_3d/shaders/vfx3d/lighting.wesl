import package::pbr::cluster_grid::{ClusterView,cluster_cell};
import package::core::math::unit;
import package::pbr::froxel_lut::{
    nara_surface_Atmosphere, nara_surface_Medium, nara_surface_vacuum,
    nara_surface_column_medium,
    nara_surface_grid, nara_surface_aerial_extend,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};

// Read-only projections of stock ViewData and LightData. Keep the stock
// buffer strides without importing material-only WESL feature switches.
struct ViewData {
    transforms: array<mat4x4f,2>, eye: vec4f, forward: vec4f, ambient: vec4f,
    sky: vec4f, counts: vec4u, shadow_sky_fog: array<vec4f,23>, cluster: ClusterView,
    // Preserve the shared ViewData stride through the origin and trailing globals.
    reflection_history: array<vec4f,9>, camera_world_origin: vec4f, tail: array<vec4f,9>,
}
struct Light {
    position_range: vec4f, direction_outer: vec4f, radiance: vec3f, kind: u32,
    inner: f32, shadow_base: u32, shadow_outer_angle: f32, cookie_layer: u32,
    projection: array<vec4f,6>,
}
fn toward_light_relative(light: Light, relative: vec3f) -> vec4f {
    let delta = light.position_range.xyz - relative;
    let direction = unit(delta,vec3f(0.));
    let falloff = max(0.,1.-pow(length(delta)/max(1e-5,light.position_range.w),4.));
    var weight = falloff * falloff / max(dot(delta,delta),0.01);
    if light.kind == 3u {
        // Stock area_light_center uses four times the packed quarter area.
        let cosine = dot(-direction, light.direction_outer.xyz);
        let facing = select(max(cosine, 0.), abs(cosine), light.direction_outer.w > 0.);
        let root_area = sqrt(light.projection[1].w);
        let solid = root_area / max(length(delta), max(0.1, root_area * 0.7978845608));
        weight = 4. * solid * solid * facing * falloff * falloff;
    } else if light.kind == 2u {
        let outer = light.direction_outer.w;
        let ramp = clamp((dot(-direction,light.direction_outer.xyz)-outer)/max(1e-5,light.inner-outer),0.,1.);
        weight *= ramp*ramp;
    }
    return vec4f(direction,weight);
}
// Stock scene group, with a single read of the post-composite froxel LUT.
struct SurfaceView { normal: mat3x3f, atmosphere: nara_surface_Atmosphere, viewport: vec4f }
@group(0) @binding(0) var<uniform> scene: ViewData;
@group(0) @binding(1) var<storage,read> lights: array<Light>;
@group(0) @binding(13) var<storage,read> words: array<u32>;
@group(0) @binding(21) var scene_froxels: texture_storage_3d<rgba16float,read>;
@group(0) @binding(22) var<uniform> surface: SurfaceView;

fn volumetric_fog_enabled() -> bool { return surface.atmosphere.range.w > 0.; }

// Match `nara_surface_medium` and the froxel producer along the camera view axis.
fn vfx_fog_depth(world_to_view_normal: mat3x3f, relative: vec3f) -> f32 {
    return -(world_to_view_normal * relative).z;
}

fn vfx_froxel_boundary_weighted(low: vec2i, high: vec2i, w: vec4f, slice: i32) -> vec4f {
    return textureLoad(scene_froxels, vec3i(low, slice)) * w.x
        + textureLoad(scene_froxels, vec3i(high.x, low.y, slice)) * w.y
        + textureLoad(scene_froxels, vec3i(low.x, high.y, slice)) * w.z
        + textureLoad(scene_froxels, vec3i(high, slice)) * w.w;
}

fn vfx_sample_froxel_fog(uv: vec2f, depth: f32, medium: nara_surface_Atmosphere) -> nara_surface_Medium {
    let range = medium.range;
    if nara_surface_skip_froxel(range, depth) { return nara_surface_vacuum(); }
    let size = nara_surface_grid(textureDimensions(scene_froxels), medium);
    if size.z == 0u { return nara_surface_vacuum(); }
    let coords = nara_surface_froxel_coords(size, uv, depth, range);
    let fx = coords.frac.x;
    let fy = coords.frac.y;
    var weights = vec4f((1.0 - fx) * (1.0 - fy), fx * (1.0 - fy), (1.0 - fx) * fy, fx * fy);
    var pixel_medium = medium;
    var is_dry_straddle = false;
    if medium.horizon.w > 1.5 {
        let ext_slice = i32(size.z) + 1;
        let e00 = textureLoad(scene_froxels, vec3i(coords.low, ext_slice));
        let e10 = textureLoad(scene_froxels, vec3i(coords.high.x, coords.low.y, ext_slice));
        let e01 = textureLoad(scene_froxels, vec3i(coords.low.x, coords.high.y, ext_slice));
        let e11 = textureLoad(scene_froxels, vec3i(coords.high, ext_slice));
        let pick_x = fx >= 0.5;
        let pick_y = fy >= 0.5;
        let col_ext = select(select(e00, e10, pick_x), select(e01, e11, pick_x), pick_y);
        let target_wet = col_ext.a > 0.5;
        let match_mask = vec4f(
            select(0.0, 1.0, (e00.a > 0.5) == target_wet),
            select(0.0, 1.0, (e10.a > 0.5) == target_wet),
            select(0.0, 1.0, (e01.a > 0.5) == target_wet),
            select(0.0, 1.0, (e11.a > 0.5) == target_wet),
        );
        let masked = weights * match_mask;
        let total = masked.x + masked.y + masked.z + masked.w;
        let fallback = vec4f(
            select(0.0, 1.0, !pick_x && !pick_y),
            select(0.0, 1.0, pick_x && !pick_y),
            select(0.0, 1.0, !pick_x && pick_y),
            select(0.0, 1.0, pick_x && pick_y),
        );
        weights = select(fallback, masked / max(total, 1e-6), total > 1e-5);
        pixel_medium = nara_surface_column_medium(medium, col_ext);
        is_dry_straddle = !target_wet;
    }
    let back = vfx_froxel_boundary_weighted(coords.low, coords.high, weights, coords.slice);
    var source = vec4f(0.0);
    if medium.horizon.w > 0.0 {
        source = vfx_froxel_boundary_weighted(coords.low, coords.high, weights, i32(size.z));
    }
    if is_dry_straddle && source.a <= 1e-5 {
        pixel_medium.horizon.w = 0.0;
        source = vec4f(0.0);
    }
    var front = vec4f(0.0);
    if coords.slice > 0 && depth < range.y {
        front = vfx_froxel_boundary_weighted(coords.low, coords.high, weights, coords.slice - 1);
    }
    return nara_surface_aerial_extend(pixel_medium, depth, coords, front, back, source, false);
}

fn lit_vfx(pixel: vec2f, relative: vec3f, normal: vec3f, rgb: vec3f, additive: bool) -> vec3f {
    let n = normal * inverseSqrt(max(dot(normal,normal),1e-16));
    var irradiance = scene.ambient.rgb;
    for (var i = 0u; i < scene.counts.w; i++) {
        let light = lights[i];
        irradiance += light.radiance * max(0., dot(n,-light.direction_outer.xyz));
    }
    if scene.counts.x > scene.counts.w {
        let cell = cluster_cell(pixel, relative, scene.cluster);
        for (var i = words[cell]; i < words[cell+1u]; i++) {
            let light = lights[words[i]];
            let incoming = toward_light_relative(light,relative);
            irradiance += light.radiance * (incoming.w * max(0.,dot(n,incoming.xyz)));
        }
    }
    let uv = (pixel-surface.viewport.xy)/surface.viewport.zw;
    let fog = vfx_sample_froxel_fog(uv, vfx_fog_depth(surface.normal, relative), surface.atmosphere);
    return rgb * irradiance * fog.transmission + select(fog.scatter,vec3f(0.),additive);
}
