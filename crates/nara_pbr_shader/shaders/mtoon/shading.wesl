import package::pbr::vertex::{toward_camera, debug_color};
import package::pbr::bindings::SHADING_SHADOW_CASCADES;
import package::core::math::{PI, unit};
import package::mtoon::bindings::{
    MTOON_DERIVATIVE_TANGENT, MTOON_HAS_MATCAP_TEX, MTOON_HAS_NORMAL_MAP,
    MTOON_HAS_SHADING_SHIFT_TEX, MTOON_HAS_UV_ANIM_MASK_TEX, MTOON_NORMAL_TWO_CHANNEL,
    MTOON_SLOT_BASE, MTOON_SLOT_EMISSIVE, MTOON_SLOT_NORMAL, MTOON_SLOT_RIM, MTOON_SLOT_SHADE,
    MTOON_SLOT_SHADING_SHIFT, MTOON_SLOT_UV_ANIM_MASK, mtoon, mtoon_emissive_image,
    mtoon_emissive_sampler, mtoon_matcap_image, mtoon_matcap_sampler, mtoon_rim_image,
    mtoon_rim_sampler, mtoon_shade_image, mtoon_shade_sampler, mtoon_shading_shift_image,
    mtoon_shading_shift_sampler, mtoon_uv_anim_mask_image, mtoon_uv_anim_mask_sampler,
};
import package::pbr::bindings::{
    BASE_COLOR_PREMULTIPLIED, DIRECTIONAL, NO_SHADOW_RECEIVER, SHADING_AMBIENT_OCCLUSION,
    SHADING_NORMALS, SHADING_UNLIT, SHARP_BILINEAR, USE_VERTEX_COLORS, base_image, base_sampler,
    draws, lights, normal_image, normal_sampler, view,
};
@if(VIEW_CLOUD_SHADOW) import package::pbr::bindings::cloud_shadow_map;
import package::pbr::clusters::{cluster_lights, clustered_light_index};
import package::pbr::fog::apply_fog;
import package::pbr::fragment::{
    MaterialGradients, TextureCoordinates, coverage_value, facing_normal, geometric_normal,
    sample_material, sharp_bilinear_uv, toward_light_relative,
};
import package::pbr::gi::{diffuse_gi, diffuse_gi_dc, mixed_shadow_visibility};

import package::pbr::light_cookie::light_cookie;
import package::pbr::reflections::ibl_sampler;
import package::pbr::shadows::{directional_shadow, local_shadow};
import package::pbr::vertex::Varyings;
import package::pbr::view_lighting::{cloud_shadow_visibility, shadow_rotation};

@group(0) @binding(14) var mtoon_screen_indirect_ao: texture_2d<f32>;
@group(0) @binding(25) var mtoon_sscs_mask: texture_storage_2d<r32float, read>;

fn mtoon_alpha_cutoff() -> f32 {
    return coverage_value(mtoon.shading_params.w, 1.0);
}

fn mtoon_contact_visibility(pixel: vec2f) -> f32 {
    let maximum = textureDimensions(mtoon_sscs_mask) - vec2u(1u);
    return textureLoad(mtoon_sscs_mask, vec2i(min(vec2u(pixel), maximum))).r;
}

fn mtoon_load_screen_indirect_ao(pixel: vec2f, opaque_depth: bool) -> vec4f {
    if opaque_depth {
        let maximum = textureDimensions(mtoon_screen_indirect_ao) - vec2u(1u);
        return textureLoad(mtoon_screen_indirect_ao, vec2i(min(vec2u(pixel), maximum)), 0);
    }
    return vec4f(0.0, 0.0, 0.0, 1.0);
}

fn mtoon_slot_rotation(slot: u32) -> f32 {
    let group = mtoon.uv_rotations[slot / 4u];
    return group[slot % 4u];
}

