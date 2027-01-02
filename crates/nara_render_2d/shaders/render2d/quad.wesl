import package::core::global_shader_params::GlobalShaderParams;
import package::render2d::vertex_output::VertexOutput;
@if(DISPLACED) import package::render2d::mesh_vertex::{MeshInput, project_mesh};
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) import package::render2d::illumination::{lighting_draw, nara_2d_surface_illumination, nara_mask_channel};
import package::core::color::linear_to_srgb;
import package::render2d::atlas::atlas_texel_centers;
@if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS)) import package::render2d::normal_basis::{axis_scale, tangent_frame};
@if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS)) import package::render2d::lighting_data::lighting;

@group(0) @binding(0)
var sprite_texture: texture_2d<f32>;

@group(0) @binding(1)
var sprite_sampler: sampler;

@if(TWO_COLOR && CLIP_MASK) @group(1) @binding(0)
var nara_clip_mask: texture_2d<f32>;

@if(NORMAL_LIGHTING) @group(3) @binding(6) var nara_normal_map: texture_2d<f32>;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(9) var nara_specular_roughness_map: texture_2d<f32>;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(12) var nara_light_mask_map: texture_2d<f32>;

override nara_alpha_masked: bool = false;
@if(STOCK_TEXTURE_ALPHA) override nara_premultiplied_texture: bool = false;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) override nara_surface_premultiplied: bool = false;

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
    _reserved0: u32,
    frame: vec2<u32>,
    fixed_tick: vec2<u32>,
    real_period: vec2<u32>,
    virtual_period: vec2<u32>,
    fixed_period: vec2<u32>,
    _reserved1: vec2<u32>,
    virtual_frame: vec2<u32>,
    fixed_steps: u32,
    _reserved2: u32,
    globals: GlobalShaderParams,
};

@group(2) @binding(0)
var<uniform> nara_view: NaraView;

@if(DISPLACED) @vertex
fn vs_mesh(input: MeshInput) -> VertexOutput {
    return project_mesh(input);
}

@if(TWO_COLOR) @vertex
fn vs_dynamic(
    @location(0) position: vec2f,
    @location(1) uv: vec2f,
    @location(2) light: vec4f,
    @location(3) dark: vec4f,
    @location(4) x: vec2f,
    @location(5) y: vec2f,
    @location(6) origin: vec2f,
    @location(7) world_axes: vec4f,
    @location(8) bounds: vec4f,
    @location(9) flags: vec2u,
    @if(CLIP_MASK) @location(10) mask_bounds: vec4f,
) -> VertexOutput {
    var output: VertexOutput;
    output.position = vec4f(x * position.x + y * position.y + origin, 0.0, 1.0);
    output.uv = uv;
    output.color = light;
    let two_color = (flags.x & 1u) != 0u;
    @if(CLIP_MASK) {
        let mask_enabled = (flags.x & 2u) != 0u;
        let mask_invert = (flags.x & 4u) != 0u;
        let mask_local_bounds = (flags.x & 8u) != 0u;
        let mask_mode = select(0.0, select(1.0, -1.0, mask_invert), mask_enabled);
        output.dark_color = vec4f(select(vec3f(0.0), dark.rgb, two_color), mask_mode);
        var mask_uv = uv;
        if mask_local_bounds {
            let span = max(mask_bounds.zw - mask_bounds.xy, vec2f(1e-6));
            mask_uv = vec2f(
                (position.x - mask_bounds.x) / span.x,
                (mask_bounds.w - position.y) / span.y,
            );
        }
        output.mask_and_tangent_uv = vec4f(mask_uv, uv - 0.5);
    }
    @else {
        output.dark_color = select(vec4f(0.0), dark, two_color);
    }
    output.surface_atlas_bounds = select(vec4f(0.0), bounds, any(bounds != vec4f(0.0, 0.0, 1.0, 1.0)));
    @if(NORMAL_LIGHTING) {
        let basis = tangent_frame(world_axes.xy, world_axes.zw, vec3f(1.0, 0.0, 1.0));
        @if(!CLIP_MASK) {
            output.tangent_uv = uv - 0.5;
        }
        output.normal_basis = vec4f(basis, 1.0);
        output.normal_encoding = flags.y;
        output.normal_uv_bounds = bounds;
    }
    return output;
}

