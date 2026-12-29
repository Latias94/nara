const TILE_WIDTH = 16u;
const WORDS_PER_TILE = 32u;

struct DirectLight {
    // For directionals, position is a unit vector toward the source, radius is the shadow
    // distance, and source_radius is the slope of the aperture. A negative aperture disables rays.
    position: vec2f,
    radius: f32,
    source_radius: f32,
    radiance: vec3f,
    height: f32,
    // Spot direction and cone cosines, or the directional light's 3D unit vector.
    cone: vec4f,
    // Receiver mask, caster mask, sort index, packed blend mode and mask channel.
    influence: vec4u,
    // Inclusive Z bounds, falloff exponent and Mix weight.
    falloff: vec4f,
    cookie_rect: vec4u,
    cookie_uv: vec4f,
    cookie_basis: vec4f,
};

struct Lighting {
    clip_to_world: mat3x3f,
    world_to_clip: mat3x3f,
    viewport: vec4f,
    field: vec4f, // world-space minimum and texel size
    ambient: vec3f,
    light_count: u32,
    field_extent: vec2u,
    directional_count: u32,
    gi_intensity: f32,
    snap: vec4f, // world-space origin, cell size, GI directional response
};

@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(1) var<uniform> lighting: Lighting;
@else @group(0) @binding(1) var<uniform> lighting: Lighting;

@if(RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING)) @group(3) @binding(3) var light_records: texture_2d<u32>;
@elif(RASTER_LIGHTING) @group(0) @binding(3) var light_records: texture_2d<u32>;
@elif(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(3) var<storage, read> lights: array<DirectLight>;
@else @group(0) @binding(3) var<storage, read> lights: array<DirectLight>;

@if(RASTER_LIGHTING)
fn light_texel(column: i32, index: u32) -> vec4u {
    return textureLoad(light_records, vec2i(column, i32(index)), 0);
}

fn read_light(index: u32) -> DirectLight {
    @if(RASTER_LIGHTING) {
        let shape = bitcast<vec4f>(light_texel(0, index));
        let color_height = bitcast<vec4f>(light_texel(1, index));
        return DirectLight(shape.xy, shape.z, shape.w, color_height.rgb, color_height.w,
            bitcast<vec4f>(light_texel(2, index)), light_texel(3, index),
            bitcast<vec4f>(light_texel(4, index)), light_texel(5, index),
            bitcast<vec4f>(light_texel(6, index)), bitcast<vec4f>(light_texel(7, index)));
    }
    @else return lights[index];
}

fn tile_columns() -> u32 {
    return (u32(lighting.viewport.z) + TILE_WIDTH - 1u) / TILE_WIDTH;
}