fn mtoon_apply_uv_transform(uv: vec2f, dx: vec2f, dy: vec2f, slot: u32, g: MaterialGradients) -> TextureCoordinates {
    let os = mtoon.uv_offset_scale[slot];
    let rot = mtoon_slot_rotation(slot);
    let s = sin(rot);
    let c = cos(rot);
    let scaled = uv * os.zw;
    let mapped = vec2f(c * scaled.x + s * scaled.y, -s * scaled.x + c * scaled.y) + os.xy;
    let sdx = dx * os.zw;
    let sdy = dy * os.zw;
    let mapped_dx = vec2f(c * sdx.x + s * sdx.y, -s * sdx.x + c * sdx.y);
    let mapped_dy = vec2f(c * sdy.x + s * sdy.y, -s * sdy.x + c * sdy.y);
    return TextureCoordinates(mapped, mapped_dx, mapped_dy, g.lod_bias, g.lod_scale);
}

fn mtoon_static_coordinates(input: Varyings, g: MaterialGradients, slot: u32) -> TextureCoordinates {
    let second = (mtoon.flags.x & (1u << slot)) != 0u;
    let uv = select(input.uv.xy, input.uv.zw, second);
    let dx = select(g.uv_dx.xy, g.uv_dx.zw, second);
    let dy = select(g.uv_dy.xy, g.uv_dy.zw, second);
    return mtoon_apply_uv_transform(uv, dx, dy, slot, g);
}

struct MToonUvAnim {
    phase: f32,
    dx: f32,
    dy: f32,
};

// Always called in uniform fragment control flow so dpdx/dpdy capture mask gradients legally.
fn mtoon_uv_animation(input: Varyings, g: MaterialGradients) -> MToonUvAnim {
    let mask_coord = mtoon_static_coordinates(input, g, MTOON_SLOT_UV_ANIM_MASK);
    let mask_sample = sample_mtoon_map(mtoon_uv_anim_mask_image, mtoon_uv_anim_mask_sampler, mask_coord).b;
    let mask = select(1.0, mask_sample, (mtoon.flags.y & MTOON_HAS_UV_ANIM_MASK_TEX) != 0u);
    let enabled = any(mtoon.uv_animation.xyz != vec3f(0.0));
    let phase = select(0.0, mask * view.globals.wind_motion.z, enabled);
    return MToonUvAnim(phase, dpdx(phase), dpdy(phase));
}

fn mtoon_animated_coordinates(
    input: Varyings,
    g: MaterialGradients,
    slot: u32,
    anim: MToonUvAnim,
) -> TextureCoordinates {
    let coord = mtoon_static_coordinates(input, g, slot);
    if anim.phase == 0.0 && anim.dx == 0.0 && anim.dy == 0.0 {
        return coord;
    }
    let w = mtoon.uv_animation.z;
    let angle = w * anim.phase;
    let s = sin(angle);
    let c = cos(angle);
    let centered = coord.uv - vec2f(0.5);
    let rotated = vec2f(c * centered.x + s * centered.y, -s * centered.x + c * centered.y) + vec2f(0.5);
    let scroll = vec2f(mtoon.uv_animation.x, -mtoon.uv_animation.y);
    let scrolled = rotated + scroll * anim.phase;
    let rot_dx = vec2f(c * coord.dx.x + s * coord.dx.y, -s * coord.dx.x + c * coord.dx.y);
    let rot_dy = vec2f(c * coord.dy.x + s * coord.dy.y, -s * coord.dy.x + c * coord.dy.y);
    // Product + chain rule derivative wrt anim.phase: d(R(w*p)*centered)/dp + scroll.
    let d_uv_dp = w * vec2f(-s * centered.x + c * centered.y, -c * centered.x - s * centered.y) + scroll;
    let final_dx = rot_dx + d_uv_dp * anim.dx;
    let final_dy = rot_dy + d_uv_dp * anim.dy;
    return TextureCoordinates(scrolled, final_dx, final_dy, coord.lod_bias, coord.lod_scale);
}

