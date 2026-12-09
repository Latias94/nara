import package::render2d::vertex_output::VertexOutput;
@if(NORMAL_LIGHTING) import package::render2d::illumination::nara_2d_illumination;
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
    return output;
}

@if(NORMAL_LIGHTING)
fn nara_normal_material_color(input: VertexOutput) -> vec4<f32> {
    let sampled = textureSample(sprite_texture, sprite_sampler, input.uv);
    return material_fragment(sampled, input.color, input.uv);
}

@if(NORMAL_LIGHTING)
fn nara_normal_lit_color(input: VertexOutput, opaque: bool) -> vec4<f32> {
    var encoded = textureSample(nara_normal_map, sprite_sampler, input.uv).rgb;
    if input.normal_encoding == 2u {
        // Prefer linear-authored maps. Recover encoded normals for sRGB image products.
        encoded = linear_to_srgb(encoded);
    }
    var mapped = clamp(encoded, vec3(0.0), vec3(1.0)) * 2.0 - 1.0;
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
    let tangent = input.normal_basis.xy;
    let bitangent = vec2(-tangent.y, tangent.x) * input.normal_basis.z;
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
        return vec4(material_fragment(sampled, input.color, input.uv).rgb, 1.0);
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    @if(NORMAL_LIGHTING) return nara_normal_lit_color(input, false);
    @if(!NORMAL_LIGHTING) {
        let sampled = textureSample(sprite_texture, sprite_sampler, input.uv);
        return material_fragment(sampled, input.color, input.uv);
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
