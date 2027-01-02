import package::core::math::unit;
import package::pbr::bindings::{
    CUTAWAY_FLOOR_RECEIVER, CUTAWAY_SIGHTLINE_RECEIVER, STRAIGHT_BLEND_OUTPUT, draws, view,
};
import package::pbr::numeric::hdr_output;
import package::pbr::vertex::{Varyings, toward_camera};

fn blend_output(color: vec4f, flags: u32) -> vec4f {
    if (flags & STRAIGHT_BLEND_OUTPUT) != 0u && color.a > 0.0 {
        return vec4f(hdr_output(color.rgb / color.a), color.a);
    }
    return vec4f(hdr_output(color.rgb), color.a);
}

fn coverage_threshold(pixel: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(floor(pixel), vec2f(0.06711056, 0.00583715))));
}

fn bayer_discard(pixel_xy: vec2f, loss: u32) {
    if loss > 0u {
        let pixel = vec2u(pixel_xy);
        let q = pixel.x ^ pixel.y;
        let bayer = ((q & 1u) << 5u)
            | ((pixel.y & 1u) << 4u)
            | ((q & 2u) << 2u)
            | ((pixel.y & 2u) << 1u)
            | ((q & 4u) >> 1u)
            | ((pixel.y & 4u) >> 2u);
        if ((bayer * 2u + 1u) * 65535u) / 128u < loss {
            discard;
        }
    }
}

// Shadow passes run LOD and occlusion fade without camera-specific tactical cutaway.
fn clip_lod_only(input: Varyings) {
    let draw = draws[input.draw_surface.x];
    let t = select(bitcast<f32>(draw.morph.w), input.indirect_lod_fade, input.indirect_lod_fade != 0.0);
    if t != 0.0 && ((coverage_threshold(input.position.xy) < abs(t)) == (t > 0.0)) {
        discard;
    }
    bayer_discard(input.position.xy, draw.flags >> 16u);
}

fn tactical_cutaway_loss(input: Varyings, flags: u32) -> u32 {
    let max_loss = view.cutaway_floor.z;
    if max_loss <= 0.0 || (flags & (CUTAWAY_FLOOR_RECEIVER | CUTAWAY_SIGHTLINE_RECEIVER)) == 0u {
        return 0u;
    }
    var peel = 0.0;
    if (flags & CUTAWAY_FLOOR_RECEIVER) != 0u && view.cutaway_floor.y > 0.0 {
        let t = clamp((input.relative.y - view.cutaway_floor.x) * view.cutaway_floor.y, 0.0, 1.0);
        peel = max(peel, t * t * (3.0 - 2.0 * t));
    }
    if (flags & CUTAWAY_SIGHTLINE_RECEIVER) != 0u
        && (view.cutaway_sightline.z > 0.0 || view.cutaway_sightline.w > 0.0)
    {
        let frag_depth = dot(input.relative, view.forward.xyz);
        let depth_delta = view.cutaway_floor.w - frag_depth;
        if depth_delta > 0.0 {
            let dist_px = length(input.position.xy - view.cutaway_sightline.xy);
            let inner = view.cutaway_sightline.z;
            let outer = max(inner + view.cutaway_sightline.w, inner + 1e-4);
            let radial = 1.0 - smoothstep(inner, outer, dist_px);
            let depth_gate = smoothstep(0.0, 0.25, depth_delta);
            peel = max(peel, radial * depth_gate);
        }
    }
    return u32(round(clamp(peel * max_loss, 0.0, 1.0) * 65535.0));
}

// Both levels use the same pixel mask. Depth, color, normal, motion and outline keep identical coverage.
fn clip_lod(input: Varyings) {
    let draw = draws[input.draw_surface.x];
    let t = select(bitcast<f32>(draw.morph.w), input.indirect_lod_fade, input.indirect_lod_fade != 0.0);
    if t != 0.0 && ((coverage_threshold(input.position.xy) < abs(t)) == (t > 0.0)) {
        discard;
    }
    let loss = max(draw.flags >> 16u, tactical_cutaway_loss(input, draw.flags));
    bayer_discard(input.position.xy, loss);
}

fn outline_color(input: Varyings, coverage: f32) -> vec4f {
    let packed = draws[input.draw_surface.x].outline_color;
    let color = unpack4x8unorm(select(packed, view.reflection_view.w, packed == 1u));
    let opacity = color.a * coverage;
    return vec4f(color.rgb * opacity, opacity);
}

// Fresnel-weighted rim + interior tint for occluded tactical unit X-Ray silhouettes.
fn xray_silhouette_color(input: Varyings, front: bool) -> vec4f {
    let params = draws[input.draw_surface.x].xray_params;
    let color = unpack4x8unorm(params.x);
    let rim_power = max(f32(params.y & 0xffffu) * (16.0 / 65535.0), 0.5);
    let fill_opacity = f32(params.y >> 16u) * (1.0 / 65535.0);
    let n = unit(input.normal * select(-1.0, 1.0, front), vec3f(0.0, 1.0, 0.0));
    let v = unit(toward_camera(input.relative), n);
    let fresnel = pow(1.0 - clamp(dot(n, v), 0.0, 1.0), rim_power);
    let weight = clamp(mix(fill_opacity, 1.0, fresnel), 0.0, 1.0);
    let alpha = color.a * weight;
    let rgb = color.rgb * mix(0.85, 1.35, fresnel);
    return vec4f(hdr_output(rgb * alpha), alpha);
}