fn sample_mtoon_map(map: texture_2d<f32>, filter_sampler: sampler, coord: TextureCoordinates) -> vec4f {
    var mapped = coord;
    if (mtoon.flags.w & SHARP_BILINEAR) != 0u {
        mapped.uv = sharp_bilinear_uv(coord, vec2f(textureDimensions(map, 0)));
    }
    return sample_material(map, filter_sampler, mapped);
}

fn mtoon_base_color(input: Varyings, g: MaterialGradients, anim: MToonUvAnim) -> vec4f {
    let coord = mtoon_animated_coordinates(input, g, MTOON_SLOT_BASE, anim);
    var sampled = sample_mtoon_map(base_image, base_sampler, coord);
    if (mtoon.flags.w & BASE_COLOR_PREMULTIPLIED) != 0u {
        var straight = vec3f(0.0);
        if sampled.a > 0.0 {
            straight = sampled.rgb / sampled.a;
        }
        sampled = vec4f(straight, sampled.a);
    }
    let vertex_color = select(vec4f(1.0), input.color, (mtoon.flags.w & USE_VERTEX_COLORS) != 0u);
    let color = sampled * mtoon.base_color * input.instance_color * vertex_color;
    return vec4f(color.rgb, coverage_value(color.a, 0.0));
}

fn mtoon_tangent_frame(
    input: Varyings,
    g: MaterialGradients,
    front: bool,
    n: vec3f,
    coord: TextureCoordinates,
    animated_warp: bool,
) -> mat3x3f {
    var tangent = input.tangent.xyz;
    var handedness = input.tangent.w;
    if handedness == 0.0 || animated_warp || (mtoon.flags.y & MTOON_DERIVATIVE_TANGENT) != 0u {
        let du = coord.dx;
        let dv = coord.dy;
        let determinant = du.x * dv.y - du.y * dv.x;
        if !(abs(determinant) > 0.0) {
            return mat3x3f(vec3f(0.0), vec3f(0.0), n);
        }
        tangent = (g.dx * dv.y - g.dy * du.y) * sign(determinant);
        let bitangent = (g.dy * du.x - g.dx * dv.x) * sign(determinant);
        handedness = sign(dot(cross(n, tangent), bitangent));
    } else {
        handedness = sign(handedness) * select(-1.0, 1.0, front);
    }
    tangent = unit(tangent - n * dot(n, tangent), vec3f(0.0));
    let bitangent = cross(n, tangent) * handedness;
    return mat3x3f(tangent, bitangent, n);
}

fn mtoon_mapped_normal(
    input: Varyings,
    g: MaterialGradients,
    front: bool,
    n: vec3f,
    anim: MToonUvAnim,
) -> vec3f {
    let coord = mtoon_animated_coordinates(input, g, MTOON_SLOT_NORMAL, anim);
    let raw_normal = sample_mtoon_map(normal_image, normal_sampler, coord).xyz * 2.0 - 1.0;
    if (mtoon.flags.y & MTOON_HAS_NORMAL_MAP) == 0u {
        return n;
    }
    var tex_normal = raw_normal;
    if (mtoon.flags.y & MTOON_NORMAL_TWO_CHANNEL) != 0u {
        tex_normal.z = sqrt(max(0.0, 1.0 - dot(tex_normal.xy, tex_normal.xy)));
    }
    let animated_warp = (anim.phase != 0.0 && mtoon.uv_animation.z != 0.0)
        || anim.dx != 0.0
        || anim.dy != 0.0;
    let frame = mtoon_tangent_frame(input, g, front, n, coord, animated_warp);
    let mapped = vec3f(tex_normal.xy * mtoon.emissive_normal.w, tex_normal.z);
    return unit(frame * mapped, n);
}

