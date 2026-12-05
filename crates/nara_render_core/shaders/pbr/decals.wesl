import package::core::math::unit;
import package::pbr::cluster_grid::{ClusterView, cluster_cell};
import package::pbr::fog_profile::{FogCamera, apply_fog_with};
import package::post::fullscreen::fullscreen_position;

struct DecalView {
    clip_to_relative: mat4x4f,
    viewport: vec4u,
    cluster: ClusterView,
    fog_camera: FogCamera,
    has_excluded_depth: u32,
}

struct DecalData {
    local_from_center: mat3x3f,
    center: vec4f,
    color: vec4f,
    feather: f32,
    elliptical: u32,
    textured: u32,
}

@group(0) @binding(0) var<uniform> decal_view: DecalView;
@if(DECAL_MSAA) @group(0) @binding(1) var decal_depth_msaa: texture_depth_multisampled_2d;
@if(!DECAL_MSAA) @group(0) @binding(1) var decal_depth: texture_depth_2d;
@group(0) @binding(2) var<storage, read> decals: array<DecalData>;
@group(0) @binding(3) var<storage, read> decal_clusters: array<u32>;
@if(DECAL_MSAA) @group(0) @binding(4) var excluded_depth_msaa: texture_depth_multisampled_2d;
@if(!DECAL_MSAA) @group(0) @binding(4) var excluded_depth: texture_depth_2d;
@group(0) @binding(5) var decal_texture: texture_2d<f32>;
@group(0) @binding(6) var decal_sampler: sampler;

struct DecalVertex {
    @builtin(position) position: vec4f,
    @if(DECAL_MSAA) @location(0) @interpolate(linear, sample) clip: vec2f,
}

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> DecalVertex {
    let clip = fullscreen_position(index);
    var output: DecalVertex;
    output.position = vec4f(clip, 0.0, 1.0);
    @if(DECAL_MSAA) output.clip = clip;
    return output;
}

fn depth_at(pixel: vec2i, sample: u32) -> f32 {
    let local = pixel - vec2i(decal_view.viewport.xy);
    if any(local < vec2i(0)) || any(local >= vec2i(decal_view.viewport.zw)) {
        return 0.0;
    }
    @if(DECAL_MSAA) return textureLoad(decal_depth_msaa, pixel, sample);
    @if(!DECAL_MSAA) return textureLoad(decal_depth, pixel, 0);
}

fn excluded_depth_at(pixel: vec2i, sample: u32) -> f32 {
    @if(DECAL_MSAA) return textureLoad(excluded_depth_msaa, pixel, sample);
    @if(!DECAL_MSAA) return textureLoad(excluded_depth, pixel, 0);
}

fn depth_slope_error(center: f32, neighbor: f32, outer: f32) -> f32 {
    let slope = neighbor - center;
    if outer == 0.0 {
        return abs(slope);
    }
    // Raster depth is affine within a triangle, including at matching MSAA samples.
    return abs(slope - (outer - neighbor)) + 0.05 * abs(slope);
}

fn surface_tangent(
    pixel: vec2i, axis: vec2i, ndc_per_pixel: vec2f, relative: vec3f, depth: f32, sample: u32,
) -> vec3f {
    let before = depth_at(pixel - axis, sample);
    let after = depth_at(pixel + axis, sample);
    var side = 1.0;
    var neighbor_depth = after;
    if before > 0.0 && (after == 0.0 ||
        depth_slope_error(depth, before, depth_at(pixel - 2 * axis, sample)) <
            depth_slope_error(depth, after, depth_at(pixel + 2 * axis, sample))) {
        side = -1.0;
        neighbor_depth = before;
    }
    if !(neighbor_depth > 0.0) {
        return vec3f(0.0);
    }
    let step = vec2f(axis) * ndc_per_pixel * side;
    let delta = decal_view.clip_to_relative * vec4f(step, neighbor_depth - depth, 0.0);
    return (delta.xyz - relative * delta.w) * side;
}

fn decal_footprint(decal: DecalData, local: vec3f) -> f32 {
    if !all(local <= vec3f(1.0)) {
        return 0.0;
    }
    var distance = max(local.x, local.y);
    if decal.elliptical != 0u {
        distance = length(local.xy);
        if distance > 1.0 {
            return 0.0;
        }
    }
    let depth_fade = smoothstep(0.0, 0.2, 1.0 - local.z);
    var footprint = 1.0;
    if decal.feather > 0.0 {
        footprint = smoothstep(0.0, decal.feather, 1.0 - distance);
    }
    return footprint * depth_fade;
}

