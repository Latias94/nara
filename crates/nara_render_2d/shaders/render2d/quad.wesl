import package::render2d::vertex_output::VertexOutput;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) import package::render2d::illumination::nara_2d_illumination;
@if(NORMAL_LIGHTING) import package::core::color::linear_to_srgb;

@group(0) @binding(0)
var sprite_texture: texture_2d<f32>;

@group(0) @binding(1)
var sprite_sampler: sampler;

@if(NORMAL_LIGHTING) @group(3) @binding(6) var nara_normal_map: texture_2d<f32>;

const NARA_TIME_PERIOD_SECONDS: f32 = 3600.0;

struct NaraView {
    world_to_clip: mat3x3<f32>,
    clip_to_world: mat3x3<f32>,
    viewport: vec4<f32>,
    real_elapsed: f32,
    real_delta: f32,
    virtual_elapsed: f32,
    virtual_delta: f32,
    fixed_elapsed: f32,
    fixed_delta: f32,
    fixed_timestep: f32,
    interpolation_alpha: f32,
    time_scale: f32,
    clock_available: u32,
    paused: u32,
    spatial_interpolated: u32,
    frame: vec2<u32>,
    fixed_tick: vec2<u32>,
    real_period: vec2<u32>,
    virtual_period: vec2<u32>,
    fixed_period: vec2<u32>,
    _reserved0: vec2<u32>,
    virtual_frame: vec2<u32>,
    fixed_steps: u32,
    _reserved1: u32,
};

@group(2) @binding(0)
var<uniform> nara_view: NaraView;

@vertex
fn vs_main(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) center: vec2<f32>,
    @location(1) x_axis: vec2<f32>,
    @location(2) y_axis: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) uv_min: vec2<f32>,
    @location(5) uv_size: vec2<f32>,
    @if(NORMAL_LIGHTING) @location(6) normal_basis: vec4<f32>,
    @if(NORMAL_LIGHTING) @location(7) normal_encoding: u32,
    @if(NORMAL_LIGHTING) @location(8) normal_uv_bounds: vec4<f32>,
) -> VertexOutput {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(1.0, 1.0),
    );

    var output: VertexOutput;
    let corner = corners[vertex_index];
    let local_uv = vec2<f32>((corner.x + 1.0) * 0.5, (1.0 - corner.y) * 0.5);
    output.position = vec4<f32>(center + x_axis * corner.x + y_axis * corner.y, 0.0, 1.0);
    output.color = color;
    output.uv = uv_min + local_uv * uv_size;
    @if(NORMAL_LIGHTING) output.normal_basis = normal_basis;
    @if(NORMAL_LIGHTING) output.normal_encoding = normal_encoding;
    @if(NORMAL_LIGHTING) output.normal_uv_bounds = normal_uv_bounds;
    return output;
}

@if(NORMAL_LIGHTING)
fn nara_normal_material_color(input: VertexOutput) -> vec4<f32> {
    let sampled = textureSample(sprite_texture, sprite_sampler, input.uv);
    return material_fragment(sampled, input.color, input.uv);
}

@if(NORMAL_LIGHTING)
fn nara_load_srgb_normal(texel: vec2<i32>) -> vec3<f32> {
    let encoded = round(linear_to_srgb(textureLoad(nara_normal_map, texel, 0).rgb) * 255.0) / 255.0;
    return encoded * 2.0 - 1.0;
}