// Match the replay fields while keeping animation data out of the authored hook ABI.
struct SurfaceOverrideOutput {
    base_color: vec4f,
    world_normal: vec3f,
    metallic: f32,
    roughness: f32,
    ao: f32,
    emissive: vec3f,
    alpha_cutoff: f32,
    animation: MToonUvAnim,
};

fn mtoon_sample_surface_output(
    input: Varyings,
    g: MaterialGradients,
    front: bool,
) -> SurfaceOverrideOutput {
    let anim = MToonUvAnim(g.uv_animation.x, g.uv_animation.y, g.uv_animation.z);
    let geometric = geometric_normal(g);
    let facing = facing_normal(input, front, geometric);
    let base = mtoon_base_color(input, g, anim);
    let normal = mtoon_mapped_normal(input, g, front, facing, anim);
    let emissive_coord = mtoon_animated_coordinates(input, g, MTOON_SLOT_EMISSIVE, anim);
    let emissive = sample_mtoon_map(mtoon_emissive_image, mtoon_emissive_sampler, emissive_coord).rgb
        * mtoon.emissive_normal.rgb;
    return SurfaceOverrideOutput(base, normal, 0.0, 1.0, 1.0, emissive, mtoon_alpha_cutoff(), anim);
}

fn mtoon_camera_basis() -> mat3x3f {
    let cam_fwd = unit(view.forward.xyz, vec3f(0.0, 0.0, -1.0));
    let raw_right = vec3f(view.world_to_clip[0].x, view.world_to_clip[1].x, view.world_to_clip[2].x);
    let raw_up = vec3f(view.world_to_clip[0].y, view.world_to_clip[1].y, view.world_to_clip[2].y);
    // Projecting out cam_fwd strips TAA jitter and off-axis projection shear from the view basis.
    let cam_right = unit(raw_right - cam_fwd * dot(raw_right, cam_fwd), vec3f(1.0, 0.0, 0.0));
    let fallback_up = unit(cross(cam_right, cam_fwd), vec3f(0.0, 1.0, 0.0));
    let cam_up = unit(raw_up - cam_fwd * dot(raw_up, cam_fwd), fallback_up);
    return mat3x3f(cam_right, cam_up, cam_fwd);
}

fn mtoon_matcap_uv(n: vec3f, v: vec3f) -> vec2f {
    let basis = mtoon_camera_basis();
    let cam_right = basis[0];
    let cam_up = basis[1];
    let up_proj = cam_up - v * dot(cam_up, v);
    let alt_up = unit(cross(v, cam_right), cam_up);
    let view_up = unit(up_proj, alt_up);
    let view_right = unit(cross(view_up, v), cam_right);
    return vec2f(
        dot(view_right, n) * 0.5 + 0.5,
        0.5 - dot(view_up, n) * 0.5,
    );
}

fn mtoon_toon_ramp(no_l: f32, shading_shift: f32, toony: f32) -> f32 {
    let feather = max(1.0 - clamp(toony, 0.0, 1.0), 1e-4);
    let center = clamp(-shading_shift, -2.0, 2.0);
    return smoothstep(center - feather, center + feather, no_l);
}

struct MToonLitResult {
    color: vec3f,
    lighting: vec3f,
};

