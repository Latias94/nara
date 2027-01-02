import package::core::region::ImageRegionUniform;
import package::vfx3d::lighting::{lit_vfx, volumetric_fog_enabled, vfx_sample_froxel_fog};
import package::pbr::froxel_lut::nara_surface_Atmosphere;
import package::pbr::fog_profile::{FogCamera, apply_fog_with, fog_path};
import package::vfx3d::vfx_depth::vfx_depth_coverage;

struct VfxView {
    relative_to_clip: mat4x4<f32>,
    clip_to_relative: mat4x4<f32>,
    region: ImageRegionUniform,
    depth_axis: vec4<f32>,
    fog_camera: FogCamera,
    atmosphere: nara_surface_Atmosphere,
}

@group(0) @binding(0) var<uniform> vfx_view: VfxView;
@if(MSAA) @group(0) @binding(1) var vfx_scene_depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(1) var vfx_scene_depth: texture_depth_2d;
@group(1) @binding(0) var vfx_image: texture_2d<f32>;
@group(1) @binding(1) var vfx_sampler: sampler;

struct VfxInstance {
    @location(8) start_softness: vec4<f32>,
    @location(9) end_scale: vec4<f32>,
    @location(10) start_side_v: vec4<f32>,
    @location(11) end_side_v: vec4<f32>,
    @location(12) start_color: vec4<f32>,
    @location(13) end_color: vec4<f32>,
    @location(14) uv_rect: vec4<f32>,
    @location(15) orientation: vec4<f32>,
}

struct VfxMeshVertex {
    @location(0) position: vec3<f32>,
    @location(3) uv: vec2<f32>,
    @location(5) color: vec4<f32>,
}

struct VfxFragment {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) relative: vec3<f32>,
    @location(3) @interpolate(flat) softness: f32,
}

@if(MSAA) struct VfxSample {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
    @location(2) @interpolate(perspective, sample) relative: vec3f,
    @location(3) @interpolate(flat) softness: f32,
}

@if(MSAA) fn per_sample(v: VfxFragment) -> VfxSample {
    return VfxSample(v.position, v.uv, v.color, v.relative, v.softness);
}

fn vfx_vertex(matrix: mat4x4f, center: vec3<f32>, offset: vec3<f32>, uv: vec2<f32>, color: vec4<f32>, softness: f32) -> VfxFragment {
    let clip = matrix * vec4<f32>(center, 1.0)
        + matrix * vec4<f32>(offset, 0.0);
    return VfxFragment(clip, uv, color, center + offset, softness);
}

fn vfx_uv(uv: vec2<f32>, rect: vec4<f32>) -> vec2<f32> {
    return rect.xy + uv * rect.zw;
}

// Billboards, particle quads, and ribbon segments share these two edge rows.
// Adjacent ribbon instances receive identical positions at their shared edge.
fn vfx_quad(matrix: mat4x4f, index: u32, instance: VfxInstance) -> VfxFragment {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let corner = corners[index];
    let last = corner.y > 0.0;
    let center = select(instance.start_softness.xyz, instance.end_scale.xyz, last);
    let side = select(instance.start_side_v, instance.end_side_v, last);
    let color = select(instance.start_color, instance.end_color, last);
    let offset = (corner.x * 2.0 - 1.0) * side.xyz
        + (corner.y * 2.0 - 1.0) * instance.orientation.xyz;
    let uv = vfx_uv(vec2<f32>(corner.x, side.w), instance.uv_rect);
    return vfx_vertex(matrix, center, offset, uv, color, instance.start_softness.w);
}

fn vfx_mesh(matrix: mat4x4f, vertex: VfxMeshVertex, instance: VfxInstance) -> VfxFragment {
    let offset = vertex.position * instance.end_scale.w;
    let orientation = instance.orientation;
    let twice_cross = 2.0 * cross(orientation.xyz, offset);
    let rotated = offset + orientation.w * twice_cross + cross(orientation.xyz, twice_cross);
    let uv = vfx_uv(vertex.uv, instance.uv_rect);
    return vfx_vertex(matrix, instance.start_softness.xyz, rotated, uv,
        vertex.color * instance.start_color, instance.start_softness.w);
}

