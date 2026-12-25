struct MToonParams {
    base_color: vec4<f32>,
    shade_color_shift: vec4<f32>,
    shading_params: vec4<f32>,
    emissive_normal: vec4<f32>,
    matcap_color: vec4<f32>,
    rim_color_power: vec4<f32>,
    rim_outline_params: vec4<f32>,
    outline_color: vec4<f32>,
    uv_animation: vec4<f32>,
    flags: vec4<u32>,
    uv_offset_scale: array<vec4<f32>, 8>,
    uv_rotations: array<vec4<f32>, 2>,
};

const MTOON_SLOT_BASE: u32 = 0u;
const MTOON_SLOT_SHADE: u32 = 1u;
const MTOON_SLOT_NORMAL: u32 = 2u;
const MTOON_SLOT_EMISSIVE: u32 = 3u;
const MTOON_SLOT_RIM: u32 = 4u;
const MTOON_SLOT_SHADING_SHIFT: u32 = 5u;
const MTOON_SLOT_UV_ANIM_MASK: u32 = 6u;
const MTOON_SLOT_OUTLINE_WIDTH: u32 = 7u;

const MTOON_DERIVATIVE_TANGENT: u32 = 1u;
const MTOON_HAS_NORMAL_MAP: u32 = 2u;
const MTOON_NORMAL_TWO_CHANNEL: u32 = 4u;
const MTOON_HAS_MATCAP_TEX: u32 = 8u;
const MTOON_HAS_SHADING_SHIFT_TEX: u32 = 16u;
const MTOON_HAS_UV_ANIM_MASK_TEX: u32 = 32u;
const MTOON_HAS_OUTLINE_WIDTH_TEX: u32 = 64u;

const MTOON_OUTLINE_NONE: u32 = 0u;
const MTOON_OUTLINE_WORLD: u32 = 1u;
const MTOON_OUTLINE_SCREEN: u32 = 2u;

// Group 2 bindings 0..1 (base_image, base_sampler) and 4..5 (normal_image, normal_sampler)
// are imported from package::pbr::bindings.
@group(2) @binding(2) var mtoon_shade_image: texture_2d<f32>;
@group(2) @binding(3) var mtoon_shade_sampler: sampler;
@group(2) @binding(6) var mtoon_emissive_image: texture_2d<f32>;
@group(2) @binding(7) var mtoon_emissive_sampler: sampler;
@group(2) @binding(8) var mtoon_matcap_image: texture_2d<f32>;
@group(2) @binding(9) var mtoon_matcap_sampler: sampler;
@group(2) @binding(10) var mtoon_rim_image: texture_2d<f32>;
@group(2) @binding(11) var mtoon_rim_sampler: sampler;
@group(2) @binding(12) var mtoon_shading_shift_image: texture_2d<f32>;
@group(2) @binding(13) var mtoon_shading_shift_sampler: sampler;
@group(2) @binding(14) var mtoon_uv_anim_mask_image: texture_2d<f32>;
@group(2) @binding(15) var mtoon_uv_anim_mask_sampler: sampler;

// Vertex-only bindings for inverted-hull outline extrusion (0 fragment slots).
@if(MTOON_OUTLINE)
@group(2) @binding(16) var outline_width_image: texture_2d<f32>;
@if(MTOON_OUTLINE)
@group(2) @binding(17) var outline_width_sampler: sampler;

@group(2) @binding(18) var<uniform> mtoon: MToonParams;