fn mtoon_shade_lit(
    input: Varyings,
    raw_uv: vec4f,
    surface: SurfaceOverrideOutput,
    g: MaterialGradients,
    anim: MToonUvAnim,
    v: vec3f,
    screen: vec4f,
    opaque_depth: bool,
) -> MToonLitResult {
    let draw = draws[input.draw_surface.x];
    let n = surface.world_normal;
    let geometric = geometric_normal(g);
    let lit_color = surface.base_color.rgb;

    let shade_coord = mtoon_animated_coordinates(input, g, MTOON_SLOT_SHADE, anim);
    let shade_tex = sample_mtoon_map(mtoon_shade_image, mtoon_shade_sampler, shade_coord).rgb;
    let vertex_rgb = select(vec3f(1.0), input.color.rgb, (mtoon.flags.w & USE_VERTEX_COLORS) != 0u);
    let shade_color = shade_tex * mtoon.shade_color_shift.rgb * input.instance_color.rgb * vertex_rgb;

    let shift_coord = mtoon_animated_coordinates(input, g, MTOON_SLOT_SHADING_SHIFT, anim);
    let shift_tex = sample_mtoon_map(mtoon_shading_shift_image, mtoon_shading_shift_sampler, shift_coord).r;
    let shift_delta = select(0.0, shift_tex * mtoon.shading_params.y, (mtoon.flags.y & MTOON_HAS_SHADING_SHIFT_TEX) != 0u);
    let shading_shift = mtoon.shade_color_shift.w + shift_delta;

    let rim_coord = mtoon_animated_coordinates(input, g, MTOON_SLOT_RIM, anim);
    let rim_tex = sample_mtoon_map(mtoon_rim_image, mtoon_rim_sampler, rim_coord).rgb;

    let toony = clamp(mtoon.shading_params.x, 0.0, 1.0);
    let gi_eq = clamp(mtoon.shading_params.z, 0.0, 1.0);

    // GI equalization: interpolate directional GI toward a spherical mean.
    let gi_dir = view.ambient.rgb
        + diffuse_gi(draw, raw_uv.xy, raw_uv.zw, input.relative, n, input.position.xy)
        + screen.rgb;
    var gi_uniform = gi_dir;
    if gi_eq > 0.0 {
        gi_uniform = view.ambient.rgb + diffuse_gi_dc(draw, raw_uv.xy, raw_uv.zw, input.relative, input.position.xy) + screen.rgb;
    }
    let gi_equalized = mix(gi_dir, gi_uniform, gi_eq) * screen.a;

    var color = gi_equalized * lit_color;
    var lighting = gi_equalized;

    let receives_shadows = (draw.flags & NO_SHADOW_RECEIVER) == 0u;
    let rotation = shadow_rotation(input.position.xy);
    let local_range = cluster_lights(input.position.xy, input.relative);
    let light_count = view.counts.w + local_range.y - local_range.x;

    @if(VIEW_CLOUD_SHADOW) let cloud_visibility = cloud_shadow_visibility(
        cloud_shadow_map, ibl_sampler, view.cloud_shadow_bounds, input.relative.xz,
    );

    for (var visit = 0u; visit < light_count; visit += 1u) {
        let index = clustered_light_index(visit, local_range.x);
        let light = lights[index];
        let incident = toward_light_relative(light, input.relative);
        if incident.w == 0.0 {
            continue;
        }
        let cookie = light_cookie(light, input.relative);
        var shadow = 1.0;
        if receives_shadows {
            let primary = view.counts.z == index + 1u;
            if primary {
                shadow = directional_shadow(
                    input.relative, geometric, incident.xyz, rotation, light.shadow_filter.xyz, g,
                );
                if opaque_depth {
                    shadow *= mtoon_contact_visibility(input.position.xy);
                }
            } else if light.shadow_base != 0u {
                shadow = local_shadow(
                    light, input.relative, geometric, incident.xyz, rotation, g,
                );
            }
            shadow = min(shadow, mixed_shadow_visibility(draw, raw_uv.xy, raw_uv.zw, light.shadowmask_key));
            @if(VIEW_CLOUD_SHADOW) if light.kind == DIRECTIONAL
                && all(abs(light.direction_outer.xyz - view.cloud_shadow_direction.xyz) <= vec3f(1e-5)) {
                shadow *= cloud_visibility;
            }
        }
        let no_l = dot(n, incident.xyz);
        let ramp = mtoon_toon_ramp(no_l, shading_shift, toony) * shadow;
        let radiance = light.radiance * (incident.w / PI) * cookie;
        color += mix(shade_color, lit_color, ramp) * radiance;
        lighting += radiance * ramp;
    }

    // MatCap sphere-mapped reflection + parametric Fresnel rim mixed with directional lighting.
    let matcap_sample = textureSampleLevel(mtoon_matcap_image, mtoon_matcap_sampler, mtoon_matcap_uv(n, v), 0.0).rgb;
    let matcap = select(vec3f(0.0), matcap_sample * mtoon.matcap_color.rgb, (mtoon.flags.y & MTOON_HAS_MATCAP_TEX) != 0u);

    let no_v = clamp(dot(n, v), 0.0, 1.0);
    let rim_base = clamp(1.0 - no_v + mtoon.rim_outline_params.x, 0.0, 1.0);
    let rim_fresnel = pow(rim_base, max(mtoon.rim_color_power.w, 1e-4));
    let parametric_rim = mtoon.rim_color_power.rgb * rim_fresnel;
    let rim_light_weight = mix(vec3f(1.0), lighting, clamp(mtoon.rim_outline_params.y, 0.0, 1.0));
    let rim = (parametric_rim + matcap) * rim_tex * rim_light_weight;

    return MToonLitResult(color + rim + surface.emissive, lighting);
}