@vertex fn vs_vfx_quad(@builtin(vertex_index) index: u32, instance: VfxInstance) -> VfxFragment {
    return vfx_quad(vfx_view.relative_to_clip, index, instance);
}

@if(MSAA) @vertex fn vs_vfx_quad_msaa(@builtin(vertex_index) index: u32, instance: VfxInstance) -> VfxSample {
    return per_sample(vfx_quad(vfx_view.relative_to_clip, index, instance));
}

@vertex fn vs_vfx_mesh(vertex: VfxMeshVertex, instance: VfxInstance) -> VfxFragment {
    return vfx_mesh(vfx_view.relative_to_clip, vertex, instance);
}

@if(MSAA) @vertex fn vs_vfx_mesh_msaa(vertex: VfxMeshVertex, instance: VfxInstance) -> VfxSample {
    return per_sample(vfx_mesh(vfx_view.relative_to_clip, vertex, instance));
}

@fragment fn fs_vfx(fragment: VfxFragment) -> @location(0) vec4f {
    return shade_vfx(fragment, false, textureLoad(vfx_scene_depth, vec2i(fragment.position.xy), 0));
}

@if(MSAA) @fragment fn fs_vfx_msaa(v: VfxSample, @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let fragment = VfxFragment(v.position, v.uv, v.color, v.relative, v.softness);
    return shade_vfx(fragment, false, textureLoad(vfx_scene_depth_msaa, vec2i(v.position.xy), sample));
}

@fragment fn fs_vfx_additive(fragment: VfxFragment) -> @location(0) vec4f {
    return shade_vfx(fragment, true, textureLoad(vfx_scene_depth, vec2i(fragment.position.xy), 0));
}

@if(MSAA) @fragment fn fs_vfx_additive_msaa(v: VfxSample, @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let fragment = VfxFragment(v.position, v.uv, v.color, v.relative, v.softness);
    return shade_vfx(fragment, true, textureLoad(vfx_scene_depth_msaa, vec2i(v.position.xy), sample));
}

fn shade_vfx(fragment: VfxFragment, additive: bool, scene_depth: f32) -> vec4f {
    let color = textureSample(vfx_image, vfx_sampler, fragment.uv) * fragment.color;
    let coverage = vfx_depth_coverage(
        scene_depth, fragment.position.xyz, fragment.relative, fragment.softness,
        vec4f(vfx_view.region.active_rect), vfx_view.clip_to_relative, vfx_view.depth_axis.xyz,
    );
    let alpha = color.a * coverage;
    if alpha <= 0.0 {
        discard;
    }
    let fog_camera = vfx_view.fog_camera;
    let settings = fog_camera.settings;
    if vfx_view.atmosphere.range.w > 0.0 {
        let uv = (fragment.position.xy - vec4f(vfx_view.region.active_rect).xy) / vec4f(vfx_view.region.active_rect).zw;
        let depth = dot(fragment.relative, vfx_view.depth_axis.xyz);
        let fog = vfx_sample_froxel_fog(uv, depth, vfx_view.atmosphere);
        let scatter = select(fog.scatter, vec3f(0.0), additive);
        return vec4f((color.rgb * fog.transmission + scatter) * (settings.near_center.w * alpha), alpha);
    }
    if additive {
        let path = fog_path(fragment.relative, settings, fog_camera.eye, fog_camera.forward.xyz);
        return vec4f(color.rgb * (settings.near_center.w * path.w * alpha), alpha);
    }
    let shaded = apply_fog_with(color.rgb, fragment.relative, settings, fog_camera.eye, fog_camera.forward.xyz);
    return vec4f(shaded * alpha, alpha);
}

@group(1) @binding(2) var<uniform> lit_view: VfxView;
@group(1) @binding(3) var lit_depth: texture_depth_2d;
@if(MSAA) @group(1) @binding(3) var lit_depth_msaa: texture_depth_multisampled_2d;
@vertex fn vs_lit_vfx_quad(@builtin(vertex_index) index: u32, instance: VfxInstance) -> VfxFragment {
    return vfx_quad(lit_view.relative_to_clip, index, instance);
}

