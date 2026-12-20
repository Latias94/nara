const TILE_WIDTH = 16u;
const WORDS_PER_TILE = 32u;

struct LocalLight {
    position: vec2<f32>,
    radius: f32,
    // Negative disables shadow marching. Zero is a hard shadow.
    source_radius: f32,
    radiance: vec3<f32>,
    _padding: f32,
    // World-space direction followed by the inner and outer half-angle cosines.
    cone: vec4<f32>,
};

struct DirectionalLight {
    to_source: vec2f,
    distance: f32,
    angular_slope: f32,
    radiance: vec3f,
    _padding: f32,
    normal_direction: vec4f,
};

struct Lighting {
    clip_to_world: mat3x3<f32>,
    world_to_clip: mat3x3<f32>,
    viewport: vec4<f32>,
    field: vec4<f32>, // world-space minimum and texel size
    ambient: vec3<f32>,
    light_count: u32,
    field_extent: vec2<u32>,
    directional_count: u32,
    _padding: u32,
    directional: array<DirectionalLight, 8>,
};

@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(1) var<uniform> lighting: Lighting;
@else @group(0) @binding(1) var<uniform> lighting: Lighting;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(3) var<storage, read> lights: array<LocalLight>;
@else @group(0) @binding(3) var<storage, read> lights: array<LocalLight>;

fn tile_columns() -> u32 {
    return (u32(lighting.viewport.z) + TILE_WIDTH - 1u) / TILE_WIDTH;
}