@if(!SKINNED && !DISPLACED && !TWO_COLOR) @vertex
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
    @location(9) cutoff: f32,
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
    output.cutoff = cutoff;
    let corner = corners[vertex_index];
    let local_uv = vec2<f32>((corner.x + 1.0) * 0.5, (1.0 - corner.y) * 0.5);
    output.position = vec4<f32>(center + x_axis * corner.x + y_axis * corner.y, 0.0, 1.0);
    output.color = color;
    output.uv = uv_min + local_uv * uv_size;
    @if(NORMAL_LIGHTING) {
        output.normal_basis = normal_basis;
        output.normal_encoding = normal_encoding;
        output.normal_uv_bounds = normal_uv_bounds;
        output.surface_atlas_bounds = select(
            vec4f(0.0),
            normal_uv_bounds,
            any(normal_uv_bounds != vec4f(0.0, 0.0, 1.0, 1.0)),
        );
    }
    @else {
        let uv_end = uv_min + uv_size;
        let min_uv = min(uv_min, uv_end);
        let max_uv = max(uv_min, uv_end);
        output.surface_atlas_bounds = select(
            vec4f(0.0),
            vec4f(min_uv, max_uv),
            any(min_uv != vec2f(0.0)) || any(max_uv != vec2f(1.0)),
        );
    }
    return output;
}

@if(TWO_COLOR)
fn nara_material_color(input: VertexOutput, replace_coverage: bool) -> vec4f {
    let texel = textureSample(sprite_texture, sprite_sampler, input.uv);
    // Complement in the texture's encoding, then apply each coverage exactly once.
    let complement = select(1.0, texel.a, nara_premultiplied_texture) - texel.rgb;
    let tinted = texel.rgb * input.color.rgb + complement * input.dark_color.rgb;
    let alpha = texel.a * input.color.a;
    var color = vec4f(tinted * select(alpha, input.color.a, nara_premultiplied_texture), alpha);
    @if(CLIP_MASK) {
        let mask_mode = input.dark_color.a;
        if mask_mode != 0.0 {
            let mask_uv = input.mask_and_tangent_uv.xy;
            let in_bounds = all(mask_uv >= vec2f(0.0)) && all(mask_uv <= vec2f(1.0));
            let sampled_mask = select(
                0.0,
                textureSampleLevel(nara_clip_mask, sprite_sampler, mask_uv, 0.0).a,
                in_bounds,
            );
            let mask_coverage = select(sampled_mask, 1.0 - sampled_mask, mask_mode < 0.0);
            color *= mask_coverage;
        }
    }
    return color;
}

// Fragment-local viewport coordinates for custom hooks. Keep mesh UVs independent.
@if(!STOCK_TEXTURE_ALPHA) var<private> nara_screen_uv: vec2f;

// Coverage is data. Undo the sRGB transfer per texel before interpolating.
fn glyph_encoded_texel(pos: vec2i, channel: u32) -> f32 {
    let decoded = textureLoad(sprite_texture, pos, 0).rgb;
    return round(linear_to_srgb(decoded)[channel] * 255.0) / 255.0;
}

fn glyph_encoded_sample(pos: vec2f, last: vec2f, channel: u32, nearest: bool) -> f32 {
    if nearest { return glyph_encoded_texel(vec2i(floor(pos + 0.5)), channel); }
    let lo = vec2i(floor(pos));
    let hi = min(lo + 1, vec2i(last));
    let t = fract(pos);
    return mix(mix(glyph_encoded_texel(lo, channel), glyph_encoded_texel(vec2i(hi.x,lo.y), channel), t.x),
               mix(glyph_encoded_texel(vec2i(lo.x,hi.y), channel), glyph_encoded_texel(hi, channel), t.x), t.y);
}