fn mtoon_shade(
    input: Varyings,
    raw_uv: vec4f,
    surface: SurfaceOverrideOutput,
    g: MaterialGradients,
    opaque_depth: bool,
) -> vec3f {
    let anim = surface.animation;
    let shading = view.reflection_view.z;
    if shading >= SHADING_SHADOW_CASCADES {
        // MToon forwards the one-based override minus one without indexing PBR surfaces.
        return debug_color(input, surface.world_normal, (input.draw_surface.y + 1u) >> 24u);
    }
    if shading == SHADING_UNLIT {
        return surface.base_color.rgb;
    }
    if shading == SHADING_AMBIENT_OCCLUSION {
        return vec3f(clamp(mtoon_load_screen_indirect_ao(input.position.xy, opaque_depth).a, 0.0, 1.0));
    }
    if shading == SHADING_NORMALS {
        return clamp(surface.world_normal * 0.5 + vec3f(0.5), vec3f(0.0), vec3f(1.0));
    }

    let screen = mtoon_load_screen_indirect_ao(input.position.xy, opaque_depth);
    let v = unit(toward_camera(input.relative), surface.world_normal);
    let lit = mtoon_shade_lit(input, raw_uv, surface, g, anim, v, screen, opaque_depth);
    return apply_fog(lit.color, input.relative);
}

fn mtoon_shade_outline(
    input: Varyings,
    raw_uv: vec4f,
    surface: SurfaceOverrideOutput,
    g: MaterialGradients,
    opaque_depth: bool,
) -> vec3f {
    let anim = surface.animation;
    let shading = view.reflection_view.z;
    if shading >= SHADING_SHADOW_CASCADES {
        // MToon forwards the one-based override minus one without indexing PBR surfaces.
        return debug_color(input, surface.world_normal, (input.draw_surface.y + 1u) >> 24u);
    }
    if shading == SHADING_UNLIT {
        return mtoon.outline_color.rgb;
    }
    if shading == SHADING_AMBIENT_OCCLUSION {
        return vec3f(saturate(mtoon_load_screen_indirect_ao(input.position.xy, opaque_depth).a));
    }
    if shading == SHADING_NORMALS {
        return clamp(surface.world_normal * 0.5 + vec3f(0.5), vec3f(0.0), vec3f(1.0));
    }
    let screen = mtoon_load_screen_indirect_ao(input.position.xy, opaque_depth);
    let v = unit(toward_camera(input.relative), surface.world_normal);
    let lit = mtoon_shade_lit(input, raw_uv, surface, g, anim, v, screen, opaque_depth);
    let outline_mix = clamp(mtoon.rim_outline_params.z, 0.0, 1.0);
    let shaded_outline = mtoon.outline_color.rgb * mix(vec3f(1.0), lit.color, outline_mix);
    return apply_fog(shaded_outline, input.relative);
}
