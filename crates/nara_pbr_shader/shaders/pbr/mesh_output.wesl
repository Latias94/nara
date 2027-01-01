import package::pbr::bindings::{draws, view, STRAIGHT_BLEND_OUTPUT};
import package::pbr::numeric::hdr_output;
import package::pbr::vertex::Varyings;

fn blend_output(color: vec4f, flags: u32) -> vec4f {
    if (flags & STRAIGHT_BLEND_OUTPUT) != 0u && color.a > 0.0 {
        return vec4f(hdr_output(color.rgb / color.a), color.a);
    }
    return vec4f(hdr_output(color.rgb), color.a);
}

fn coverage_threshold(pixel: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(floor(pixel), vec2f(0.06711056, 0.00583715))));
}

// Both levels use the same pixel mask. Depth, color and outline keep identical coverage.
fn clip_lod(input: Varyings) {
    let draw = draws[input.draw_surface.x];
    let t = select(bitcast<f32>(draw.morph.w), input.indirect_lod_fade, input.indirect_lod_fade != 0.0);
    if t != 0.0 && ((coverage_threshold(input.position.xy) < abs(t)) == (t > 0.0)) {
        discard;
    }
    // Interleave three bit pairs for an 8x8 Bayer mask independent of LOD.
    let loss = draw.flags >> 16u;
    if loss > 0u {
        let pixel = vec2u(input.position.xy);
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

fn outline_color(input: Varyings, coverage: f32) -> vec4f {
    let packed = draws[input.draw_surface.x].outline_color;
    let color = unpack4x8unorm(select(packed, view.reflection_view.w, packed == 1u));
    let opacity = color.a * coverage;
    return vec4f(color.rgb * opacity, opacity);
}
