import package::pbr::view_lighting::{
    DirectionalCascades, cloud_shadow_visibility, directional_visibility_with_depth_position,
    hemisphere_radiance, shadow_rotation,
};
import package::pbr::fog_profile::{ViewFog, apply_fog_with};
import package::pbr::scene_lighting::{
    cluster_words, ibl_sampler, lightmap_array, lights, pbr_view, scene_lighting_surface,
    scene_local_range, scene_local_visibility, shadow_sampler,
};
import package::pbr::fragment::toward_light_relative;
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::irradiance::{IRRADIANCE_TERMS, irradiance_basis};
import package::core::math::unit;

const LUMA: vec3f = vec3f(0.2126, 0.7152, 0.0722);

struct SpriteView {
    raster: mat4x4f,
    current: mat4x4f,
    previous: mat4x4f,
    normal_view: mat4x4f,
    previous_depth: vec4f,
    eye: vec4f,
    forward: vec4f,
    sun: vec4f,
    intensity: vec4f,
    ambient: vec4f,
    horizon: vec4f,
    zenith: vec4f,
    fog: ViewFog,
    csm: DirectionalCascades,
    caster: vec4f,
    caster_intensity: vec4f,
    cloud_bounds: vec4f,
    cloud_light: vec4f,
}
struct Instance {
    anchor: vec4f,
    center: vec4f,
    right: vec4f,
    up: vec4f,
    old_center: vec4f,
    old_right: vec4f,
    old_up: vec4f,
    region: vec4f,
    logical_size_flip: vec4f, // logical sheet size in xy, UV and tangent signs in zw
    tint: vec4f,
    outline: vec4f,
    rim: vec4f,
    surface: vec4f, // alpha threshold, outline width, flash, reactive
    lighting: vec4f, // bend, wrap, receive shadows, normal map
    flags: vec4f, // filter mode (0=linear, 1=sharp, 2=nearest), double sided, history valid, upright light-facing shadow
    silhouette: vec4f, // linear color and strength
    gap_width: vec4f, // view depth gap, width in texels and relative quad padding
    depth_params: vec4f, // near_offset, far_offset, axis (0=plane_normal, 1=view_ray), bloom_contribution
    lighting_guard: vec4f, // directional_shadow_strength, min_diffuse_luminance, max_diffuse_multiplier, reserved
}
@group(0) @binding(0) var<uniform> camera: SpriteView;
@group(0) @binding(1) var<storage, read> sprites: array<Instance>;
@group(1) @binding(0) var albedo: texture_2d<f32>;
@group(1) @binding(1) var normals: texture_2d<f32>;
@group(1) @binding(2) var linear_clamp: sampler;
@if(DEPTH_MAP) @group(1) @binding(3) var depth_map: texture_2d<f32>;
@group(2) @binding(0) var clouds: texture_2d<f32>;
@group(3) @binding(4) var cascades: texture_depth_2d_array;
@group(3) @binding(9) var<uniform> irradiance: array<vec4f, IRRADIANCE_TERMS>;
@group(3) @binding(14) var indirect: texture_2d<f32>;
@group(3) @binding(25) var contact: texture_storage_2d<r32float, read>;