@if(!TWO_COLOR)
fn nara_material_color(input: VertexOutput, replace_coverage: bool) -> vec4<f32> {
    var sampled = textureSample(sprite_texture, sprite_sampler, input.uv);
    let uv_width = max(fwidth(input.uv), vec2f(1e-6));
    if input.cutoff < 0.0 {
        let bits = u32(-input.cutoff) - 1u;
        let channel = bits & 3u;
        let extent = vec2f(textureDimensions(sprite_texture));
        // Never interpolate coverage from an adjacent glyph, including at 8x zoom.
        let bounds = input.surface_atlas_bounds;
        let centers = atlas_texel_centers(select(vec4f(0.0, 0.0, 1.0, 1.0), bounds, all(bounds.zw > bounds.xy)), extent);
        let pos = clamp(input.uv * extent - 0.5, centers.xy, centers.zw);
        var sd: f32;
        if (bits & 4u) != 0u {
            let filter_bit = select(8u, 16u, any(uv_width * extent > vec2f(1.0)));
            sd = glyph_encoded_sample(pos, centers.zw, channel, (bits & filter_bit) != 0u);
        } else {
            sd = textureSampleLevel(sprite_texture, sprite_sampler, (pos + 0.5) / extent, 0.0)[channel];
        }
        let range_q6 = bits >> 5u;
        if range_q6 != 0u {
            let unit_range = vec2f(f32(range_q6) / 64.0) / extent;
            let screen_px_range = max(0.5 * dot(unit_range, 1.0 / uv_width), 1.0);
            sd = clamp(screen_px_range * (sd - 0.5) + 0.5, 0.0, 1.0);
        }
        sampled = vec4f(1.0, 1.0, 1.0, sd);
    }
    @if(STOCK_TEXTURE_ALPHA) if nara_premultiplied_texture {
        if replace_coverage {
            sampled = vec4(select(vec3f(0.0), sampled.rgb / max(sampled.a, 1e-20), sampled.a > 0.0), sampled.a);
        } else {
            // RGB already includes sampled coverage. Only the tint adds new coverage.
            sampled = vec4(sampled.rgb * input.color.a, sampled.a);
        }
    }
    @if(!STOCK_TEXTURE_ALPHA) {
        nara_screen_uv = (input.position.xy - nara_view.viewport.xy) / max(nara_view.viewport.zw, vec2f(1.0));
    }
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
    let centers = atlas_texel_centers(bounds, extent);
    let position = clamp(input.uv * extent - 0.5, centers.xy, centers.zw);
    if input.normal_encoding == 2u {
        // Decode each texel before filtering so the sampler's sRGB conversion cannot bias
        // interpolation. Clamp the upper tap too, including when the weight is zero.
        let low = vec2<i32>(floor(position));
        let high = min(low + vec2(1), vec2<i32>(centers.zw));
        let weight = fract(position);
        let top = mix(nara_load_srgb_normal(low), nara_load_srgb_normal(vec2(high.x, low.y)), weight.x);
        let bottom = mix(nara_load_srgb_normal(vec2(low.x, high.y)), nara_load_srgb_normal(high), weight.x);
        return mix(top, bottom, weight.y);
    }
    // Atlas mip levels may already contain texels blended across frame boundaries.
    let encoded = textureSampleLevel(nara_normal_map, sprite_sampler, (position + 0.5) / extent, 0.0).rgb;
    return encoded * 2.0 - 1.0;
}

@if(NORMAL_LIGHTING && (SKINNED || DISPLACED || MESH_NORMALS))
fn nara_mesh_normal_basis(input: VertexOutput) -> vec3f {
    let dp_x = lighting.clip_to_world[0].xy * (2.0 / lighting.viewport.z);
    let dp_y = lighting.clip_to_world[1].xy * (-2.0 / lighting.viewport.w);
    @if(TWO_COLOR && CLIP_MASK) let tangent_uv = input.mask_and_tangent_uv.zw;
    @else let tangent_uv = input.tangent_uv;
    let centered = abs(tangent_uv) < abs(input.uv);
    let uv_x = select(dpdx(input.uv), dpdx(tangent_uv), centered);
    let uv_y = select(dpdy(input.uv), dpdy(tangent_uv), centered);
    let du = vec2f(uv_x.x, uv_y.x);
    let dv = vec2f(uv_x.y, uv_y.y);
    let du_scale = axis_scale(du);
    let dv_scale = axis_scale(dv);
    let fallback = tangent_frame(
        input.normal_basis.xy,
        vec2f(-input.normal_basis.y, input.normal_basis.x) * input.normal_basis.z,
        vec3f(1.0, 0.0, 1.0),
    );
    if du_scale > 0.0 && du_scale <= 3.402823e38 && dv_scale > 0.0 && dv_scale <= 3.402823e38 {
        let scaled_u = du / du_scale;
        let scaled_v = dv / dv_scale;
        let determinant = scaled_u.x * scaled_v.y - scaled_u.y * scaled_v.x;
        if determinant != 0.0 {
            let orientation = sign(determinant);
            let tangent = orientation * (dp_x * scaled_v.y - dp_y * scaled_v.x);
            let bitangent = orientation * (dp_x * scaled_u.y - dp_y * scaled_u.x);
            let scale = vec2f(axis_scale(tangent), axis_scale(bitangent));
            if all(scale > vec2f(0.0)) && all(scale <= vec2f(3.402823e38)) {
                let t = tangent / scale.x;
                let b = bitangent / scale.y;
                let area = t.x * b.y - t.y * b.x;
                if abs(area) > 0.0 {
                    return tangent_frame(t, b, fallback);
                }
            }
        }
    }
    return fallback;
}

