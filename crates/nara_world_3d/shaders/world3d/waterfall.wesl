// Analytic ballistic Waterfall3d sheet with continuity thinning, gravity-accelerated foam streaks,
// soft plunge-pool depth contact fade, WorldLighting shadows, and TAA reactive mask.

import package::core::math::{PI, unit};
import package::core::region::{ImageRegionUniform, region_clamp_texel};
import package::pbr::relative_space::relative_eye;
@if(!WATERFALL_REACTIVE) import package::pbr::fog_profile::{fog_path, fog_scattering};
@if(!WATERFALL_REACTIVE) import package::pbr::scene_lighting::{lights, pbr_view, scene_lighting_surface};
@if(!WATERFALL_REACTIVE) import package::pbr::view_lighting::{
    DirectionalCascades, cloud_shadow_visibility, directional_visibility, hemisphere_radiance,
};
@if(!WATERFALL_REACTIVE) import package::world3d::lighting::{
    world_cloud_shadow, world_cloud_shadow_sampler, world_csm, world_csm_sampler,
};

@if(WATERFALL_REACTIVE)
struct ReactiveView {
    world_to_clip: mat4x4f,
    clip_to_world: mat4x4f,
    forward_exposure: vec4f,
    sun_direction: vec4f,
    sun_radiance: vec4f,
}

struct WaterfallCrestGpu {
    pos_speed: vec4f,    // (rel_x, rel_y, rel_z, launch_speed)
    dir_thick: vec4f,    // (dir_x, dir_y, dir_z, sheet_thickness)
    flight_span: vec4f,  // (drop_height, u_span_m, reserved, reserved)
}

struct WaterfallUniform {
    region: ImageRegionUniform,
    attachment: vec4f,       // (w, h, inv_w, inv_h)
    physics: vec4f,          // (gravity, aeration_rate, time, crest_count_f32)
    water_color: vec4f,      // rgb, plunge_strength
    foam_color: vec4f,       // rgb, unused
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    cloud_shadow_bounds: vec4f,
    cloud_shadow_direction: vec4f,
}

@group(0) @binding(0) var<uniform> wf: WaterfallUniform;
@group(0) @binding(1) var<storage, read> crest: array<WaterfallCrestGpu>;
@if(!WATERFALL_REACTIVE) @group(0) @binding(2) var opaque_depth: texture_depth_2d;
@if(WATERFALL_REACTIVE) @group(0) @binding(2) var<uniform> reactive_view: ReactiveView;

struct VertexIn {
    @location(0) uv: vec2f, // u along crest [0,1], v along fall [0,1]
}

struct VertexOut {
    @invariant @builtin(position) position: vec4f,
    @location(0) relative: vec3f,
    @location(1) normal: vec3f,
    @location(2) sheet_uv: vec4f, // (span_m, arc_length_m, aeration, thickness_ratio)
    @location(3) edge_fade: vec2f, // (u, v)
}

fn ballistic_arc(v0: f32, g: f32, tau: f32) -> f32 {
    let gt = g * tau;
    let spd = sqrt(v0 * v0 + gt * gt);
    return 0.5 * (gt * spd + v0 * v0 * asinh(gt / max(v0, 0.05))) / max(g, 0.1);
}

struct BallisticEval {
    pos: vec3f,
    vel: vec3f,
    dir: vec3f,
    v0: f32,
    thick0: f32,
    tau: f32,
    span_m: f32,
}

