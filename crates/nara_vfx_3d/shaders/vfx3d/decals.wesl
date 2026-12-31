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
    layer: u32, flags: u32,
    uv_rect: vec4f, angle_fade: vec2f, distance_fade: vec2f,
}

@group(0) @binding(0) var<uniform> decal_view: DecalView;
@if(MSAA) @group(0) @binding(1) var decal_depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(1) var decal_depth: texture_depth_2d;
@group(0) @binding(2) var<storage, read> decals: array<DecalData>;
@group(0) @binding(3) var<storage, read> decal_clusters: array<u32>;
@if(MSAA) @group(0) @binding(4) var excluded_depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(4) var excluded_depth: texture_depth_2d;
@group(0) @binding(5) var decal_texture: texture_2d_array<f32>;
@group(0) @binding(6) var decal_sampler: sampler;

@if(MSAA)
struct DecalVertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(linear, sample) clip: vec2f,
}

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@if(MSAA) @vertex
fn vs_fullscreen_msaa(@builtin(vertex_index) index: u32) -> DecalVertex {
    let clip = fullscreen_position(index);
    return DecalVertex(vec4f(clip, 0.0, 1.0), clip);
}

fn in_view(pixel: vec2i) -> bool {
    let local = pixel - vec2i(decal_view.viewport.xy);
    return all(local >= vec2i(0)) && all(local < vec2i(decal_view.viewport.zw));
}

fn depth_at(pixel: vec2i) -> f32 {
    if !in_view(pixel) { return 0.0; }
    return textureLoad(decal_depth, pixel, 0);
}

@if(MSAA)
fn depth_at_msaa(pixel: vec2i, sample: u32) -> f32 {
    if !in_view(pixel) { return 0.0; }
    return textureLoad(decal_depth_msaa, pixel, sample);
}

fn depth_slope_error(center: f32, neighbor: f32, outer: f32) -> f32 {
    let slope = neighbor - center;
    if outer == 0.0 {
        return abs(slope);
    }
    // Raster depth is affine within a triangle, including at matching MSAA samples.
    return abs(slope - (outer - neighbor)) + 0.05 * abs(slope);
}

struct Receiver {
    pixel: vec2i,
    depth: f32,
    ndc_per_pixel: vec2f,
    homogeneous: vec4f,
    relative: vec3f,
    world: vec3f,
    start: u32,
    end: u32,
}