@if(MSAA) @vertex fn vs_lit_vfx_quad_msaa(@builtin(vertex_index) index: u32, instance: VfxInstance) -> VfxSample {
    return per_sample(vfx_quad(lit_view.relative_to_clip, index, instance));
}

@vertex fn vs_lit_vfx_mesh(vertex: VfxMeshVertex, instance: VfxInstance) -> VfxFragment {
    return vfx_mesh(lit_view.relative_to_clip, vertex, instance);
}

@if(MSAA) @vertex fn vs_lit_vfx_mesh_msaa(vertex: VfxMeshVertex, instance: VfxInstance) -> VfxSample {
    return per_sample(vfx_mesh(lit_view.relative_to_clip, vertex, instance));
}

@fragment fn fs_lit_vfx(fragment: VfxFragment) -> @location(0) vec4f {
    return shade_lit_vfx(fragment, false, textureLoad(lit_depth, vec2i(fragment.position.xy), 0));
}

@if(MSAA) @fragment fn fs_lit_vfx_msaa(v: VfxSample, @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let fragment = VfxFragment(v.position, v.uv, v.color, v.relative, v.softness);
    return shade_lit_vfx(fragment, false, textureLoad(lit_depth_msaa, vec2i(v.position.xy), sample));
}


@fragment fn fs_lit_additive(fragment: VfxFragment) -> @location(0) vec4f {
    return shade_lit_vfx(fragment, true, textureLoad(lit_depth, vec2i(fragment.position.xy), 0));
}
@if(MSAA) @fragment fn fs_lit_additive_msaa(v: VfxSample, @builtin(sample_index) sample: u32) -> @location(0) vec4f {
    let fragment = VfxFragment(v.position, v.uv, v.color, v.relative, v.softness);
    return shade_lit_vfx(fragment, true, textureLoad(lit_depth_msaa, vec2i(v.position.xy), sample));
}

fn shade_lit_vfx(fragment: VfxFragment, additive: bool, scene_depth: f32) -> vec4f {
    let color = textureSample(vfx_image,vfx_sampler,fragment.uv) * fragment.color;
    let normal = cross(dpdy(fragment.relative),dpdx(fragment.relative));
    let coverage = vfx_depth_coverage(scene_depth,fragment.position.xyz,fragment.relative,fragment.softness,
        vec4f(lit_view.region.active_rect),lit_view.clip_to_relative,lit_view.depth_axis.xyz);
    let alpha = color.a * coverage;
    if alpha <= 0.0 { discard; }
    let shaded = lit_vfx(fragment.position.xy,fragment.relative,normal,color.rgb,additive);
    let camera = lit_view.fog_camera;
    let fog = camera.settings;
    var exposed = shaded * fog.near_center.w;
    if !volumetric_fog_enabled() {
        if additive {
            exposed *= fog_path(fragment.relative, fog, camera.eye, camera.forward.xyz).w;
        } else {
            exposed = apply_fog_with(shaded, fragment.relative, fog, camera.eye, camera.forward.xyz);
        }
    }
    return vec4f(exposed * alpha, alpha);
}

@fragment fn fs_vfx_mask(v: VfxFragment) -> @location(0) f32 {
    let coverage = vfx_depth_coverage(textureLoad(vfx_scene_depth, vec2i(v.position.xy), 0),
        v.position.xyz, v.relative, v.softness, vec4f(vfx_view.region.active_rect), vfx_view.clip_to_relative, vfx_view.depth_axis.xyz);
    return textureSample(vfx_image, vfx_sampler, v.uv).a * v.color.a * coverage;
}

// The mask is single-sampled even when its source color pass uses MSAA.
@if(MSAA) @fragment fn fs_vfx_mask_msaa(v: VfxFragment) -> @location(0) f32 {
    var coverage = 0.;
    for (var i = 0; i < 4; i++) {
        coverage = max(coverage, vfx_depth_coverage(textureLoad(vfx_scene_depth_msaa, vec2i(v.position.xy), i),
            v.position.xyz, v.relative, v.softness, vec4f(vfx_view.region.active_rect), vfx_view.clip_to_relative, vfx_view.depth_axis.xyz));
    }
    return textureSample(vfx_image, vfx_sampler, v.uv).a * v.color.a * coverage;
}
