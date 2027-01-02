import package::core::region::{ImageRegionUniform, region_clamp_uv};
import package::post::fullscreen::fullscreen_position;

struct WaterLensUniform {
    display_region: ImageRegionUniform,
    // [thickness_px, refraction, chromatic, lip_highlight]
    meniscus: vec4f,
    // [wetness, emerge_time, wet_refraction, rivulet_speed]
    wet_lens: vec4f,
    // [screen_up_uv_x, screen_up_uv_y, camera_pitch_factor, center_clear_radius]
    camera_axes: vec4f,
    // [straddle_mode (0=none, 1=straddling meniscus off, 2=straddling meniscus on), wet_active, compact_mode, wet_intensity]
    flags: vec4f,
    // [shallow_r, shallow_g, shallow_b, pre_exposure]
    optics: vec4f,
    // [sun_r, sun_g, sun_b, sun_elevation]
    sun_glint: vec4f,
    // 16x4 signed heightfield phi(u, v) on camera near plane
    waterline_phi: array<vec4f, 16>,
}

@group(0) @binding(0) var<uniform> u: WaterLensUniform;
@group(0) @binding(1) var scene_color: texture_2d<f32>;
@group(0) @binding(2) var linear_clamp: sampler;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

// Fritsch-Carlson harmonic-mean monotone cubic Hermite matching CPU WaterlineProfile3d::evaluate_phi.
fn monotone_hermite(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let d0 = p1 - p0;
    let d1 = p2 - p1;
    let d2 = p3 - p2;
    let m1 = select(0.0, 2.0 * d0 * d1 / (d0 + d1), d0 * d1 > 0.0);
    let m2 = select(0.0, 2.0 * d1 * d2 / (d1 + d2), d1 * d2 > 0.0);
    let t2 = t * t;
    let t3 = t2 * t;
    return (2.0 * t3 - 3.0 * t2 + 1.0) * p1
        + (t3 - 2.0 * t2 + t) * m1
        + (-2.0 * t3 + 3.0 * t2) * p2
        + (t3 - t2) * m2;
}

fn evaluate_phi(uv: vec2f) -> f32 {
    let ux = clamp(uv.x, 0.0, 1.0) * 15.0;
    let vy = clamp(uv.y, 0.0, 1.0) * 3.0;
    let iu = clamp(i32(floor(ux)), 0, 14);
    let fu = ux - f32(iu);
    let iv = clamp(i32(floor(vy)), 0, 2);
    let fv = vy - f32(iv);

    let u0 = u32(clamp(iu - 1, 0, 15));
    let u1 = u32(iu);
    let u2 = u32(clamp(iu + 1, 0, 15));
    let u3 = u32(clamp(iu + 2, 0, 15));

    let c0 = u.waterline_phi[u0];
    let c1 = u.waterline_phi[u1];
    let c2 = u.waterline_phi[u2];
    let c3 = u.waterline_phi[u3];

    let row = vec4f(
        monotone_hermite(c0.x, c1.x, c2.x, c3.x, fu),
        monotone_hermite(c0.y, c1.y, c2.y, c3.y, fu),
        monotone_hermite(c0.z, c1.z, c2.z, c3.z, fu),
        monotone_hermite(c0.w, c1.w, c2.w, c3.w, fu),
    );
    let r0 = u32(clamp(iv - 1, 0, 3));
    let r1 = u32(iv);
    let r2 = u32(clamp(iv + 1, 0, 3));
    let r3 = u32(clamp(iv + 2, 0, 3));
    return monotone_hermite(row[r0], row[r1], row[r2], row[r3], fv);
}

fn evaluate_phi_grad_uv(uv: vec2f) -> vec2f {
    let du = 1.0 / 32.0;
    let dv = 1.0 / 12.0;
    let gx = (evaluate_phi(uv + vec2f(du, 0.0)) - evaluate_phi(uv - vec2f(du, 0.0))) / (2.0 * du);
    let gy = (evaluate_phi(uv + vec2f(0.0, dv)) - evaluate_phi(uv - vec2f(0.0, dv))) / (2.0 * dv);
    return vec2f(gx, gy);
}

fn hash22(p: vec2f) -> vec2f {
    let q = vec2f(dot(p, vec2f(127.1, 311.7)), dot(p, vec2f(269.5, 183.3)));
    return fract(sin(q) * 43758.5453);
}

fn hash21(p: vec2f) -> f32 {
    return fract(sin(dot(p, vec2f(127.1, 311.7))) * 43758.5453123);
}

struct WetSample {
    offset: vec2f,
    mask: f32,
    rim_dark: f32,
    glint: f32,
}