@if(NORMAL_LIGHTING)
fn nara_surface_normal(input: VertexOutput) -> vec3f {
    var mapped = nara_sample_normal(input);
    // Treat the neutral texel's quantized tangent components as exactly zero.
    mapped = vec3(select(mapped.xy, vec2(0.0), abs(mapped.xy) <= vec2(0.00393)), mapped.z);
    if input.normal_encoding == 1u {
        // BC5 stores only the two tangent components of an upper-hemisphere normal.
        mapped.z = sqrt(max(0.0, 1.0 - dot(mapped.xy, mapped.xy)));
    }
    let scale = min(input.normal_basis.w * lighting_draw.surface.z, 3.402823466e38);
    let scaled = vec3(mapped.xy * scale, mapped.z);
    let magnitude = max(max(abs(scaled.x), abs(scaled.y)), abs(scaled.z));
    var tangent_normal = vec3(0.0, 0.0, 1.0);
    if magnitude > 0.0 {
        tangent_normal = normalize(scaled / magnitude);
    }
    var basis = input.normal_basis.xyz;
    @if(SKINNED || DISPLACED || MESH_NORMALS) { basis = nara_mesh_normal_basis(input); }
    let bitangent = vec2(-basis.y, basis.x) * basis.z;
    return vec3(basis.xy * tangent_normal.x + bitangent * tangent_normal.y, tangent_normal.z);
}

@if(NORMAL_LIGHTING || FORWARD_LIGHTING)
fn nara_sample_surface_map(map: texture_2d<f32>, input: VertexOutput) -> vec4f {
    let dx = dpdx(input.uv);
    let dy = dpdy(input.uv);
    let bounds = input.surface_atlas_bounds;
    if all(bounds.zw > bounds.xy) {
        let extent = vec2f(textureDimensions(map));
        let centers = atlas_texel_centers(bounds, extent);
        let position = clamp(input.uv * extent - 0.5, centers.xy, centers.zw);
        return textureSampleLevel(map, sprite_sampler, (position + 0.5) / extent, 0.0);
    }
    return textureSampleGrad(map, sprite_sampler, input.uv, dx, dy);
}

@if(NORMAL_LIGHTING || FORWARD_LIGHTING)
fn nara_surface_lit_color(input: VertexOutput, replace_coverage: bool) -> vec4f {
    let color = nara_material_color(input, replace_coverage);
    let specular_map = nara_sample_surface_map(nara_specular_roughness_map, input);
    let mask = nara_sample_surface_map(nara_light_mask_map, input);
    // Straight and additive blend states apply source alpha. Premultiplied blending
    // expects the shader to include that coverage on newly added radiance.
    let coverage = select(1.0, color.a, nara_surface_premultiplied && !replace_coverage);
    let specular = lighting_draw.specular.rgb * specular_map.rgb * coverage;
    let roughness = clamp(lighting_draw.surface.w * specular_map.a, 0.05, 1.0);
    let emission = lighting_draw.emission.rgb * nara_mask_channel(mask, u32(lighting_draw.emission.w)) * coverage;
    @if(NORMAL_LIGHTING) let normal = nara_surface_normal(input);
    @else let normal = vec3f(0.0, 0.0, 1.0);
    @if(NORMAL_LIGHTING) let has_normal = true;
    @else let has_normal = false;
    let lit = nara_2d_surface_illumination(input.position.xy, color.rgb, normal, has_normal, specular, roughness, mask);
    return vec4(clamp(lit + emission, vec3f(-65504.0), vec3f(65504.0)), color.a);
}

@fragment
fn fs_opaque(input: VertexOutput) -> @location(0) vec4<f32> {
    @if(NORMAL_LIGHTING || FORWARD_LIGHTING) return vec4(nara_surface_lit_color(input, true).rgb, 1.0);
    @else return vec4(nara_material_color(input, true).rgb, 1.0);
}

@if(TWO_COLOR) @fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4f {
    @if(NORMAL_LIGHTING || FORWARD_LIGHTING) return nara_surface_lit_color(input, false);
    @else return nara_material_color(input, false);
}

@if(!TWO_COLOR) @fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    @if(NORMAL_LIGHTING || FORWARD_LIGHTING) return nara_apply_coverage(nara_surface_lit_color(input, nara_alpha_masked), input.cutoff);
    @else return nara_apply_coverage(nara_material_color(input, nara_alpha_masked), input.cutoff);
}

fn nara_apply_coverage(color: vec4<f32>, cutoff: f32) -> vec4<f32> {
    if nara_alpha_masked {
        if color.a < cutoff {
            discard;
        }
        return vec4(color.rgb, 1.0);
    }
    return color;
}

@if(NORMAL_LIGHTING) @fragment
fn fs_coverage_opaque(input: VertexOutput) -> @location(0) vec4<f32> {
    return vec4(nara_material_color(input, true).rgb, 1.0);
}

@if(NORMAL_LIGHTING && !TWO_COLOR) @fragment
fn fs_coverage_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return nara_apply_coverage(nara_material_color(input, nara_alpha_masked), input.cutoff);
}

fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
    return sampled * tint;
}
