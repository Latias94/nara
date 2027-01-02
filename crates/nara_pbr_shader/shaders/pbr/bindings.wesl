import package::core::global_shader_params::GlobalShaderParams;
import package::pbr::cluster_grid::ClusterView;
import package::pbr::fog_profile::ViewFog;

@if(BINDLESS_MATERIALS) enable wgpu_binding_array;

struct ViewData {
    world_to_clip: mat4x4<f32>,
    clip_to_world: mat4x4<f32>,
    eye: vec4<f32>,
    forward: vec4<f32>,
    ambient: vec4<f32>,
    sky_color: vec4<f32>,
    counts: vec4<u32>,
    shadow_matrices: array<mat4x4<f32>, 3>,
    shadow_splits: vec4<f32>,
    shadow_depth_axis: vec4<f32>,
    shadow_texel_sizes: vec4<f32>,
    shadow_inverse_depth_spans: vec4<f32>,
    sky_zenith: vec4<f32>,
    sky_ground: vec4<f32>,
    fog: ViewFog,
    cluster: ClusterView,
    // Camera reflection slot index, probe cluster word offset, camera shading mode, outline RGBA8.
    reflection_view: vec4u,
    // Environment intensity, sine and cosine of its Y rotation, material mip bias.
    environment: vec4f,
    // Active viewport in normalized attachment coordinates, inset by half a texel.
    scene_color_bounds: vec4f,
    attachment_inverse_size: vec4f,
    // --- Wave 10B-1: Temporal & Camera-Relative ---
    prev_world_to_clip: mat4x4<f32>,
    temporal: vec4<f32>,
    // Camera world origin (xyz) and directional shadow near distance (w).
    camera_world_origin: vec4<f32>,
    globals: GlobalShaderParams,
    cloud_shadow_bounds: vec4<f32>,
    cloud_shadow_direction: vec4f,
    decal_view: vec4<u32>,
    // Tactical cutaway: (rebased_floor_y, inv_band, max_loss, sightline_depth_cutoff)
    cutaway_floor: vec4<f32>,
    // Tactical sightline peephole: (target_px.x, target_px.y, radius_px, softness_px)
    cutaway_sightline: vec4<f32>,
};

// Match CameraShading3d on the host. Wireframe uses separate raster entry points.
const SHADING_LIT = 0u;
const SHADING_UNLIT = 1u;
const SHADING_NORMALS = 2u;
const SHADING_AMBIENT_OCCLUSION = 3u;
const SHADING_SHADOW_CASCADES = 5u;
const SHADING_CLUSTER_DENSITY = 6u;
const SHADING_LOD_LEVEL = 7u;
const SURFACE_MASK = 0x00ffffffu;

// Match directional_visibility, including the near-distance cutoff and final fade to the far region.
fn cascade_color_with_near(splits: vec4f, near_distance: f32, depth: f32) -> vec3f {
    if splits.z <= 0.0 || (near_distance > 0.0 && depth < near_distance) || depth >= splits.z {
        return vec3f(0.105, 0.045, 0.21);
    }
    let level = u32(depth > splits.x) + u32(depth > splits.y);
    let previous = select(near_distance, splits[max(level, 1u) - 1u], level > 0u);
    let end = splits[level];
    let start = mix(end, previous, splits.w);
    if depth > start {
        return mix(vec3f(0.10, 0.95, 1.0), vec3f(0.92, 1.0, 1.0), smoothstep(start, end, depth));
    }
    return array<vec3f, 3>(vec3f(0.04, 0.92, 0.15), vec3f(1.0, 0.62, 0.035),
        vec3f(0.08, 0.48, 1.0))[level];
}

fn cascade_color(splits: vec4f, depth: f32) -> vec3f {
    return cascade_color_with_near(splits, 0.0, depth);
}

fn density_color(count: u32) -> vec3f {
    if count == 0u { return vec3f(0.015, 0.028, 0.07); }
    if count <= 2u { return mix(vec3f(0.02, 0.20, 0.98), vec3f(0.02, 0.75, 0.74), f32(count - 1u)); }
    if count <= 6u { return mix(vec3f(0.06, 0.86, 0.12), vec3f(1.0, 0.90, 0.04), f32(count - 3u) / 3.0); }
    if count <= 12u { return vec3f(1.0, 0.42 - 0.045 * f32(count - 7u), 0.015); }
    return vec3f(1.0, 0.02, 0.015);
}

