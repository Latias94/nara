// Localized ShallowWaterDomain3d raster renderer with smooth 6-neighbor wet-only dry-edge
// shoreline extrapolation, Beer-Lambert refraction, WorldLighting + scene lighting, and reactive mask.

import package::core::math::{PI, unit};
import package::core::region::{ImageRegionUniform, region_clamp_texel, region_clamp_uv};
import package::pbr::brdf::fresnel;
import package::pbr::relative_space::relative_eye;
@if(!SHALLOW_REACTIVE) import package::pbr::fog_profile::{fog_path, fog_scattering};
@if(!SHALLOW_REACTIVE) import package::pbr::scene_lighting::{lights, pbr_view, scene_lighting_surface};
@if(!SHALLOW_REACTIVE) import package::pbr::view_lighting::{
    DirectionalCascades, cloud_shadow_visibility, directional_visibility, hemisphere_radiance,
};
@if(!SHALLOW_REACTIVE) import package::world3d::lighting::{
    world_cloud_shadow, world_cloud_shadow_sampler, world_csm, world_csm_sampler,
};

@if(SHALLOW_REACTIVE)
struct ReactiveView {
    world_to_clip: mat4x4f,
    clip_to_world: mat4x4f,
    forward_exposure: vec4f,
    sun_direction: vec4f,
    sun_radiance: vec4f,
}

struct ShallowWaterUniform {
    relative_from_local: mat4x4f,
    normal_from_local: mat3x3f,
    region: ImageRegionUniform,
    attachment: vec4f,     // (width, height, inv_w, inv_h)
    domain: vec4f,         // (size_x, size_z, dry_eps, resolution_f32)
    shallow_color: vec4f,  // rgb, roughness
    deep_color: vec4f,     // rgb, fresnel_f0
    absorption: vec4f,     // rgb, time
    foam_color: vec4f,     // rgb, unused
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    cloud_shadow_bounds: vec4f,
    cloud_shadow_direction: vec4f,
}

@group(0) @binding(0) var<uniform> sw: ShallowWaterUniform;
@group(0) @binding(1) var state_tex: texture_2d<f32>;
@group(0) @binding(2) var bed_tex: texture_2d<f32>;
@if(!SHALLOW_REACTIVE) @group(0) @binding(3) var opaque_color: texture_2d<f32>;
@if(!SHALLOW_REACTIVE) @group(0) @binding(4) var opaque_depth: texture_depth_2d;
@if(SHALLOW_REACTIVE) @group(0) @binding(3) var<uniform> reactive_view: ReactiveView;

struct VertexOut {
    @invariant @builtin(position) position: vec4f,
    @location(0) relative: vec3f,
    @location(1) uv: vec2f,
    @location(2) wet_depth_foam: vec4f, // (wet_coverage, depth, foam, speed)
    @location(3) local_normal: vec3f,
}

