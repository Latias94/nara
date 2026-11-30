struct ViewFog {
    color_mode: vec4<f32>,
    profile: vec4<f32>,
    sun_color: vec4<f32>,
    sun_direction: vec4<f32>,
    near_center: vec4<f32>,
};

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
};

struct Light {
    position_range: vec4<f32>,
    direction_outer: vec4<f32>,
    radiance: vec3<f32>,
    kind: u32,
    inner: f32,
    shadow_base: u32,
    shadow_outer_angle: f32,
    padding: u32,
};

struct LocalShadowTile {
    world_to_clip: mat4x4<f32>,
    atlas_rect: vec4<u32>,
};

struct DrawData {
    world_from_local: mat4x4<f32>,
    normal_from_local: mat4x4<f32>,
    base_color: vec4<f32>,
    emissive_cutoff: vec4<f32>,
    surface: vec4<f32>,
    skin_offset: u32,
    skin_count: u32,
    uv_mask: u32,
    flags: u32,
};

@group(0) @binding(0) var<uniform> view: ViewData;
@group(0) @binding(1) var<storage, read> lights: array<Light>;
@group(0) @binding(2) var sky_image: texture_2d<f32>;
@group(0) @binding(3) var sky_sampler: sampler;
@group(0) @binding(4) var shadow_map: texture_depth_2d_array;
@group(0) @binding(5) var shadow_sampler: sampler_comparison;
@group(0) @binding(6) var<uniform> shadow_camera: mat4x4<f32>;
@group(0) @binding(7) var local_shadow_atlas: texture_depth_2d;
@group(0) @binding(8) var<storage, read> local_shadow_tiles: array<LocalShadowTile>;

@group(1) @binding(0) var<storage, read> draws: array<DrawData>;
@group(1) @binding(1) var<storage, read> joints: array<mat4x4<f32>>;
@group(1) @binding(2) var<storage, read> instance_draws: array<u32>;

@group(2) @binding(0) var base_image: texture_2d<f32>;
@group(2) @binding(1) var base_sampler: sampler;
@group(2) @binding(2) var metal_rough_image: texture_2d<f32>;
@group(2) @binding(3) var metal_rough_sampler: sampler;
@group(2) @binding(4) var normal_image: texture_2d<f32>;
@group(2) @binding(5) var normal_sampler: sampler;
@group(2) @binding(6) var occlusion_image: texture_2d<f32>;
@group(2) @binding(7) var occlusion_sampler: sampler;
@group(2) @binding(8) var emissive_image: texture_2d<f32>;
@group(2) @binding(9) var emissive_sampler: sampler;

const DIRECTIONAL: u32 = 0u;
const SPOT: u32 = 2u;
const HAS_NORMAL_MAP: u32 = 1u;
const REFLECTED_TRANSFORM: u32 = 2u;
const TWO_CHANNEL_NORMAL_MAP: u32 = 4u;
const REFLECTED_SKIN: u32 = 8u;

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