// P1-8 & P2-17: exact parity with CPU Waterfall3d::sample_sheet — interpolates drop_height
// (not pre-baked flight_time) and evaluates flight_time = sqrt(2 * drop_height / g).
fn eval_ballistic(u_in: f32, v_in: f32) -> BallisticEval {
    let count = max(u32(wf.physics.w), 2u);
    let spans = f32(count - 1u);
    let scaled = clamp(u_in, 0.0, 1.0) * spans;
    let idx = min(u32(floor(scaled)), count - 2u);
    let frac = scaled - f32(idx);

    let a = crest[idx];
    let b = crest[idx + 1u];
    let p0 = mix(a.pos_speed.xyz, b.pos_speed.xyz, frac);
    let v0 = max(mix(a.pos_speed.w, b.pos_speed.w, frac), 0.1);
    let dir = unit(mix(a.dir_thick.xyz, b.dir_thick.xyz, frac), vec3f(0.0, 0.0, 1.0));
    let thick0 = max(mix(a.dir_thick.w, b.dir_thick.w, frac), 0.01);
    let drop_h = max(mix(a.flight_span.x, b.flight_span.x, frac), 0.0);
    let span_m = mix(a.flight_span.y, b.flight_span.y, frac);

    let g = max(wf.physics.x, 0.1);
    let flight = sqrt(2.0 * drop_h / g);
    let tau = clamp(v_in, 0.0, 1.0) * flight;
    let pos = p0 + dir * (v0 * tau) - vec3f(0.0, 0.5 * g * tau * tau, 0.0);
    let vel = dir * v0 - vec3f(0.0, g * tau, 0.0);
    return BallisticEval(pos, vel, dir, v0, thick0, tau, span_m);
}

@vertex fn vs_main(vin: VertexIn) -> VertexOut {
    let u = clamp(vin.uv.x, 0.0, 1.0);
    let v = clamp(vin.uv.y, 0.0, 1.0);
    let g = max(wf.physics.x, 0.1);
    let eval = eval_ballistic(u, v);
    let speed = max(length(eval.vel), 0.1);
    let thick_ratio = clamp(eval.v0 / speed, 0.05, 1.0);
    let aeration = clamp(1.0 - exp(-wf.physics.y * eval.tau), 0.0, 1.0);
    let arc_m = ballistic_arc(eval.v0, g, eval.tau);

    // P2-17: construct sheet normal from actual ballistic surface tangents (dP/du x dP/dv).
    let du = 1.0 / max(f32(max(u32(wf.physics.w), 2u) - 1u) * 8.0, 8.0);
    let u_lo = max(u - du, 0.0);
    let u_hi = min(u + du, 1.0);
    let p_lo = eval_ballistic(u_lo, v).pos;
    let p_hi = eval_ballistic(u_hi, v).pos;
    let across = unit(p_hi - p_lo, vec3f(1.0, 0.0, 0.0));
    let down_tan = unit(eval.vel, vec3f(0.0, -1.0, 0.0));
    let normal = unit(cross(down_tan, across), eval.dir);

    var out: VertexOut;
    @if(!WATERFALL_REACTIVE) out.position = pbr_view.world_to_clip * vec4f(eval.pos, 1.0);
    @if(WATERFALL_REACTIVE) out.position = reactive_view.world_to_clip * vec4f(eval.pos, 1.0);
    out.relative = eval.pos;
    out.normal = normal;
    out.sheet_uv = vec4f(eval.span_m, arc_m, aeration, thick_ratio * eval.thick0);
    out.edge_fade = vin.uv;
    return out;
}

@if(WATERFALL_REACTIVE)
@fragment fn fs_reactive(input: VertexOut) -> @location(0) f32 {
    let side_fade = smoothstep(0.0, 0.08, input.edge_fade.x) * smoothstep(0.0, 0.08, 1.0 - input.edge_fade.x);
    let lip_fade = smoothstep(0.0, 0.04, input.edge_fade.y);
    return clamp(side_fade * lip_fade * mix(0.65, 1.0, input.sheet_uv.z), 0.0, 1.0);
}