fn surface_tangent(receiver: Receiver, axis: vec2i, before: f32, after: f32, outer: vec2f) -> vec3f {
    let depth = receiver.depth;
    var side = 1.0;
    var neighbor_depth = after;
    if before > 0.0 && (after == 0.0 ||
        depth_slope_error(depth, before, outer.x) <
            depth_slope_error(depth, after, outer.y)) {
        side = -1.0;
        neighbor_depth = before;
    }
    if !(neighbor_depth > 0.0) {
        return vec3f(0.0);
    }
    let step = vec2f(axis) * receiver.ndc_per_pixel * side;
    let delta = decal_view.clip_to_relative * vec4f(step, neighbor_depth - depth, 0.0);
    return (delta.xyz - receiver.relative * delta.w) * side;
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

// Each entry point references only its own depth type at bindings 1 and 4.
fn tangent(r: Receiver, axis: vec2i) -> vec3f {
    let before = depth_at(r.pixel - axis);
    let after = depth_at(r.pixel + axis);
    var outer = vec2f(0.0);
    if before > 0.0 && after != 0.0 {
        outer = vec2f(depth_at(r.pixel - 2 * axis), depth_at(r.pixel + 2 * axis));
    }
    return surface_tangent(r, axis, before, after, outer);
}

@if(MSAA)
fn tangent_msaa(r: Receiver, axis: vec2i, sample: u32) -> vec3f {
    let before = depth_at_msaa(r.pixel - axis, sample);
    let after = depth_at_msaa(r.pixel + axis, sample);
    var outer = vec2f(0.0);
    if before > 0.0 && after != 0.0 {
        outer = vec2f(depth_at_msaa(r.pixel - 2 * axis, sample), depth_at_msaa(r.pixel + 2 * axis, sample));
    }
    return surface_tangent(r, axis, before, after, outer);
}

@fragment
fn fs_decals(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let depth = depth_at(pixel);
    if !(depth > 0.0) || (decal_view.has_excluded_depth != 0u && textureLoad(excluded_depth, pixel, 0) >= depth) {
        discard;
    }
    let ndc_per_pixel = vec2f(2.0, -2.0) / vec2f(decal_view.viewport.zw);
    let raster = vec2f(pixel) + 0.5;
    let clip = (raster - vec2f(decal_view.viewport.xy)) * ndc_per_pixel + vec2f(-1.0, 1.0);
    let r = receiver(pixel, depth, ndc_per_pixel, clip, raster);
    if r.end <= r.start { discard; }
    return shade_decals(r, tangent(r, vec2i(1, 0)), tangent(r, vec2i(0, 1)));
}

@if(MSAA) @fragment
fn fs_decals_msaa(fragment: DecalVertex, @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let pixel = vec2i(fragment.position.xy);
    let depth = depth_at_msaa(pixel, sample);
    if !(depth > 0.0) || (decal_view.has_excluded_depth != 0u && textureLoad(excluded_depth_msaa, pixel, sample) >= depth) {
        discard;
    }
    let ndc_per_pixel = vec2f(2.0, -2.0) / vec2f(decal_view.viewport.zw);
    let raster = (fragment.clip - vec2f(-1.0, 1.0)) / ndc_per_pixel + vec2f(decal_view.viewport.xy);
    let r = receiver(pixel, depth, ndc_per_pixel, fragment.clip, raster);
    if r.end <= r.start { discard; }
    return shade_decals(r, tangent_msaa(r, vec2i(1, 0), sample), tangent_msaa(r, vec2i(0, 1), sample));
}

fn receiver(pixel: vec2i, depth: f32, ndc_per_pixel: vec2f, clip: vec2f, raster: vec2f) -> Receiver {
    let empty = Receiver(pixel, depth, ndc_per_pixel, vec4f(0.0, 0.0, 0.0, 1.0), vec3f(0.0), vec3f(0.0), 0u, 0u);
    let homogeneous = decal_view.clip_to_relative * vec4f(clip, depth, 1.0);
    if !(homogeneous.w > 0.0) {
        return empty;
    }
    let relative = homogeneous.xyz / homogeneous.w;
    let world = relative + decal_view.fog_camera.eye.xyz;
    let cell = cluster_cell(raster, world, decal_view.cluster);
    let start = decal_clusters[cell];
    var end = decal_clusters[cell + 1u];
    // Reject empty clusters and missed projectors before sampling neighboring depths.
    while end > start {
        let decal = decals[decal_clusters[end - 1u]];
        let local = decal.local_from_center * (relative - decal.center.xyz);
        if decal_footprint(decal, abs(local)) != 0.0 {
            return Receiver(pixel, depth, ndc_per_pixel, homogeneous, relative, world, start, end);
        }
        end -= 1u;
    }
    return empty;
}

fn shade_decals(r: Receiver, tangent_x: vec3f, tangent_y: vec3f) -> vec4f {
    let direction_x = unit(tangent_x, vec3f(0.0));
    let direction_y = unit(tangent_y, vec3f(0.0));
    let normal = unit(cross(direction_y, direction_x), vec3f(0.0));
    if all(normal == vec3f(0.0)) { discard; }
    let world = r.world;
    var end = r.end;
    // Lists are ordered bottom to top. Accumulate premultiplied color from the top down.
    var result = vec4f(0.0);
    while end > r.start && result.a < 1.0 {
        end -= 1u;
        let decal = decals[decal_clusters[end]];
        let inverse = decal.local_from_center;
        // Subtract the camera-relative center before scaling thin decals into local space.
        let local = inverse * (r.relative - decal.center.xyz);
        let footprint = decal_footprint(decal, abs(local));
        if footprint == 0.0 {
            continue;
        }
        let projector = unit(vec3f(inverse[0].z, inverse[1].z, inverse[2].z), vec3f(0.0));
        var angle_fade = smoothstep(decal.angle_fade.x, max(decal.angle_fade.x + 1e-6, decal.angle_fade.y), abs(dot(normal, projector)));
        if decal.distance_fade.y > decal.distance_fade.x {
            angle_fade *= 1.0 - smoothstep(decal.distance_fade.x, decal.distance_fade.y, length(r.relative));
        }
        var texel = vec4f(1.0);
        if decal.flags != 0u {
            let uv_scale = vec2f(0.5, -0.5);
            let uv = local.xy * uv_scale + 0.5;
            let rect = decal.uv_rect;
            let inset = min(0.5 / vec2f(textureDimensions(decal_texture)), rect.zw * 0.5);
            let at = clamp(rect.xy + uv * rect.zw, rect.xy + inset, rect.xy + rect.zw - inset);
            texel = textureSampleLevel(decal_texture, decal_sampler, at, i32(decal.layer), 0.0);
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
