import package::pbr::cluster_grid::{ClusterView,cluster_cell};
import package::core::math::unit;
import package::pbr::froxel_lut::{
    nara_surface_froxel_bilerp,
    nara_surface_froxel_combine,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};

// Read-only projections of stock ViewData and LightData. Keep the stock
// buffer strides without importing material-only WESL feature switches.
struct ViewData {
    transforms: array<mat4x4f,2>, eye: vec4f, forward: vec4f, ambient: vec4f,
    sky: vec4f, counts: vec4u, shadow_sky_fog: array<vec4f,23>, cluster: ClusterView,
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
struct SurfaceView { normal: mat3x3f, fog_range: vec4f, viewport: vec4f }
@group(0) @binding(0) var<uniform> scene: ViewData;
@group(0) @binding(1) var<storage,read> lights: array<Light>;
@group(0) @binding(13) var<storage,read> words: array<u32>;
@group(0) @binding(21) var scene_froxels: texture_storage_3d<rgba16float,read>;
@group(0) @binding(22) var<uniform> surface: SurfaceView;

fn volumetric_fog_enabled() -> bool { return surface.fog_range.w > 0.; }

// Match the froxel producer even when an off-axis projection skews the center ray.
fn vfx_fog_depth(clip: mat4x4f, relative: vec3f) -> f32 {
    let axis = normalize(vec3f(clip[0].w - clip[0].z, clip[1].w - clip[1].z, clip[2].w - clip[2].z));
    return dot(relative,axis);
}

fn vfx_froxel_boundary(low: vec2i, high: vec2i, f: vec2f, slice: i32) -> vec4f {
    return nara_surface_froxel_bilerp(
        textureLoad(scene_froxels, vec3i(low, slice)),
        textureLoad(scene_froxels, vec3i(high.x, low.y, slice)),
        textureLoad(scene_froxels, vec3i(low.x, high.y, slice)),
        textureLoad(scene_froxels, vec3i(high, slice)),
        f,
    );
}

fn vfx_sample_froxel_fog(uv: vec2f, depth: f32, range: vec4f) -> vec4f {
    if nara_surface_skip_froxel(range, depth) {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let coords = nara_surface_froxel_coords(textureDimensions(scene_froxels), uv, depth, range);
    let back = vfx_froxel_boundary(coords.low, coords.high, coords.frac, coords.slice);
    if coords.distance >= range.y {
        return vec4f(back.rgb, exp(-back.a));
    }
    var front = vec4f(0.0);
    if coords.slice > 0 {
        front = vfx_froxel_boundary(coords.low, coords.high, coords.frac, coords.slice - 1);
    }
    return nara_surface_froxel_combine(front, back, coords, range);
}

fn lit_vfx(pixel: vec2f, relative: vec3f, normal: vec3f, rgb: vec3f, additive: bool) -> vec3f {
    let n = normal * inverseSqrt(max(dot(normal,normal),1e-16));
    var irradiance = scene.ambient.rgb;
    for (var i = 0u; i < scene.counts.w; i++) {
        let light = lights[i];
        irradiance += light.radiance * max(0., dot(n,-light.direction_outer.xyz));
    }
    if scene.counts.x > scene.counts.w {
        var grid = scene.cluster;
        grid.near = vec4f(grid.near.xyz - scene.camera_world_origin.xyz, grid.near.w);
        let cell = cluster_cell(pixel,relative,grid);
        for (var i = words[cell]; i < words[cell+1u]; i++) {
            let light = lights[words[i]];
            let incoming = toward_light_relative(light,relative);
            irradiance += light.radiance * (incoming.w * max(0.,dot(n,incoming.xyz)));
        }
    }
    let uv = (pixel-surface.viewport.xy)/surface.viewport.zw;
    let fog = vfx_sample_froxel_fog(uv,vfx_fog_depth(scene.transforms[0],relative),surface.fog_range);
    return rgb * irradiance * fog.a + select(fog.rgb,vec3f(0.),additive);
}