// Spherical-cap Voronoi micro-droplet field: mostly transparent refractive glass beads
// with a delicate Fresnel contact rim and a crisp pin-prick specular highlight.
fn droplet_octave(p: vec2f, scale: f32, time: f32, fill: f32, spec_scale: f32) -> WetSample {
    let sp = p * scale;
    let cell = floor(sp);
    let local = fract(sp);
    var offset = vec2f(0.0);
    var mask = 0.0;
    var rim_dark = 0.0;
    var glint = 0.0;

    for (var j = -1; j <= 1; j += 1) {
        for (var i = -1; i <= 1; i += 1) {
            let nb = vec2f(f32(i), f32(j));
            let id = cell + nb;
            let rnd = hash22(id);
            let alive = step(1.0 - fill, hash21(id + vec2f(17.3, 9.1)));
            if alive <= 0.0 {
                continue;
            }
            let drift_y = fract(rnd.y + time * (0.025 + 0.055 * rnd.x)) * 0.64 + 0.18;
            let center = nb + vec2f(0.18 + 0.64 * rnd.x, drift_y);
            var d = local - center;
            // Subtle gravity teardrop elongation along +y (gravity direction).
            d.y *= 0.86;
            let size_rnd = hash21(id + vec2f(3.7, 21.4));
            let radius = mix(0.11, 0.28, size_rnd * size_rnd) * (0.74 + 0.26 * fill);
            let dist = length(d);
            if dist < radius {
                let norm_r = dist / max(radius, 1e-4);
                let dome = sqrt(max(1.0 - norm_r * norm_r, 0.0));
                let w = smoothstep(1.0, 0.72, norm_r);
                // Strong refractive lens warp inside the transparent water bead.
                offset += (-d / max(radius, 1e-4)) * (0.35 + 0.85 * dome) * w;
                mask = max(mask, w);
                // Subtle dark Fresnel contact ring along the outer edge of the water bead.
                let ring = smoothstep(0.66, 0.90, norm_r) * (1.0 - smoothstep(0.90, 1.0, norm_r));
                let lower_bias = smoothstep(-0.35, 0.75, d.y / max(radius, 1e-4));
                rim_dark = max(rim_dark, ring * (0.45 + 0.55 * lower_bias) * w);
                // Crisp, tiny top-left specular pin-prick (avoid milky white polka-dots).
                let spec_pos = d / max(radius, 1e-4) - vec2f(-0.34, -0.38);
                let pin = exp(-dot(spec_pos, spec_pos) * 28.0) * smoothstep(0.11, 0.22, radius);
                glint = max(glint, pin * spec_scale * w);
            }
        }
    }
    return WetSample(offset, mask, rim_dark, glint);
}