@if(NORMAL_LIGHTING)
fn nara_sample_normal(input: VertexOutput) -> vec3<f32> {
    // Compute gradients in uniform control flow for the hardware-filtered full image path.
    let dx = dpdx(input.uv);
    let dy = dpdy(input.uv);
    let bounds = input.normal_uv_bounds;
    let atlased = any(bounds != vec4(0.0, 0.0, 1.0, 1.0));
    if input.normal_encoding != 2u && !atlased {
        let encoded = textureSampleGrad(nara_normal_map, sprite_sampler, input.uv, dx, dy).rgb;
        return encoded * 2.0 - 1.0;
    }

    let extent = vec2<f32>(textureDimensions(nara_normal_map));
    // Keep only base texel centers inside the frame. For a sub-texel region (including a
    // 1x1 fallback view of a larger atlas), use the texel nearest the region's midpoint.
    let midpoint = clamp(floor((bounds.xy + bounds.zw) * 0.5 * extent), vec2(0.0), extent - 1.0);
    let first = max(min(ceil(bounds.xy * extent - 0.5), midpoint), vec2(0.0));
    let last = min(max(floor(bounds.zw * extent - 0.5), midpoint), extent - 1.0);
    let position = clamp(input.uv * extent - 0.5, first, last);
    if input.normal_encoding == 2u {
        // Decode each texel before filtering so the sampler's sRGB conversion cannot bias
        // interpolation. Clamp the upper tap too, including when the weight is zero.
        let low = vec2<i32>(floor(position));
        let high = min(low + vec2(1), vec2<i32>(last));
        let weight = fract(position);
        let top = mix(nara_load_srgb_normal(low), nara_load_srgb_normal(vec2(high.x, low.y)), weight.x);
        let bottom = mix(nara_load_srgb_normal(vec2(low.x, high.y)), nara_load_srgb_normal(high), weight.x);
        return mix(top, bottom, weight.y);
    }
    // Atlas mip levels may already contain texels blended across frame boundaries.
    let encoded = textureSampleLevel(nara_normal_map, sprite_sampler, (position + 0.5) / extent, 0.0).rgb;
    return encoded * 2.0 - 1.0;
}

@if(NORMAL_LIGHTING)
fn nara_normal_lit_color(input: VertexOutput, opaque: bool) -> vec4<f32> {
    var mapped = nara_sample_normal(input);
    // Treat the neutral texel's quantized tangent components as exactly zero.
    mapped = vec3(select(mapped.xy, vec2(0.0), abs(mapped.xy) <= vec2(0.00393)), mapped.z);
    if input.normal_encoding == 1u {
        // BC5 stores only the two tangent components of an upper-hemisphere normal.
        mapped.z = sqrt(max(0.0, 1.0 - dot(mapped.xy, mapped.xy)));
    }
    let scaled = vec3(mapped.xy * input.normal_basis.w, mapped.z);
    let magnitude = max(max(abs(scaled.x), abs(scaled.y)), abs(scaled.z));
    var tangent_normal = vec3(0.0, 0.0, 1.0);
    if magnitude > 0.0 {
        tangent_normal = normalize(scaled / magnitude);
    }
    var tangent = input.normal_basis.xy;
    var handedness = input.normal_basis.z;
    @if(SKINNED) {
        let length_squared = dot(tangent, tangent);
        tangent = select(vec2(1.0, 0.0), tangent * inverseSqrt(max(length_squared, 1e-12)), length_squared > 1e-12);
        handedness = select(1.0, -1.0, handedness < 0.0);
    }
    let bitangent = vec2(-tangent.y, tangent.x) * handedness;
    let world_normal = vec3(tangent * tangent_normal.x + bitangent * tangent_normal.y, tangent_normal.z);
    let color = nara_normal_material_color(input);
    let lit = color.rgb * nara_2d_illumination(input.position.xy, world_normal);
    return vec4(clamp(lit, vec3(-65504.0), vec3(65504.0)), select(color.a, 1.0, opaque));
}

@fragment
fn fs_opaque(input: VertexOutput) -> @location(0) vec4<f32> {
    @if(NORMAL_LIGHTING) return nara_normal_lit_color(input, true);
    @if(!NORMAL_LIGHTING) {
        let sampled = textureSample(sprite_texture, sprite_sampler, input.uv);
        let color = material_fragment(sampled, input.color, input.uv);
        @if(FORWARD_LIGHTING) return vec4(clamp(color.rgb * nara_2d_illumination(input.position.xy), vec3(-65504.0), vec3(65504.0)), 1.0);
        @else return vec4(color.rgb, 1.0);
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    @if(NORMAL_LIGHTING) return nara_normal_lit_color(input, false);
    @if(!NORMAL_LIGHTING) {
        let sampled = textureSample(sprite_texture, sprite_sampler, input.uv);
        let color = material_fragment(sampled, input.color, input.uv);
        @if(FORWARD_LIGHTING) return vec4(clamp(color.rgb * nara_2d_illumination(input.position.xy), vec3(-65504.0), vec3(65504.0)), color.a);
        @else return color;
    }
}

@if(NORMAL_LIGHTING) @fragment
fn fs_coverage_opaque(input: VertexOutput) -> @location(0) vec4<f32> {
    return vec4(nara_normal_material_color(input).rgb, 1.0);
}

@if(NORMAL_LIGHTING) @fragment
fn fs_coverage_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return nara_normal_material_color(input);
}

fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
    return sampled * tint;
}