fn debug_form(normal: vec3f) -> f32 {
    // Fixed key light keeps diagnostics stable even without a sun.
    return 0.78 + 0.22 * saturate(dot(normal, normalize(vec3f(0.4, 0.8, 0.45))));
}

struct Light {
    position_range: vec4<f32>,
    direction_outer: vec4<f32>,
    radiance: vec3<f32>,
    kind: u32,
    inner: f32,
    shadow_base: u32,
    shadow_outer_angle: f32,
    cookie_layer: u32,
    // XYZ shadow settings, W cookie intensity.
    shadow_filter: vec4f,
    // Projection axes, or half-edges and quarter area / cluster radius for a rectangle.
    projector_right: vec4f,
    projector_up: vec4f,
    cookie_rect: vec4u,
    cookie_uv: vec4f,
    shadowmask_key: vec4u,
};

struct LocalShadowTile {
    world_to_clip: mat4x4<f32>,
    atlas_rect: vec4<u32>,
};

struct DrawData {
    // Affine rows, stored as columns, with the implicit final row (0, 0, 0, 1).
    world_from_local_rows: mat3x4f,
    local_from_world_rows: mat3x4f, // Normal transform in xyz, translation residual in w.
    skin_offset: u32,
    skin_count: u32,
    surface_index: u32,
    flags: u32,
    // Mesh and weight word offsets, morph target count, and signed LOD dither threshold.
    morph: vec4u,
    // Chart scale and offset in the bound array's UV space.
    lightmap_uv_rect: vec4f,
    // Array slice, UV selection and flags, intensity bits.
    lightmap_meta: vec3u,
    outline_color: u32,
    shadowmask_lights: array<vec4u, 4>,
    // Occluded X-Ray silhouette: x = packed RGBA8 tint, y = rim_power(low16) | fill_opacity(high16).
    xray_params: vec4u,
};

struct DrawAppearance {
    custom: vec4f,
    instance_color: vec4f,
};

struct UvRows {
    u: vec4f,
    v: vec4f,
};

struct ScalarSource {
    width: u32,
    height: u32,
    mip_count: u32,
    first_texel: u32,
    // Filter modes (0..4), page packing (4..12), U/V addressing (12..16), anisotropy (16..21).
    filters: u32,
}

struct DetailParams {
    uv_scale: vec2f,
    mapping: u32, // 0 = UV0, 1 = UV1, 2 = world triplanar
    sharpness: f32,
    albedo_strength: f32,
    normal_strength: f32,
    roughness_strength: f32,
    strength: f32,
    maps: u32, // Resolved albedo, normal, roughness and mask bits, in that order.
    reserved: u32,
}

struct SurfaceData {
    base_color: vec4<f32>,
    emissive_cutoff: vec4<f32>,
    surface: vec4<f32>,
    coat: vec4f,
    sheen: vec4f,
    // UV1 selection, derivative tangents, normal-map encoding, material flags.
    flags: vec4u,
    // Amount, IOR, local thickness, inverse attenuation distance.
    transmission: vec4f,
    attenuation: vec4f,
    subsurface: vec4f,
    // Anisotropy strength and rotation, height scale, subsurface radius.
    anisotropy_height: vec4f,
    uv_transform: array<UvRows, 15>,
    layer_sources: array<ScalarSource, 10>,
    detail_albedo: ScalarSource,
    detail_normal: ScalarSource,
    detail_roughness: ScalarSource,
    detail_mask: ScalarSource,
    detail: DetailParams,
};

const SHARP_BILINEAR: u32 = 128u;
const AUTHORED_DETAIL: u32 = 64u;
const MATERIAL_UNLIT: u32 = 1u;
const BASE_COLOR_PREMULTIPLIED: u32 = 2u;
const VERTEX_ALPHA_AS_AO: u32 = 1u << 8u;
const INSTANCE_CUSTOM_X_AS_AO: u32 = 1u << 9u;
const USE_VERTEX_COLORS: u32 = 4u;
const STRAIGHT_BLEND_OUTPUT: u32 = 8u;

@group(0) @binding(0) var<uniform> view: ViewData;
@if(PBR_LIT)
@group(0) @binding(1) var<storage, read> lights: array<Light>;
@if(!CUSTOM_MATERIAL)
@group(0) @binding(2) var sky_image: texture_2d<f32>;
@if(!CUSTOM_MATERIAL)
@group(0) @binding(3) var sky_sampler: sampler;
@if(PBR_LIT)
@group(0) @binding(4) var shadow_map: texture_depth_2d_array;
@if(PBR_LIT)
@group(0) @binding(5) var shadow_sampler: sampler_comparison;
struct ShadowView {
    relative_to_clip: mat4x4<f32>,
    world_origin: vec4<f32>,
    // Direction toward a distant light (w = 0) or a position relative to world_origin (w = 1).
    light_source: vec4f,
};

