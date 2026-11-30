import package::core::math::unit;
import package::pbr::bindings::{
    DrawData, base_image, base_sampler, draws, emissive_image, emissive_sampler, lights,
    metal_rough_image, metal_rough_sampler, occlusion_image, occlusion_sampler, view,
};
import package::pbr::brdf::{direct_brdf};
import package::pbr::fog::apply_fog;
import package::pbr::fragment::{MaterialInput, base_color, select_uv, surface_normals, toward_light};
import package::pbr::ibl::{diffuse_environment, environment, specular_environment};
import package::pbr::shadows::{directional_shadow, local_shadow};
// The stock module retains both vertex entry points under their original names.
import package::pbr::vertex::{ShadowVertex, Varyings, vs_mesh, vs_shadow};

fn shade(input: Varyings, draw: DrawData, base: vec3<f32>, front: bool) -> vec3<f32> {
    let metal_rough_uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 1u);
    let metal_rough = textureSample(metal_rough_image, metal_rough_sampler, metal_rough_uv);
    let metal = clamp(draw.surface.x * metal_rough.b, 0.0, 1.0);
    let rough = clamp(draw.surface.y * metal_rough.g, 0.045, 1.0);
    let ao_uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 3u);
    let ao = mix(1.0, textureSample(occlusion_image, occlusion_sampler, ao_uv).r, draw.surface.w);
    let emissive_uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 4u);
    let emissive = textureSample(emissive_image, emissive_sampler, emissive_uv).rgb;
    let normals = surface_normals(input, draw, front);
    let n = normals.shading;
    let v = unit(select(-view.forward.xyz, view.eye.xyz - input.world, view.eye.w != 0.0), n);
    let f0 = mix(vec3(0.04), base, metal);
    var indirect = view.ambient.rgb * base * (1.0 - metal);
    if view.counts.y != 0u {
        let specular = specular_environment(n, v, rough, f0);
        let ks = clamp(specular.reflectance, vec3(0.0), vec3(1.0));
        indirect += diffuse_environment(n) * base * (vec3(1.0) - ks) * (1.0 - metal);
        indirect += specular.radiance * ks;
    }
    var outgoing = indirect * ao + draw.emissive_cutoff.rgb * emissive;
    for (var index = 0u; index < view.counts.x; index += 1u) {
        let light = lights[index];
        let l = toward_light(light, input.world);
        if l.w == 0.0 {
            continue;
        }
        var visibility = 1.0;
        if view.counts.z == index + 1u {
            visibility = directional_shadow(input.world, normals.geometric, l.xyz);
        } else if light.shadow_base != 0u {
            visibility = local_shadow(light, input.world, normals.geometric, l.xyz);
        }
        outgoing += direct_brdf(base, f0, metal, rough, n, v, l.xyz) * light.radiance * (l.w * visibility);
    }
    let shaded = material_color(MaterialInput(input.world, n, input.uv0, input.uv1, base, outgoing, rough, metal));
    return apply_fog(shaded, input.world);
}

@fragment
fn fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let draw = draws[input.draw_index];
    let base = base_color(input, draw);
    return vec4(shade(input, draw, base.rgb, front), 1.0);
}

@fragment
fn fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let draw = draws[input.draw_index];
    let base = base_color(input, draw);
    let shaded = shade(input, draw, base.rgb, front);
    if base.a < draw.emissive_cutoff.w {
        discard;
    }
    return vec4(shaded, 1.0);
}

@fragment
fn fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let draw = draws[input.draw_index];
    let base = base_color(input, draw);
    return vec4(shade(input, draw, base.rgb, front) * base.a, base.a);
}

@fragment
fn fs_shadow_mask(input: ShadowVertex) {
    let draw = draws[input.draw_index];
    let uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 0u);
    let alpha = textureSample(base_image, base_sampler, uv).a * draw.base_color.a * input.alpha;
    if alpha < draw.emissive_cutoff.w {
        discard;
    }
}

@if(DEPTH_MASK)
@fragment
fn fs_depth_mask(input: Varyings) {
    let draw = draws[input.draw_index];
    if base_color(input, draw).a < draw.emissive_cutoff.w {
        discard;
    }
}

struct SkyVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) clip: vec2<f32>,
};

@vertex
fn vs_sky(@builtin(vertex_index) vertex: u32) -> SkyVertex {
    let clip = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0))[vertex];
    return SkyVertex(vec4(clip, 0.0, 1.0), clip);
}

@fragment
fn fs_sky(input: SkyVertex) -> @location(0) vec4<f32> {
    if view.counts.y != 0u {
        let near = view.clip_to_world * vec4(input.clip, 1.0, 1.0);
        let far = view.clip_to_world * vec4(input.clip, 0.0, 1.0);
        let direction = unit(far.xyz - near.xyz * (far.w / near.w), view.forward.xyz);
        let color = environment(direction);
        return vec4(color.rgb * color.a, color.a);
    }
    return vec4(view.sky_color.rgb * view.sky_color.a, view.sky_color.a);
}

fn material_color(input: MaterialInput) -> vec3f {
    return input.shaded_color;
}