@vertex fn vs_main(@builtin(vertex_index) vid: u32) -> VertexOut {
    let n = i32(sw.domain.w);
    let stride = n + 1;
    let vx = i32(vid) % stride;
    let vz = i32(vid) / stride;
    let uv = vec2f(f32(vx), f32(vz)) / f32(n);
    let local_xz = (uv - 0.5) * sw.domain.xy;
    let eps = sw.domain.z;

    // 6-neighbor diagonal-consistent stencil for smooth wet-only dry-edge extrapolation.
    let offsets = array<vec2i, 6>(
        vec2i(-1, -1), vec2i(0, -1),
        vec2i(-1, 0),  vec2i(0, 0),
        vec2i(-1, 1),  vec2i(1, 0),
    );
    var wet_count = 0.0;
    var stage_sum = 0.0;
    var depth_sum = 0.0;
    var foam_sum = 0.0;
    var speed_sum = 0.0;
    var bed_min = 1.0e9;

    for (var i = 0u; i < 6u; i += 1u) {
        let c = clamp(vec2i(vx, vz) + offsets[i], vec2i(0), vec2i(n - 1));
        let s = textureLoad(state_tex, c, 0);
        let b = textureLoad(bed_tex, c, 0).x;
        if b < 1.0e4 {
            bed_min = min(bed_min, b);
        }
        if s.x > eps && b < 1.0e4 {
            let w = select(0.5, 1.0, i < 4u);
            wet_count += w;
            stage_sum += (b + s.x) * w;
            depth_sum += s.x * w;
            foam_sum += s.w * w;
            speed_sum += (length(s.yz) / max(s.x, eps)) * w;
        }
    }

    var local_y = select(bed_min - 0.20, 0.0, bed_min > 1.0e8);
    var wet_cov = 0.0;
    var depth = 0.0;
    var foam = 0.0;
    var speed = 0.0;
    if wet_count > 0.0 {
        local_y = stage_sum / wet_count;
        depth = depth_sum / wet_count;
        foam = foam_sum / wet_count;
        speed = speed_sum / wet_count;
        wet_cov = saturate(wet_count / 4.0);
    }

    // P2-12: wet-only surface slope reconstruction falling back to the reconstructed wet stage
    // `local_y` so adjacent dry beds and 1e5 obstacle walls never tilt flat water normals.
    let c0 = clamp(vec2i(vx, vz), vec2i(0), vec2i(n - 1));
    let cxm = clamp(c0 + vec2i(-1, 0), vec2i(0), vec2i(n - 1));
    let cxp = clamp(c0 + vec2i(1, 0), vec2i(0), vec2i(n - 1));
    let czm = clamp(c0 + vec2i(0, -1), vec2i(0), vec2i(n - 1));
    let czp = clamp(c0 + vec2i(0, 1), vec2i(0), vec2i(n - 1));
    let b_xm = textureLoad(bed_tex, cxm, 0).x;
    let b_xp = textureLoad(bed_tex, cxp, 0).x;
    let b_zm = textureLoad(bed_tex, czm, 0).x;
    let b_zp = textureLoad(bed_tex, czp, 0).x;
    let s_xm = textureLoad(state_tex, cxm, 0).x;
    let s_xp = textureLoad(state_tex, cxp, 0).x;
    let s_zm = textureLoad(state_tex, czm, 0).x;
    let s_zp = textureLoad(state_tex, czp, 0).x;
    let wet_xm = s_xm > eps && b_xm < 1.0e4;
    let wet_xp = s_xp > eps && b_xp < 1.0e4;
    let wet_zm = s_zm > eps && b_zm < 1.0e4;
    let wet_zp = s_zp > eps && b_zp < 1.0e4;
    let e_xm = select(local_y, b_xm + s_xm, wet_xm);
    let e_xp = select(local_y, b_xp + s_xp, wet_xp);
    let e_zm = select(local_y, b_zm + s_zm, wet_zm);
    let e_zp = select(local_y, b_zp + s_zp, wet_zp);
    let span_x = select(0.0, 1.0, wet_xm) + select(0.0, 1.0, wet_xp);
    let span_z = select(0.0, 1.0, wet_zm) + select(0.0, 1.0, wet_zp);
    let cell_size = sw.domain.xy / f32(n);
    let slope_x = select(0.0, (e_xp - e_xm) / max(span_x * cell_size.x, 1e-4), span_x > 0.0);
    let slope_z = select(0.0, (e_zp - e_zm) / max(span_z * cell_size.y, 1e-4), span_z > 0.0);
    let local_normal = normalize(vec3f(-clamp(slope_x, -2.5, 2.5), 1.0, -clamp(slope_z, -2.5, 2.5)));

    let relative = (sw.relative_from_local * vec4f(local_xz.x, local_y, local_xz.y, 1.0)).xyz;
    var out: VertexOut;
    @if(!SHALLOW_REACTIVE) out.position = pbr_view.world_to_clip * vec4f(relative, 1.0);
    @if(SHALLOW_REACTIVE) out.position = reactive_view.world_to_clip * vec4f(relative, 1.0);
    out.relative = relative;
    out.uv = uv;
    out.wet_depth_foam = vec4f(wet_cov, depth, foam, speed);
    out.local_normal = local_normal;
    return out;
}

@if(SHALLOW_REACTIVE)
@fragment fn fs_reactive(input: VertexOut) -> @location(0) f32 {
    if input.wet_depth_foam.x <= 0.02 || input.wet_depth_foam.y <= sw.domain.z * 0.5 {
        discard;
    }
    let alpha = smoothstep(0.02, 0.25, input.wet_depth_foam.x) * smoothstep(sw.domain.z * 0.5, 0.06, input.wet_depth_foam.y);
    let motion = saturate(input.wet_depth_foam.w * 0.25 + input.wet_depth_foam.z * 0.8 + 0.25);
    return clamp(alpha * motion, 0.0, 1.0);
}

