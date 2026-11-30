import package::pbr::cluster_grid::{ClusterView, cluster_cell};
import package::post::fullscreen::fullscreen_position;

struct DecalView {
    clip_to_world: mat4x4f,
    viewport: vec4f,
    cluster: ClusterView,
}

struct DecalData {
    local_from_center: mat3x3f,
    center: vec4f,
    color: vec4f,
    feather: f32,
    elliptical: u32,
}

@group(0) @binding(0) var<uniform> decal_view: DecalView;
@if(DECAL_MSAA) @group(0) @binding(1) var decal_depth_msaa: texture_depth_multisampled_2d;
@if(!DECAL_MSAA) @group(0) @binding(1) var decal_depth: texture_depth_2d;
@group(0) @binding(2) var<storage, read> decals: array<DecalData>;
@group(0) @binding(3) var<storage, read> decal_clusters: array<u32>;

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

fn decal_coverage(decal: DecalData, world: vec3f) -> f32 {
    // Subtract the world-space center before scaling thin decals into local space.
    let local = abs(decal.local_from_center * (world - decal.center.xyz));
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
    if decal.feather > 0.0 {
        return smoothstep(0.0, decal.feather, 1.0 - distance);
    }
    return 1.0;
}

@fragment
fn fs_decals(fragment: DecalVertex, @if(DECAL_MSAA) @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let pixel = vec2i(fragment.position.xy);
    let center = vec2f(pixel) + 0.5;
    @if(DECAL_MSAA) let depth = textureLoad(decal_depth_msaa, pixel, sample);
    @if(!DECAL_MSAA) let depth = textureLoad(decal_depth, pixel, 0);
    if !(depth > 0.0) {
        discard;
    }

    @if(DECAL_MSAA) let clip = fragment.clip;
    @if(!DECAL_MSAA) let uv = (center - decal_view.viewport.xy) * decal_view.viewport.zw;
    @if(!DECAL_MSAA) let clip = uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let homogeneous = decal_view.clip_to_world * vec4f(clip, depth, 1.0);
    if !(homogeneous.w > 0.0) {
        discard;
    }
    let world = homogeneous.xyz / homogeneous.w;
    let cell = cluster_cell(center, world, decal_view.cluster);
    let start = decal_clusters[cell];
    var end = decal_clusters[cell + 1u];

    // Lists are ordered bottom to top. Accumulate premultiplied color from the top down.
    var result = vec4f(0.0);
    while end > start && result.a < 1.0 {
        end -= 1u;
        let decal = decals[decal_clusters[end]];
        let weight = (1.0 - result.a) * decal.color.a * decal_coverage(decal, world);
        result += vec4f(decal.color.rgb * weight, weight);
    }
    if result.a == 0.0 {
        discard;
    }
    return result;
}