@group(0) @binding(6) var<uniform> shadow_camera: ShadowView;
@if(PBR_LIT)
@group(0) @binding(7) var local_shadow_atlas: texture_depth_2d;
@if(PBR_LIT)
@group(0) @binding(8) var<storage, read> local_shadow_tiles: array<LocalShadowTile>;
@if(PBR_LIT)
@group(0) @binding(13) var<storage, read> cluster_words: array<u32>;
@if(PBR_LIT && VIEW_CLOUD_SHADOW)
@group(0) @binding(17) var cloud_shadow_map: texture_2d<f32>;
@if(VIEW_WIND_FIELD)
@group(0) @binding(23) var world_wind_noise: texture_2d<f32>;
@if(VIEW_WIND_FIELD)
@group(0) @binding(24) var world_wind_sampler: sampler;

@group(1) @binding(0) var<storage, read> draws: array<DrawData>;
@group(1) @binding(1) var<storage, read> joints: array<mat4x4<f32>>;
@group(1) @binding(2) var<storage, read> instance_draws: array<u32>;
@group(1) @binding(3) var<storage, read> surfaces: array<SurfaceData>;
@group(1) @binding(4) var<storage, read> morph_words: array<u32>;
@group(1) @binding(7) var<storage, read> appearances: array<DrawAppearance>;
@if(COOK_MATERIAL_ABI) @group(1) @binding(5) var world_wind_noise: texture_2d<f32>;
@if(COOK_MATERIAL_ABI) @group(1) @binding(6) var world_wind_sampler: sampler;

@if(BINDLESS_MATERIALS) struct BindlessLeanSlots {
    // Base, metal/roughness, normal, occlusion, emissive. Low 16 bits select the texture.
    slots: array<u32, 5>,
};
@if(BINDLESS_MATERIALS) @group(2) @binding(0) var bindless_textures: binding_array<texture_2d<f32>>;
@if(BINDLESS_MATERIALS) @group(2) @binding(1) var bindless_samplers: binding_array<sampler>;
@if(BINDLESS_MATERIALS) @group(2) @binding(2) var<storage, read> bindless_material_slots: array<BindlessLeanSlots>;

@if(!BINDLESS_MATERIALS) @group(2) @binding(0) var base_image: texture_2d<f32>;
@if(!BINDLESS_MATERIALS) @group(2) @binding(1) var base_sampler: sampler;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(2) var metal_rough_image: texture_2d<f32>;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(3) var metal_rough_sampler: sampler;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(4) var normal_image: texture_2d<f32>;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(5) var normal_sampler: sampler;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(6) var occlusion_image: texture_2d<f32>;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(7) var occlusion_sampler: sampler;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(8) var emissive_image: texture_2d<f32>;
@if(PBR_LIT && !BINDLESS_MATERIALS)
@group(2) @binding(9) var emissive_sampler: sampler;
@if(PBR_FULL)
@group(2) @binding(10) var layer_scalars: texture_2d_array<u32>;
@if(PBR_FULL)
@group(2) @binding(14) var coat_normal_image: texture_2d<f32>;
@if(PBR_FULL)
@group(2) @binding(15) var coat_normal_sampler: sampler;
@if(PBR_FULL)
@group(2) @binding(16) var sheen_image: texture_2d<f32>;
@if(PBR_FULL)
@group(2) @binding(17) var sheen_sampler: sampler;

const DIRECTIONAL: u32 = 0u;
const SPOT: u32 = 2u;
const REFLECTED_TRANSFORM: u32 = 2u;
const REFLECTED_SKIN: u32 = 8u;
const NO_SHADOW_RECEIVER: u32 = 16u;
const USES_SCENE_COLOR: u32 = 32u;
const CUTAWAY_FLOOR_RECEIVER: u32 = 1u << 10u;
const CUTAWAY_SIGHTLINE_RECEIVER: u32 = 1u << 11u;

struct Vertex {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
    @location(5) color: vec4<f32>,
    @location(6) joint_indices: vec4<u32>,
    @location(7) weights: vec4<f32>,
};