// Gravity-aligned discrete sinuous rivulets: finite-length sliding teardrop beads with
// tapering wet trails (zero negative-base pow, never full-screen double white rails).
fn rivulet_layer(p_grav: vec2f, time: f32, wetness: f32) -> WetSample {
    let cols = 6.5;
    let x_scaled = p_grav.x * cols;
    let col_id = floor(x_scaled);
    let col_local = fract(x_scaled) - 0.5;
    let col_seed = hash21(vec2f(col_id, 4.17));
    if col_seed < (1.0 - clamp(wetness * 0.78, 0.0, 0.72)) {
        return WetSample(vec2f(0.0), 0.0, 0.0, 0.0);
    }

    let speed = 0.22 + 0.26 * hash21(vec2f(col_id, 11.9));
    // Staggered finite vertical cells so each rivulet has a clean start, tapering trail, and head bead.
    let v_coord = p_grav.y * 0.72 - time * speed + col_seed * 4.3;
    let row_id = floor(v_coord);
    let row_seed = hash21(vec2f(col_id * 13.7, row_id * 7.31));
    if row_seed < 0.35 {
        return WetSample(vec2f(0.0), 0.0, 0.0, 0.0);
    }

    let t = fract(v_coord);
    // Active rivulet occupies t in [tail_start, head_end], leaving organic dry gaps.
    let tail_start = 0.44 + 0.14 * row_seed;
    let head_end = 0.92;
    if t < tail_start || t > head_end {
        return WetSample(vec2f(0.0), 0.0, 0.0, 0.0);
    }
    let u_trail = (t - tail_start) / (head_end - tail_start);
    let meander = 0.15 * sin(p_grav.y * 9.5 + col_seed * 25.0 + row_id * 2.1)
        + 0.06 * sin(p_grav.y * 21.0 - col_seed * 13.0);
    let dx = col_local - meander;

    // Bulging teardrop head bead near u_trail ~ 0.88 + thin beaded wet trail behind it.
    let d_head = (u_trail - 0.88) / 0.11;
    let head_bulge = exp(-(d_head * d_head));
    let trail_taper = smoothstep(0.0, 0.85, u_trail) * (1.0 - smoothstep(0.90, 1.0, u_trail));
    let bead_mod = 0.82 + 0.18 * sin(u_trail * 18.0 + row_seed * 12.0);
    let half_width = (0.022 * trail_taper * bead_mod + 0.062 * head_bulge) * (0.65 + 0.35 * wetness);

    let signed_norm = dx / max(half_width, 1e-4);
    let dist_norm = abs(signed_norm);
    if dist_norm >= 1.0 {
        return WetSample(vec2f(0.0), 0.0, 0.0, 0.0);
    }

    let dome = sqrt(max(1.0 - dist_norm * dist_norm, 0.0));
    let alpha = smoothstep(1.0, 0.60, dist_norm) * max(trail_taper * 0.72, head_bulge);
    let refr = vec2f(-signed_norm, -0.45 * head_bulge) * dome * (0.55 + 0.85 * head_bulge) * alpha;
    // Subtle dark Fresnel contact edge on the shadow side (+x) and head underside.
    let rim = smoothstep(0.55, 0.92, dist_norm) * smoothstep(-0.2, 0.7, signed_norm) * alpha * 0.85;
    // Single delicate asymmetric specular pin-prick on the sunward (-x) side of the head bead.
    let d_spec = (signed_norm + 0.32) / 0.24;
    let head_spec = exp(-(d_spec * d_spec)) * head_bulge * alpha;
    return WetSample(refr, alpha, rim, head_spec * 0.55);
}

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let rect_min = vec2f(u.display_region.active_rect.xy);
    let rect_size = max(vec2f(u.display_region.active_rect.zw), vec2f(1.0));
    let alloc_size = max(vec2f(u.display_region.allocation.xy), vec2f(1.0));
    let uv = clamp((position.xy - rect_min) / rect_size, vec2f(0.0), vec2f(1.0));
    let base_tex_uv = region_clamp_uv(u.display_region, position.xy / alloc_size);

    // P2-9: Separate straddling waterline evaluation (flags.x > 0.5) from meniscus rendering
    // (flags.x > 1.5) so disabling meniscus still clips wet-lens droplets strictly to air (phi >= 0).
    let is_straddling = u.flags.x > 0.5;
    let meniscus_active = u.flags.x > 1.5 && u.meniscus.x > 0.0;
    let wet_active = u.flags.y > 0.5 && u.wet_lens.x > 1e-4;
    let compact = u.flags.z > 0.5;

    var phi = 1.0;
    var in_meniscus = false;
    var m = 2.0;
    var meniscus_normal_px = vec2f(0.0, -1.0);
    if is_straddling {
        phi = evaluate_phi(uv);
        if meniscus_active {
            let grad_uv = evaluate_phi_grad_uv(uv);
            // P2-8: Compute gradient, distance, and normal consistently in physical pixel metric space.
            let grad_px = grad_uv / rect_size;
            let grad_px_len = length(grad_px);
            let d_px = phi / max(grad_px_len, 1e-5);
            m = d_px / max(u.meniscus.x, 1.0);
            if abs(m) < 1.0 {
                in_meniscus = true;
                meniscus_normal_px = select(
                    vec2f(0.0, -1.0),
                    grad_px / grad_px_len,
                    grad_px_len > 1e-6,
                );
            }
        }
    }

    // Exact passthrough when outside meniscus band and wet-lens is inactive (or submerged side).
    if !in_meniscus && (!wet_active || (is_straddling && phi < 0.0)) {
        return textureSampleLevel(scene_color, linear_clamp, base_tex_uv, 0.0);
    }

    var color = textureSampleLevel(scene_color, linear_clamp, base_tex_uv, 0.0);
    let exposure = max(u.optics.w, 1e-4);

    // 1. Curved monotone-Hermite concave glass-adhesion meniscus band (|m| < 1.0).
    if in_meniscus {
        let band = 1.0 - m * m;
        let concave = band * band * u.meniscus.y;
        let refr_px = meniscus_normal_px * (-concave * u.meniscus.x * 1.15);
        let refr_uv = refr_px / alloc_size;

        if !compact && u.meniscus.z > 1e-4 {
            let ca_px = meniscus_normal_px * (band * u.meniscus.z * u.meniscus.x * 0.28);
            let ca_uv = ca_px / alloc_size;
            let uv_r = region_clamp_uv(u.display_region, position.xy / alloc_size + refr_uv + ca_uv);
            let uv_g = region_clamp_uv(u.display_region, position.xy / alloc_size + refr_uv);
            let uv_b = region_clamp_uv(u.display_region, position.xy / alloc_size + refr_uv - ca_uv);
            let r = textureSampleLevel(scene_color, linear_clamp, uv_r, 0.0).r;
            let g = textureSampleLevel(scene_color, linear_clamp, uv_g, 0.0).g;
            let b = textureSampleLevel(scene_color, linear_clamp, uv_b, 0.0).b;
            color = vec4f(r, g, b, color.a);
        } else {
            let sample_uv = region_clamp_uv(u.display_region, position.xy / alloc_size + refr_uv);
            color = textureSampleLevel(scene_color, linear_clamp, sample_uv, 0.0);
        }

        // TIR belly darkening on the lower half (m in [-1, 0]) and crisp Fresnel lip highlight
        // on the upper glass adhesion curve (m in [0, 1]) that naturally feeds HDR Bloom.
        let d_belly = (m + 0.34) / 0.38;
        let belly = exp(-(d_belly * d_belly)) * smoothstep(0.18, -0.15, m);
        let dark_tint = mix(vec3f(0.03, 0.09, 0.11), u.optics.rgb * 0.32, 0.5);
        let rgb_belly = mix(color.rgb, dark_tint * exposure, belly * 0.72);

        let d_lip = (m - 0.30) / 0.24;
        let lip = exp(-(d_lip * d_lip)) * smoothstep(-0.12, 0.15, m);
        let fresnel_highlight = mix(vec3f(0.75, 0.92, 1.0), u.sun_glint.rgb, 0.45)
            * (lip * u.meniscus.w * exposure * 0.55);

        color = vec4f(max(rgb_belly + fresnel_highlight, vec3f(0.0)), color.a);
    }

    // 2. Wet-lens emergence: gravity-aligned sinuous rivulets + 2-octave Voronoi droplets + sheen + HDR glints.
    if wet_active && (!is_straddling || phi >= 0.0) {
        let wetness = clamp(u.wet_lens.x, 0.0, 1.0) * u.flags.w;
        // P2-8: Convert UV-space screen_up_dir into orthogonal physical pixel-metric space
        // so 16:9 and narrow split-screen viewports at 45 deg roll stay distortion-free.
        let up_px = normalize(u.camera_axes.xy * rect_size + vec2f(0.0, -1e-6));
        let grav_px = -up_px;
        let right_px = vec2f(-grav_px.y, grav_px.x);
        let centered_norm = (position.xy - (rect_min + rect_size * 0.5)) / rect_size.y;
        let p_grav = vec2f(dot(centered_norm, right_px), dot(centered_norm, grav_px));

        let pitch_flow = 0.25 + 0.75 * u.camera_axes.z;
        let t_flow = u.wet_lens.y * u.wet_lens.w * pitch_flow;

        let radial = length(centered_norm);
        let r_clear = u.camera_axes.w;
        let reticle_atten = smoothstep(r_clear * 0.45, r_clear + 0.22, radial);

        let d0 = droplet_octave(p_grav, 7.8, t_flow, wetness * 0.68, 0.50);
        let d1 = droplet_octave(p_grav + vec2f(3.1, 1.7), 16.0, t_flow * 0.65, wetness * 0.52, 0.28);
        let riv = rivulet_layer(p_grav, t_flow, wetness);

        let combined_offset_grav = (d0.offset * 0.78 + d1.offset * 0.34 + riv.offset * 1.25)
            * (wetness * u.wet_lens.z * (0.34 + 0.66 * reticle_atten));
        let offset_px = (right_px * combined_offset_grav.x + grav_px * combined_offset_grav.y)
            * (rect_size.y * 0.092);
        let refr_tex_uv = region_clamp_uv(
            u.display_region,
            position.xy / alloc_size + offset_px / alloc_size,
        );
        let refracted = textureSampleLevel(scene_color, linear_clamp, refr_tex_uv, 0.0).rgb;
        let drop_mask = clamp(max(max(d0.mask, d1.mask), riv.mask) * wetness, 0.0, 1.0);
        let rim_dark = clamp(max(max(d0.rim_dark, d1.rim_dark * 0.75), riv.rim_dark) * wetness, 0.0, 1.0);
        var wet_rgb = mix(color.rgb, refracted, drop_mask * (0.74 + 0.26 * reticle_atten));
        // Subtle Fresnel dark contact ring makes transparent beads legible over sky & dark geometry.
        wet_rgb *= 1.0 - rim_dark * (0.26 + 0.16 * reticle_atten);

        // Delicate thin-film wet glass sheen + pin-prick HDR sun specular highlights.
        let sheen = wetness * 0.038 * (0.32 + 0.68 * drop_mask);
        let irid = vec3f(0.88, 0.96, 1.02) * sheen * exposure;
        let glint_scalar = max(max(d0.glint, d1.glint), riv.glint) * wetness * (0.38 + 0.62 * reticle_atten);
        let glint_rgb = u.sun_glint.rgb * (glint_scalar * (0.35 + 0.65 * u.sun_glint.w) * exposure);
        wet_rgb = wet_rgb + irid + glint_rgb;

        color = vec4f(max(wet_rgb, vec3f(0.0)), color.a);
    }

    return color;
}
