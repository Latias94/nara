struct InkUniform {
    ink_color_strength: vec4<f32>,
    origin: vec4<f32>,
    params: vec4<f32>,
};

@group(0) @binding(2) var scene_tex: texture_2d<f32>;
@group(0) @binding(3) var depth_tex: texture_depth_2d;
@group(0) @binding(4) var normal_tex: texture_2d<f32>;
@group(0) @binding(0) var<uniform> ink: InkUniform;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(3.0, 1.0),
    );
    var out: VsOut;
    out.clip = vec4<f32>(pos[vid], 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let lo = vec2<i32>(ink.origin.xy);
    let dims = lo + vec2<i32>(ink.params.yz);
    let coord = clamp(vec2<i32>(input.clip.xy), lo, dims - vec2<i32>(1));
    let c0 = textureLoad(scene_tex, coord, 0);

    let d_c = textureLoad(depth_tex, coord, 0);
    if d_c <= 0.00001 {
        // Sky background: leave clean and crisp without outlines or screentone.
        return c0;
    }

    var rgb = c0.rgb;

    // 1. Optional Comic Halftone (Ben-Day 45-degree rotated dot screen in linear shadow bands).
    let halftone = ink.params.x;
    if halftone > 0.01 {
        let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        let shadow_mask = smoothstep(0.36, 0.06, luma);
        if shadow_mask > 0.01 {
            let p = input.clip.xy - ink.origin.xy;
            // Rotate 45 degrees and repeat every 6.0 pixels.
            let rot = vec2<f32>(p.x + p.y, p.y - p.x) * 0.70710678 / 6.0;
            let cell = fract(rot) - vec2<f32>(0.5);
            let dist = length(cell);
            let dot_radius = shadow_mask * 0.43;
            let dot_mask = 1.0 - smoothstep(dot_radius - 0.06, dot_radius + 0.06, dist);
            rgb = mix(rgb, rgb * 0.28 + ink.ink_color_strength.rgb * 0.35, dot_mask * halftone * 0.90);
        }
    }

    // 2. Interior architectural crease detection from shared `"3d.depth"` & `"3d.normal"`.
    let crease_strength = ink.ink_color_strength.w;
    if crease_strength > 0.01 {
        let p_tl = clamp(coord + vec2<i32>(-1, -1), lo, dims - vec2<i32>(1));
        let p_tr = clamp(coord + vec2<i32>( 1, -1), lo, dims - vec2<i32>(1));
        let p_bl = clamp(coord + vec2<i32>(-1,  1), lo, dims - vec2<i32>(1));
        let p_br = clamp(coord + vec2<i32>( 1,  1), lo, dims - vec2<i32>(1));

        let d_tl = textureLoad(depth_tex, p_tl, 0);
        let d_tr = textureLoad(depth_tex, p_tr, 0);
        let d_bl = textureLoad(depth_tex, p_bl, 0);
        let d_br = textureLoad(depth_tex, p_br, 0);
        let depth_grad = abs(d_tl - d_br) + abs(d_tr - d_bl);
        let depth_edge = smoothstep(d_c * 0.065, d_c * 0.16, depth_grad);

        let n_tl = textureLoad(normal_tex, p_tl, 0).xyz;
        let n_tr = textureLoad(normal_tex, p_tr, 0).xyz;
        let n_bl = textureLoad(normal_tex, p_bl, 0).xyz;
        let n_br = textureLoad(normal_tex, p_br, 0).xyz;
        let normal_grad = length(n_tl - n_br) + length(n_tr - n_bl);
        let normal_edge = smoothstep(0.45, 0.92, normal_grad);

        // Gently attenuate distant interior lines so far rock silhouettes stay crisp.
        let dist_fade = clamp(d_c * 38.0, 0.25, 1.0);
        let ink_mask = max(depth_edge * 0.9, normal_edge * 0.72) * crease_strength * dist_fade;
        rgb = mix(rgb, ink.ink_color_strength.rgb, clamp(ink_mask, 0.0, 0.88));
    }

    return vec4<f32>(rgb, c0.a);
}