@if(!WATERFALL_REACTIVE)
@fragment fn fs_main(input: VertexOut) -> @location(0) vec4f {
    let t = wf.physics.z;
    let span_m = input.sheet_uv.x;
    let arc_m = input.sheet_uv.y;
    let aeration = input.sheet_uv.z;

    // Gravity-accelerated multi-octave vertical water streaks along arc length.
    let s1 = sin(span_m * 6.5 + sin(arc_m * 1.4 - t * 5.2) * 0.9) * 0.5 + 0.5;
    let s2 = sin(span_m * 14.0 - cos(arc_m * 2.8 - t * 9.5) * 1.1) * 0.5 + 0.5;
    let s3 = sin(arc_m * 5.5 - t * 13.5 + span_m * 3.1) * 0.5 + 0.5;
    let streaks = saturate(0.45 * s1 + 0.35 * s2 + 0.20 * s3);

    // Side & lip feathering + soft depth fade at plunge pool intersection.
    let side_fade = smoothstep(0.0, 0.10, input.edge_fade.x) * smoothstep(0.0, 0.10, 1.0 - input.edge_fade.x);
    let lip_fade = smoothstep(0.0, 0.04, input.edge_fade.y);
    let plunge_boost = smoothstep(0.78, 1.0, input.edge_fade.y);

    let pixel = input.position.xy;
    let texel = region_clamp_texel(wf.region, vec2i(pixel));
    let scene_depth = textureLoad(opaque_depth, texel, 0);
    var depth_soft = 1.0;
    if scene_depth > 0.0 {
        let clip_uv = (pixel - vec2f(wf.region.active_rect.xy)) / vec2f(wf.region.active_rect.zw);
        let ndc = clip_uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
        let behind_h = pbr_view.clip_to_world * vec4f(ndc, scene_depth, 1.0);
        let behind = behind_h.xyz / max(behind_h.w, 1e-6);
        let dist = length(behind - input.relative);
        depth_soft = smoothstep(0.0, 0.35, dist);
    }

    let n = unit(input.normal, vec3f(0.0, 0.0, 1.0));
    let eye = relative_eye(pbr_view.clip_to_world);
    let receiver = scene_lighting_surface(pixel, input.relative, n);
    var direct = vec3f(0.0);
    for (var i = 0u; i < pbr_view.counts.w; i += 1u) {
        let light = lights[i];
        let l = -light.direction_outer.xyz;
        var vis = 1.0;
        if all(abs(l - wf.cloud_shadow_direction.xyz) <= vec3f(1e-5)) {
            vis = cloud_shadow_visibility(world_cloud_shadow, world_cloud_shadow_sampler, wf.cloud_shadow_bounds, input.relative.xz);
        }
        if pbr_view.counts.z == i + 1u {
            let csm = DirectionalCascades(pbr_view.shadow_matrices, pbr_view.shadow_splits,
                pbr_view.shadow_texel_sizes, pbr_view.shadow_inverse_depth_spans,
                pbr_view.shadow_depth_axis, vec4f(light.shadow_filter.xyz, pbr_view.camera_world_origin.w));
            vis *= directional_visibility(world_csm, world_csm_sampler, csm, input.relative, n, l,
                receiver.rotation, receiver.dx, receiver.dy, 16u);
        }
        // Wrap diffuse for aerated translucent falling spray.
        let wrap_nol = clamp((dot(n, l) + 0.45) / 1.45, 0.0, 1.0);
        direct += light.radiance * vis * (wrap_nol / PI);
    }

    let sky = hemisphere_radiance(wf.sky_horizon.rgb, wf.sky_zenith.rgb, n) * 0.45 + pbr_view.ambient.rgb;
    let foam_mix = saturate(aeration * 0.65 + streaks * 0.45 + plunge_boost * 0.55);
    let albedo = mix(wf.water_color.rgb, wf.foam_color.rgb, foam_mix);
    let exposure = pbr_view.fog.near_center.w;
    let fog = pbr_view.fog;
    let camera_path = fog_path(input.relative, fog, eye, pbr_view.forward.xyz);
    let front_scattering = fog_scattering(camera_path, fog) * exposure;
    let radiance = albedo * (sky + direct) * (camera_path.w * exposure) + front_scattering;

    let alpha = saturate(side_fade * lip_fade * depth_soft * mix(0.55, 0.94, foam_mix));
    // Output premultiplied color for clean soft alpha compositing.
    return vec4f(clamp(radiance, vec3f(0.0), vec3f(65000.0)) * alpha, alpha);
}