@if(!SHALLOW_REACTIVE)
@fragment fn fs_main(input: VertexOut) -> @location(0) vec4f {
    // Hoist implicit screen-space derivatives (scene_lighting_surface -> dpdx/dpdy) into
    // uniform control flow before any non-uniform fragment discard.
    let up = unit(sw.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let pixel = input.position.xy;
    let receiver = scene_lighting_surface(pixel, input.relative, up);

    if input.wet_depth_foam.x <= 0.015 {
        discard;
    }
    let eye = relative_eye(pbr_view.clip_to_world);
    let v = select(-pbr_view.forward.xyz, unit(eye.xyz - input.relative, -pbr_view.forward.xyz), eye.w != 0.0);
    let n_base = unit(sw.normal_from_local * input.local_normal, up);
    let t = sw.absorption.w;
    let ripple = sin(input.uv.x * 90.0 + t * 2.8) * cos(input.uv.y * 90.0 - t * 2.2) * 0.025 * saturate(input.wet_depth_foam.w * 0.4 + 0.25);
    let n = unit(n_base + vec3f(ripple, 0.0, -ripple), up);

    let texel = region_clamp_texel(sw.region, vec2i(pixel));
    let scene_depth = textureLoad(opaque_depth, texel, 0);
    let background = textureLoad(opaque_color, texel, 0).rgb;

    // Compute exact geometric column depth against opaque scene depth (reverse-Z).
    let clip_uv = (pixel - vec2f(sw.region.active_rect.xy)) / vec2f(sw.region.active_rect.zw);
    let ndc = clip_uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    var column = input.wet_depth_foam.y;
    if scene_depth > 0.0 && scene_depth <= input.position.z + 1e-5 {
        let behind_h = pbr_view.clip_to_world * vec4f(ndc, scene_depth, 1.0);
        let behind = behind_h.xyz / max(behind_h.w, 1e-6);
        column = max(dot(input.relative - behind, up), 0.0);
    }
    let edge_alpha = smoothstep(0.015, 0.22, input.wet_depth_foam.x) * smoothstep(0.0, 0.04, column);
    if edge_alpha <= 0.002 {
        discard;
    }

    let exposure = pbr_view.fog.near_center.w;
    let fog = pbr_view.fog;
    let camera_path = fog_path(input.relative, fog, eye, pbr_view.forward.xyz);
    let front_scattering = fog_scattering(camera_path, fog) * exposure;
    let radiance_scale = camera_path.w * exposure;

    var direct_diff = vec3f(0.0);
    var direct_spec = vec3f(0.0);
    let roughness = clamp(sw.shallow_color.w, 0.045, 1.0);
    let f0 = vec3f(clamp(sw.deep_color.w, 0.02, 0.1));
    for (var i = 0u; i < pbr_view.counts.w; i += 1u) {
        let light = lights[i];
        let l = -light.direction_outer.xyz;
        var vis = 1.0;
        if all(abs(l - sw.cloud_shadow_direction.xyz) <= vec3f(1e-5)) {
            vis = cloud_shadow_visibility(world_cloud_shadow, world_cloud_shadow_sampler, sw.cloud_shadow_bounds, input.relative.xz);
        }
        if pbr_view.counts.z == i + 1u {
            let csm = DirectionalCascades(pbr_view.shadow_matrices, pbr_view.shadow_splits,
                pbr_view.shadow_texel_sizes, pbr_view.shadow_inverse_depth_spans,
                pbr_view.shadow_depth_axis, vec4f(light.shadow_filter.xyz, pbr_view.camera_world_origin.w));
            vis *= directional_visibility(world_csm, world_csm_sampler, csm, input.relative, up, l,
                receiver.rotation, receiver.dx, receiver.dy, 16u);
        }
        let incoming = light.radiance * vis;
        let nol = max(dot(n, l), 0.0);
        direct_diff += incoming * (nol / PI);
        let h = unit(v + l, n);
        let noh = max(dot(n, h), 0.0);
        let a = roughness * roughness;
        let a2 = a * a;
        let d_den = noh * noh * (a2 - 1.0) + 1.0;
        let d = a2 / max(PI * d_den * d_den, 1e-6);
        let fr = fresnel(f0, clamp(dot(v, h), 0.0, 1.0));
        direct_spec += incoming * fr * (d * nol * 0.25);
    }

    let sky_diff = hemisphere_radiance(sw.sky_horizon.rgb, sw.sky_zenith.rgb, n) * 0.35 + pbr_view.ambient.rgb;
    let diffuse = sky_diff + direct_diff;
    let reflected_ray = reflect(-v, n);
    let reflection = hemisphere_radiance(sw.sky_horizon.rgb, sw.sky_zenith.rgb, max(reflected_ray, vec3f(-1.0, 0.0, -1.0)));
    let refl_f = fresnel(f0, clamp(dot(n, v), 0.0, 1.0));

    let extinction = exp(-min(column, 20.0) * sw.absorption.rgb);
    let body_tint = mix(sw.shallow_color.rgb, sw.deep_color.rgb, 1.0 - exp(-column * 1.4)) * diffuse;
    let refracted = max(background - front_scattering, vec3f(0.0));
    let transmitted = refracted * extinction + body_tint * radiance_scale * (vec3f(1.0) - extinction);
    let foam_amt = clamp(input.wet_depth_foam.z, 0.0, 1.0);
    let water_col = mix(transmitted, reflection * radiance_scale, refl_f) + direct_spec * (1.0 - foam_amt) * radiance_scale;
    let foam_col = sw.foam_color.rgb * diffuse * radiance_scale;
    let shaded = mix(water_col, foam_col, foam_amt * 0.85) + front_scattering;
    let out_rgb = clamp(mix(background, shaded, edge_alpha), vec3f(0.0), vec3f(65000.0));
    return vec4f(out_rgb, 1.0);
}