@fragment
fn fs_decals(fragment: DecalVertex, @if(DECAL_MSAA) @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let pixel = vec2i(fragment.position.xy);
    @if(!DECAL_MSAA) let sample = 0u;
    let depth = depth_at(pixel, sample);
    if !(depth > 0.0) {
        discard;
    }
    if decal_view.has_excluded_depth != 0u && excluded_depth_at(pixel, sample) >= depth {
        discard;
    }

    let ndc_per_pixel = vec2f(2.0, -2.0) / vec2f(decal_view.viewport.zw);
    let viewport_origin = vec2f(decal_view.viewport.xy);
    let clip_origin = vec2f(-1.0, 1.0);
    @if(DECAL_MSAA) let clip = fragment.clip;
    @if(DECAL_MSAA) let raster = (clip - clip_origin) / ndc_per_pixel + viewport_origin;
    @if(!DECAL_MSAA) let raster = vec2f(pixel) + 0.5;
    @if(!DECAL_MSAA) let clip = (raster - viewport_origin) * ndc_per_pixel + clip_origin;
    let homogeneous = decal_view.clip_to_relative * vec4f(clip, depth, 1.0);
    if !(homogeneous.w > 0.0) {
        discard;
    }
    let relative = homogeneous.xyz / homogeneous.w;
    let world = relative + decal_view.fog_camera.eye.xyz;
    let cell = cluster_cell(raster, world, decal_view.cluster);
    let start = decal_clusters[cell];
    var end = decal_clusters[cell + 1u];
    if start == end {
        discard;
    }
    // Lists are ordered bottom to top. Accumulate premultiplied color from the top down.
    var normal = vec3f(0.0);
    var tangent_x = vec3f(0.0);
    var tangent_y = vec3f(0.0);
    var result = vec4f(0.0);
    while end > start && result.a < 1.0 {
        end -= 1u;
        let decal = decals[decal_clusters[end]];
        let inverse = decal.local_from_center;
        // Subtract the world-space center before scaling thin decals into local space.
        let local = inverse * (world - decal.center.xyz);
        let footprint = decal_footprint(decal, abs(local));
        if footprint == 0.0 {
            continue;
        }
        if all(normal == vec3f(0.0)) {
            tangent_x = surface_tangent(pixel, vec2i(1, 0), ndc_per_pixel, relative, depth, sample);
            tangent_y = surface_tangent(pixel, vec2i(0, 1), ndc_per_pixel, relative, depth, sample);
            let direction_x = unit(tangent_x, vec3f(0.0));
            let direction_y = unit(tangent_y, vec3f(0.0));
            normal = unit(cross(direction_y, direction_x), vec3f(0.0));
            if all(normal == vec3f(0.0)) {
                discard;
            }
        }
        let projector = unit(vec3f(inverse[0].z, inverse[1].z, inverse[2].z), vec3f(0.0));
        let angle_fade = smoothstep(0.15, 0.45, abs(dot(normal, projector)));
        var texel = vec4f(1.0);
        if decal.textured != 0u {
            let uv_scale = vec2f(0.5, -0.5);
            let uv = local.xy * uv_scale + 0.5;
            // Project the reconstructed surface differentials into UV space for mip selection.
            let gradient_scale = uv_scale / homogeneous.w;
            let dx = (inverse * tangent_x).xy * gradient_scale;
            let dy = (inverse * tangent_y).xy * gradient_scale;
            texel = textureSampleGrad(decal_texture, decal_sampler, uv, dx, dy);
        }
        let weight = (1.0 - result.a) * (decal.color.a * texel.a) * footprint * angle_fade;
        result += vec4f(decal.color.rgb * texel.rgb * weight, weight);
    }
    if result.a == 0.0 {
        discard;
    }
    let fog_camera = decal_view.fog_camera;
    if fog_camera.settings.color_mode.w == 0.0 {
        // Exposure is linear, so it can act on the premultiplied color directly.
        let exposed = apply_fog_with(result.rgb, world, fog_camera.settings,
            fog_camera.eye, fog_camera.forward.xyz);
        return vec4f(exposed, result.a);
    }
    // All accumulated layers lie on the same receiver. Fog the straight composite once.
    let shaded = apply_fog_with(result.rgb / result.a, world, fog_camera.settings,
        fog_camera.eye, fog_camera.forward.xyz);
    return vec4f(shaded * result.a, result.a);
}