struct Vertex {
    @builtin(position) position: vec4f,
    @if(PER_SAMPLE) @location(0) @interpolate(perspective, sample) uv: vec2f,
    @else @location(0) uv: vec2f,
    @if(PER_SAMPLE) @location(1) @interpolate(perspective, sample) relative: vec3f,
    @else @location(1) relative: vec3f,
    @if(PER_SAMPLE) @location(2) @interpolate(perspective, sample) current: vec4f,
    @else @location(2) current: vec4f,
    @if(PER_SAMPLE) @location(3) @interpolate(perspective, sample) previous: vec4f,
    @else @location(3) previous: vec4f,
    @location(4) @interpolate(flat) index: u32,
}
@if(DEPTH_MAP)
struct ColorDepthOut {
    @location(0) color: vec4f,
    @builtin(frag_depth) depth: f32,
}
@if(DEPTH_MAP)
struct ReactiveDepthOut {
    @location(0) reactive: f32,
    @builtin(frag_depth) depth: f32,
}
fn sprite_vertex(vertex: u32, index: u32, scale: vec2f) -> Vertex {
    let p = array<vec2f,6>(vec2f(-1,-1),vec2f(1,-1),vec2f(1,1),vec2f(-1,-1),vec2f(1,1),vec2f(-1,1))[vertex] * scale;
    let s = sprites[index];
    let pos = s.center.xyz + s.right.xyz * p.x + s.up.xyz * p.y;
    let old = s.old_center.xyz + s.old_right.xyz * p.x + s.old_up.xyz * p.y;
    let uv = p * vec2f(0.5,-0.5) * s.logical_size_flip.zw + 0.5;
    return Vertex(camera.raster * vec4f(pos,1), mix(s.region.xy,s.region.zw,uv), pos,
        camera.current * vec4f(pos,1), camera.previous * vec4f(old,1), index);
}
@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) index: u32) -> Vertex {
    return sprite_vertex(vertex,index,vec2f(1));
}
@if(!DEPTH_MAP)
@vertex fn vs_silhouette(@builtin(vertex_index) vertex: u32, @builtin(instance_index) index: u32) -> Vertex {
    let params = sprites[index].gap_width;
    var v = sprite_vertex(vertex,index,1.0 + params.zw);
    let gap = params.x;
    // Move only the tested depth towards the eye. Preserve XY/W and the UV footprint
    // even under perspective, and clip gaps that would cross the near plane.
    if gap > 0.0 && v.position.w > 0.0 {
        let closer = v.position - camera.raster * vec4f(camera.forward.xyz * gap,0);
        if closer.w > 0.0 {
            v.position.z = (closer.z / closer.w) * v.position.w;
        } else {
            v.position.z = 2.0 * v.position.w;
        }
    }
    return v;
}
@if(DEPTH_MAP)
@vertex fn vs_silhouette(@builtin(vertex_index) vertex: u32, @builtin(instance_index) index: u32) -> Vertex {
    let params = sprites[index].gap_width;
    return sprite_vertex(vertex,index,1.0 + params.zw);
}
fn atlas_uv_for(tex: texture_2d<f32>, uv: vec2f, s: Instance) -> vec2f {
    let half_texel = 0.5 / vec2f(textureDimensions(tex));
    let lo = s.region.xy + half_texel;
    let hi = s.region.zw - half_texel;
    return select(0.5*(s.region.xy+s.region.zw),clamp(uv,lo,max(lo,hi)),lo <= hi);
}
fn nearest_texel(tex: texture_2d<f32>, uv: vec2f, s: Instance) -> vec4f {
    let dims = vec2i(textureDimensions(tex));
    let max_coord = max(dims - vec2i(1), vec2i(0));
    let fdims = vec2f(dims);
    let lo = clamp(vec2i(floor(s.region.xy * fdims + 1e-4)), vec2i(0), max_coord);
    let hi = clamp(vec2i(floor(s.region.zw * fdims - 1e-4)), lo, max_coord);
    let coord = clamp(vec2i(floor(uv * fdims)), lo, hi);
    return textureLoad(tex, coord, 0);
}
fn sample_sprite_tex(tex: texture_2d<f32>, uv: vec2f, s: Instance) -> vec4f {
    if s.flags.x > 1.5 {
        return nearest_texel(tex, uv, s);
    }
    return textureSampleLevel(tex, linear_clamp, atlas_uv_for(tex, uv, s), 0.0);
}

fn filtered_uv(v: Vertex, s: Instance) -> vec2f {
    let extent = vec2f(textureDimensions(albedo));
    // Shift the origin to texel centers. The transition spans one screen pixel.
    let texel = v.uv * extent + 0.5;
    let fw = max(fwidth(texel),vec2f(0.0001));
    let blend = clamp((fract(texel)-0.5)/fw+0.5,vec2f(0),vec2f(1));
    let sharp = s.flags.x > 0.5 && s.flags.x < 1.5;
    return select(v.uv, (floor(texel)+blend-0.5)/extent, sharp);
}
fn pixel_uv(v: Vertex, s: Instance) -> vec2f {
    let uv = filtered_uv(v,s);
    return select(atlas_uv_for(albedo, uv, s), uv, s.flags.x > 1.5);
}
fn neighbor(uv: vec2f, s: Instance) -> f32 {
    if any(uv < s.region.xy) || any(uv >= s.region.zw) { return 0.0; }
    return sample_sprite_tex(albedo, uv, s).a;
}
fn ring_alpha(uv: vec2f, s: Instance, d: vec2f) -> f32 {
    let x = vec2f(d.x,0.0);
    let y = vec2f(0.0,d.y);
    let axial = max(max(neighbor(uv+x,s),neighbor(uv-x,s)),max(neighbor(uv+y,s),neighbor(uv-y,s)));
    let diagonal = max(max(neighbor(uv+x+y,s),neighbor(uv-x-y,s)),max(neighbor(uv+x-y,s),neighbor(uv-x+y,s)));
    return max(axial,diagonal);
}
// An overflowing HDR product followed by a zero weight can also produce NaN.
fn hdr(value: vec4f) -> vec4f {
    let nan = (bitcast<vec4u>(value) & vec4u(0x7fffffffu)) > vec4u(0x7f800000u);
    return select(clamp(value,vec4f(0.0),vec4f(65504.0)),vec4f(0.0),nan);
}
fn silhouette_color(v: Vertex, front: bool) -> vec4f {
    let s = sprites[v.index];
    // Test logical bounds before clamping, including on the padded outer rim.
    let uv = filtered_uv(v,s);
    if (!front && s.flags.y == 0.0) || neighbor(uv,s) >= s.surface.x { discard; }
    let d = s.gap_width.y / s.logical_size_flip.xy;
    if ring_alpha(uv,s,d) >= s.surface.x { return hdr(s.silhouette); }
    let glow = ring_alpha(v.uv,s,d*1.5);
    if glow == 0.0 || s.surface.x > 1.0 { discard; }
    return hdr(vec4f(s.silhouette.rgb,s.silhouette.a*0.22*glow));
}
@if(!DEPTH_MAP)
@fragment fn fs_occluded_silhouette(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return silhouette_color(v, front);
}
@if(DEPTH_MAP)
@fragment fn fs_occluded_silhouette(v: Vertex, @builtin(front_facing) front: bool) -> ColorDepthOut {
    let s = sprites[v.index];
    let color = silhouette_color(v, front);
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    let tested = relative - camera.forward.xyz * max(s.gap_width.x, 0.0);
    return ColorDepthOut(color, displaced_frag_depth(tested));
}
@if(!DEPTH_MAP)
@fragment fn fs_silhouette_reactive(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) f32 {
    return saturate(silhouette_color(v, front).a);
}
@if(DEPTH_MAP)
@fragment fn fs_silhouette_reactive(v: Vertex, @builtin(front_facing) front: bool) -> ReactiveDepthOut {
    let s = sprites[v.index];
    let reactive = saturate(silhouette_color(v, front).a);
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    let tested = relative - camera.forward.xyz * max(s.gap_width.x, 0.0);
    return ReactiveDepthOut(reactive, displaced_frag_depth(tested));
}
// All solid passes share the same coverage decision.
fn coverage(uv: vec2f, s: Instance, front: bool) -> vec4f {
    if !front && s.flags.y == 0.0 { discard; }
    let base = sample_sprite_tex(albedo, uv, s);
    if base.a >= s.surface.x { return vec4f(base.rgb*s.tint.rgb,0.0); }
    if s.outline.a > 0.0 && s.surface.y > 0.0 {
        let d = s.surface.y / s.logical_size_flip.xy;
        let x = vec2f(d.x,0.0);
        let y = vec2f(0.0,d.y);
        if max(max(neighbor(uv+x,s),neighbor(uv-x,s)),max(neighbor(uv+y,s),neighbor(uv-y,s))) >= s.surface.x {
            return vec4f(s.outline.rgb*s.outline.a,1.0);
        }
    }
    discard;
}
// Missing visibility means unoccluded. Invalid radiance contributes no light.
fn visibility_sample(value: f32) -> f32 {
    let invalid = (bitcast<u32>(value) & 0x7f800000u) == 0x7f800000u;
    return select(saturate(value), 1.0, invalid);
}
fn shading_normal(s: Instance, uv: vec2f, front: bool) -> vec3f {
    let t = unit(s.right.xyz,vec3f(1,0,0));
    let b = unit(s.up.xyz,vec3f(0,1,0));
    let n = unit(cross(t,b),vec3f(0,0,1))*select(-1.0,1.0,front);
    var result = n;
    if s.lighting.w > 0.0 {
        let local = sample_sprite_tex(normals, uv, s).xyz*2.0-1.0;
        result = unit(mat3x3f(t,b,n)*(local*vec3f(s.logical_size_flip.zw,1.0)),n);
    }
    return unit(mix(result,vec3f(0,1,0),s.lighting.x),n);
}
fn diffuse_response(n: vec3f, light_dir: vec3f, wrap: f32) -> f32 {
    return max((dot(n, light_dir) + wrap) / (1.0 + wrap), 0.0);
}
fn rim_response(n: vec3f, light_dir: vec3f, s: Instance) -> vec3f {
    return s.rim.rgb * s.rim.w * max(-dot(n, light_dir), 0.0);
}
fn environment_direction(world: vec3f) -> vec3f {
    let s = pbr_view.environment.y;
    let c = pbr_view.environment.z;
    return vec3f(c * world.x - s * world.z, world.y, s * world.x + c * world.z);
}
fn sprite_diffuse_environment(n: vec3f) -> vec3f {
    if pbr_view.counts.y == 1u || pbr_view.counts.y == 3u {
        let basis = irradiance_basis(environment_direction(n));
        var diffuse = vec3f(0.0);
        for (var i = 0u; i < IRRADIANCE_TERMS; i += 1u) {
            diffuse += irradiance[i].rgb * basis[i];
        }
        return max(diffuse, vec3f(0.0)) * pbr_view.environment.x;
    }
    if pbr_view.counts.y == 2u {
        // Cosine-convolved procedural sky gradient, matching pbr/ibl.wesl::diffuse_environment.
        let y = n.y;
        let odd = (pbr_view.sky_zenith.rgb - pbr_view.sky_ground.rgb) * 0.5;
        let even = (pbr_view.sky_zenith.rgb + pbr_view.sky_ground.rgb) * 0.5 - pbr_view.sky_color.rgb;
        let p2 = 0.5 * (3.0 * y * y - 1.0);
        return max(
            pbr_view.sky_color.rgb + odd * ((2.0 / 3.0) * y) + even * (0.5 + 0.15625 * p2),
            vec3f(0.0),
        ) * pbr_view.environment.x;
    }
    return 0.25 * hemisphere_radiance(camera.horizon.rgb, camera.zenith.rgb, n);
}
fn apply_diffuse_guard(irradiance_in: vec3f, min_lum: f32, max_cap: f32) -> vec3f {
    var result = max(irradiance_in, vec3f(0.0));
    let eff_min = select(min_lum, min(min_lum, max_cap), max_cap > 0.0);
    if eff_min > 0.0 {
        let lum = dot(result, LUMA);
        if lum < eff_min {
            if lum > 1e-4 {
                let hi = max(min(eff_min * 0.1, 0.01), 2e-4);
                let chroma_keep = smoothstep(1e-4, hi, lum);
                let scaled = result * (eff_min / lum);
                result = mix(vec3f(eff_min), scaled, chroma_keep);
            } else {
                result = vec3f(eff_min);
            }
        }
    }
    if max_cap > 0.0 {
        let lum = dot(result, LUMA);
        let knee = max(eff_min, 0.5 * max_cap);
        if lum > knee {
            let headroom = max_cap - knee;
            let lum_out = select(
                max_cap,
                knee + headroom * ((lum - knee) / ((lum - knee) + headroom)),
                headroom > 1e-5,
            );
            result *= lum_out / max(lum, 1e-5);
        }
    }
    return result;
}
@if(DEPTH_MAP)
fn depth_map_axis(v: Vertex, s: Instance, right: vec3f, up: vec3f) -> vec3f {
    let t = unit(right, vec3f(1, 0, 0));
    let b = unit(up, vec3f(0, 1, 0));
    let plane_n = unit(cross(t, b), vec3f(0, 0, 1));
    let ortho_dir = unit(-camera.forward.xyz, vec3f(0, 0, 1));
    let persp_dir = unit(camera.eye.xyz - v.relative, ortho_dir);
    let view_dir = select(persp_dir, ortho_dir, camera.eye.w == 0.0);
    return select(plane_n, view_dir, s.depth_params.z > 0.5);
}
@if(DEPTH_MAP)
fn depth_map_offset(v: Vertex, s: Instance) -> f32 {
    let sample = nearest_texel(depth_map, v.uv, s).r;
    return mix(s.depth_params.x, s.depth_params.y, sample);
}
@if(DEPTH_MAP)
fn displaced_frag_depth(displaced: vec3f) -> f32 {
    let clip = camera.raster * vec4f(displaced, 1.0);
    if !(clip.w > 0.0) || !(clip.z >= 0.0 && clip.z <= clip.w) {
        discard;
    }
    return clip.z / clip.w;
}
fn shade_color(v: Vertex, s: Instance, front: bool, relative: vec3f) -> vec4f {
    // A light-facing caster crosses the visible billboard. Move receivers behind
    // that plane along their light ray so the card cannot shadow its own back half.
    let L = camera.caster.xyz;
    let horizontal = dot(L.xz, L.xz);
    let to_plane = dot(s.anchor.xz - relative.xz, L.xz) / max(horizontal, 0.00001);
    let shift = select(0.0, max(to_plane, 0.0), s.flags.w > 0.0 && horizontal > 0.00001);
    let receiver = relative + shift * L;
    let face = unit(cross(unit(s.right.xyz, vec3f(1, 0, 0)), unit(s.up.xyz, vec3f(0, 1, 0))), vec3f(0, 0, 1));
    // Evaluate all implicit screen-space derivatives in uniform control flow before coverage discard.
    let dx = dpdx(receiver);
    let dy = dpdy(receiver);
    let local_surface = scene_lighting_surface(v.position.xy, relative, face);
    let uv = pixel_uv(v, s);
    let base = coverage(uv, s, front);
    let n = shading_normal(s, uv, front);
    let pixel = vec2i(v.position.xy);
    let sample_fill = textureLoad(indirect, min(pixel, vec2i(textureDimensions(indirect)) - 1), 0);
    let invalid = (bitcast<vec3u>(sample_fill.rgb) & vec3u(0x7f800000u)) == vec3u(0x7f800000u);
    let indirect_rgb = select(clamp(sample_fill.rgb, vec3f(0), vec3f(65504)), vec3f(0), invalid);
    let fill = vec4f(indirect_rgb, visibility_sample(sample_fill.a));
    let env_diffuse = sprite_diffuse_environment(n);
    var total_irradiance = (camera.ambient.rgb + env_diffuse) * fill.a + fill.rgb;
    var rim_light = vec3f(0.0);
    let footprint = mat3x3f(local_surface.dx, local_surface.dy, vec3f(0.0));
    var visibility = 1.0;
    var cloud = 1.0;
    let receive_shadows = s.lighting.z > 0.0;
    let dir_shadow_strength = select(0.0, s.lighting_guard.x, receive_shadows);
    if dir_shadow_strength > 0.0 {
        cloud = cloud_shadow_visibility(clouds, linear_clamp, camera.cloud_bounds, relative.xz);
        if camera.caster.w > 0.0 {
            let geometric = face * select(-1.0, 1.0, dot(face, L) >= 0.0);
            let caster_cloud = select(1.0, cloud, dot(camera.cloud_light.xyz, camera.caster.xyz) > 0.999);
            let raw_visibility = directional_visibility_with_depth_position(
                cascades, shadow_sampler, camera.csm, relative, receiver, geometric, camera.caster.xyz,
                local_surface.rotation, dx, dy, 16u,
            ) * visibility_sample(textureLoad(contact, min(pixel, vec2i(textureDimensions(contact)) - 1)).r)
                * caster_cloud;
            visibility = mix(1.0, raw_visibility, dir_shadow_strength);
        }
    }
    let wrap = s.lighting.y;
    var sun_cookie = vec3f(1.0);
    if camera.caster.w != 2.0 && pbr_view.counts.w > 0u {
        sun_cookie = cookie_modulation(lights[0], relative, footprint, lightmap_array, ibl_sampler);
    }
    var caster_cookie = vec3f(1.0);
    if camera.caster.w != 0.0 && pbr_view.counts.z > 0u {
        caster_cookie = cookie_modulation(
            lights[pbr_view.counts.z - 1u],
            relative,
            footprint,
            lightmap_array,
            ibl_sampler,
        );
    }
    let sun_vis = select(
        mix(
            1.0,
            select(1.0, cloud, dot(camera.cloud_light.xyz, camera.sun.xyz) > 0.999),
            dir_shadow_strength,
        ),
        visibility,
        camera.caster.w == 2.0,
    );
    let sun_rad = camera.intensity.rgb * select(sun_cookie, caster_cookie, camera.caster.w == 2.0) * sun_vis;
    total_irradiance += sun_rad * diffuse_response(n, camera.sun.xyz, wrap);
    rim_light += rim_response(n, camera.sun.xyz, s) * sun_rad;
    if camera.caster.w == 1.0 {
        let caster_rad = camera.caster_intensity.rgb * caster_cookie * visibility;
        total_irradiance += caster_rad * diffuse_response(n, camera.caster.xyz, wrap);
        rim_light += rim_response(n, camera.caster.xyz, s) * caster_rad;
    }
    let local_range = scene_local_range(v.position.xy, relative);
    for (var word = local_range.x; word < local_range.y; word += 1u) {
        let light = lights[cluster_words[word]];
        let incident = toward_light_relative(light, relative);
        if incident.w <= 0.0 {
            continue;
        }
        var local_vis = incident.w;
        if receive_shadows && light.shadow_base != 0u {
            var local_receiver = relative;
            var local_dx = local_surface.dx;
            var local_dy = local_surface.dy;
            var local_geo = face * select(-1.0, 1.0, dot(face, incident.xyz) >= 0.0);
            if s.flags.w > 0.0 && s.lighting_guard.w > 0.0 {
                // Match CPU FaceLight/ShadowProxy card plane: passes through s.anchor with
                // horizontal normal along (light.xz - anchor.xz).
                let card_n = (light.position_range.xyz - s.anchor.xyz).xz;
                let card_n_len2 = dot(card_n, card_n);
                if card_n_len2 > 1e-5 {
                    let denom = dot(incident.xyz.xz, card_n);
                    if denom > 1e-4 * sqrt(card_n_len2) {
                        let signed_plane = dot(s.anchor.xz - relative.xz, card_n);
                        if signed_plane > 0.0 {
                            let max_shift = max(length(light.position_range.xyz - relative) - 0.05, 0.0);
                            let t = min(signed_plane / denom, max_shift);
                            local_receiver = relative + t * incident.xyz;
                            let inv_denom = 1.0 / denom;
                            local_dx = local_surface.dx - (dot(local_surface.dx.xz, card_n) * inv_denom) * incident.xyz;
                            local_dy = local_surface.dy - (dot(local_surface.dy.xz, card_n) * inv_denom) * incident.xyz;
                            local_geo = unit(vec3f(card_n.x, 0.0, card_n.y), local_geo);
                        }
                    }
                }
            }
            local_vis *= scene_local_visibility(
                light, local_receiver, local_geo, incident.xyz,
                local_surface.rotation, local_dx, local_dy,
            );
        }
        let cookie = cookie_modulation(light, relative, footprint, lightmap_array, ibl_sampler);
        let local_rad = light.radiance * cookie * local_vis;
        total_irradiance += local_rad * diffuse_response(n, incident.xyz, wrap);
        rim_light += rim_response(n, incident.xyz, s) * local_rad;
    }
    total_irradiance = apply_diffuse_guard(total_irradiance, s.lighting_guard.y, s.lighting_guard.z);
    let lit = base.rgb * total_irradiance + rim_light;
    let shaded = mix(select(lit, base.rgb, base.a > 0.0), vec3f(1.0), s.surface.z);
    return hdr(vec4f(apply_fog_with(shaded, relative, camera.fog, camera.eye, camera.forward.xyz), 1.0));
}
fn encode_velocity(s: Instance, curr: vec4f, prev: vec4f, depth_shift: f32) -> vec4f {
    // Reverse-Z near plane is z = w, even when an orthographic near distance is negative.
    let depth = prev.w - prev.z;
    if s.flags.z == 0.0 || prev.w <= 0.0 || curr.w <= 0.0 ||
        depth < 0.0 || (bitcast<u32>(depth) & 0x7f800000u) == 0x7f800000u {
        return vec4f(0.0);
    }
    let delta = (curr.xy/curr.w - prev.xy/prev.w)*vec2f(0.5,-0.5);
    if any((bitcast<vec2u>(delta) & vec2u(0x7f800000u)) == vec2u(0x7f800000u)) { return vec4f(0.0); }
    let clamped = clamp(delta, vec2f(-65504.0), vec2f(65504.0));
    let z = dot(camera.previous_depth, prev) - depth_shift;
    // A negative near plane can admit points behind the eye. Keep their
    // displacement for motion-only consumers, but reject depth-based history.
    if !(z > 0.0) { return vec4f(clamped, 0.0, 0.0); }
    return vec4f(clamped, log2(z), 1.0);
}
@if(!DEPTH_MAP)
@fragment fn fs_main(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let s = sprites[v.index];
    return shade_color(v, s, front, v.relative);
}
@if(DEPTH_MAP)
@fragment fn fs_main(v: Vertex, @builtin(front_facing) front: bool) -> ColorDepthOut {
    let s = sprites[v.index];
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    let color = shade_color(v, s, front, relative);
    return ColorDepthOut(color, displaced_frag_depth(relative));
}
@if(!DEPTH_MAP)
@fragment fn fs_depth(v: Vertex, @builtin(front_facing) front: bool) {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
}
@if(DEPTH_MAP)
@fragment fn fs_depth(v: Vertex, @builtin(front_facing) front: bool) -> @builtin(frag_depth) f32 {
    let s = sprites[v.index];
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    _ = coverage(pixel_uv(v,s),s,front);
    return displaced_frag_depth(relative);
}
@if(!DEPTH_MAP)
@fragment fn fs_shadow(v: Vertex) {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,true);
}
@if(DEPTH_MAP)
@fragment fn fs_shadow(v: Vertex) -> @builtin(frag_depth) f32 {
    let s = sprites[v.index];
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    _ = coverage(pixel_uv(v,s),s,true);
    return displaced_frag_depth(relative);
}
@if(!DEPTH_MAP)
@fragment fn fs_normals(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let s = sprites[v.index];
    let uv = pixel_uv(v,s);
    _ = coverage(uv,s,front);
    let n = (camera.normal_view*vec4f(shading_normal(s,uv,front),0.0)).xyz;
    return vec4f(unit(n,vec3f(0,0,1))*select(-1.0,1.0,n.z>=0.0),1.0);
}
@if(DEPTH_MAP)
@fragment fn fs_normals(v: Vertex, @builtin(front_facing) front: bool) -> ColorDepthOut {
    let s = sprites[v.index];
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    let uv = pixel_uv(v,s);
    _ = coverage(uv,s,front);
    let n = (camera.normal_view*vec4f(shading_normal(s,uv,front),0.0)).xyz;
    let out_n = vec4f(unit(n,vec3f(0,0,1))*select(-1.0,1.0,n.z>=0.0),1.0);
    return ColorDepthOut(out_n, displaced_frag_depth(relative));
}
@if(!DEPTH_MAP)
@fragment fn fs_velocity(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
    return encode_velocity(s, v.current, v.previous, 0.0);
}
@if(DEPTH_MAP)
@fragment fn fs_velocity(v: Vertex, @builtin(front_facing) front: bool) -> ColorDepthOut {
    let s = sprites[v.index];
    let offset = depth_map_offset(v, s);
    let axis = depth_map_axis(v, s, s.right.xyz, s.up.xyz);
    let relative = v.relative + axis * offset;
    _ = coverage(pixel_uv(v,s),s,front);
    var velocity: vec4f;
    if s.depth_params.z > 0.5 {
        // ViewRay plates stay fixed to the rasterized card XY; adjust only linear depth.
        let toward_eye = unit(-camera.forward.xyz, vec3f(0.0, 0.0, 1.0));
        let depth_shift = offset * max(dot(axis, toward_eye), 0.0);
        velocity = encode_velocity(s, v.current, v.previous, depth_shift);
    } else {
        let curr = camera.current * vec4f(relative, 1.0);
        let old_disp = depth_map_axis(v, s, s.old_right.xyz, s.old_up.xyz) * offset;
        let prev = v.previous + camera.previous * vec4f(old_disp, 0.0);
        velocity = encode_velocity(s, curr, prev, 0.0);
    }
    return ColorDepthOut(velocity, displaced_frag_depth(relative));
}
@if(!DEPTH_MAP)
@fragment fn fs_reactive(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
    return s.surface.w;
}
@if(DEPTH_MAP)
@fragment fn fs_reactive(v: Vertex, @builtin(front_facing) front: bool) -> ReactiveDepthOut {
    let s = sprites[v.index];
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    _ = coverage(pixel_uv(v,s),s,front);
    return ReactiveDepthOut(s.surface.w, displaced_frag_depth(relative));
}
@if(!DEPTH_MAP)
@fragment fn fs_bloom_mask(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
    return saturate(s.depth_params.w);
}
@if(DEPTH_MAP)
@fragment fn fs_bloom_mask(v: Vertex, @builtin(front_facing) front: bool) -> ReactiveDepthOut {
    let s = sprites[v.index];
    let relative = v.relative + depth_map_axis(v, s, s.right.xyz, s.up.xyz) * depth_map_offset(v, s);
    _ = coverage(pixel_uv(v,s),s,front);
    return ReactiveDepthOut(saturate(s.depth_params.w), displaced_frag_depth(relative));
}
