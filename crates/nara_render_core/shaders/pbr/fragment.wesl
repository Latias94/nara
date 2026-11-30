import package::core::math::{unit};
import package::pbr::bindings::{
    DIRECTIONAL, DrawData, HAS_NORMAL_MAP, Light, SPOT, TWO_CHANNEL_NORMAL_MAP,
    base_image, base_sampler, normal_image, normal_sampler,
};
import package::pbr::vertex::{Varyings};

struct MaterialInput {
    world_position: vec3f,
    world_normal: vec3f,
    uv0: vec2f,
    uv1: vec2f,
    base_color: vec3f,
    shaded_color: vec3f,
    roughness: f32,
    metallic: f32,
};

fn select_uv(uv0: vec2<f32>, uv1: vec2<f32>, mask: u32, slot: u32) -> vec2<f32> {
    return select(uv0, uv1, (mask & (1u << slot)) != 0u);
}

fn base_color(input: Varyings, draw: DrawData) -> vec4<f32> {
    let uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 0u);
    return textureSample(base_image, base_sampler, uv) * draw.base_color * input.color;
}

struct SurfaceNormals {
    shading: vec3<f32>,
    geometric: vec3<f32>,
};

fn surface_normals(input: Varyings, draw: DrawData, front: bool) -> SurfaceNormals {
    let dx = dpdx(input.world);
    let dy = dpdy(input.world);
    let face_sign = select(-1.0, 1.0, front);
    let geometric = unit(cross(dy, dx), vec3(0.0, 1.0, 0.0));
    let n = unit(input.normal * face_sign, geometric);
    let uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 2u);
    let du = dpdx(uv);
    let dv = dpdy(uv);
    var texture_normal = textureSample(normal_image, normal_sampler, uv).xyz * 2.0 - 1.0;
    if (draw.flags & HAS_NORMAL_MAP) == 0u {
        return SurfaceNormals(n, geometric);
    }
    if (draw.flags & TWO_CHANNEL_NORMAL_MAP) != 0u {
        texture_normal.z = sqrt(max(0.0, 1.0 - dot(texture_normal.xy, texture_normal.xy)));
    }

    // Asset tangents are defined for UV0. Derive the basis for UV1 or absent tangents.
    var tangent = input.tangent.xyz;
    var handedness = input.tangent.w;
    if handedness == 0.0 || (draw.uv_mask & 4u) != 0u {
        let determinant = du.x * dv.y - du.y * dv.x;
        if determinant == 0.0 {
            return SurfaceNormals(n, geometric);
        }
        tangent = (dx * dv.y - dy * du.y) * sign(determinant);
        let bitangent = (dy * du.x - dx * dv.x) * sign(determinant);
        handedness = sign(dot(cross(n, tangent), bitangent));
    } else {
        handedness = sign(handedness) * face_sign;
    }
    tangent = unit(tangent - n * dot(n, tangent), vec3(0.0));
    let bitangent = cross(n, tangent) * handedness;
    let mapped = vec3(texture_normal.xy * draw.surface.z, texture_normal.z);
    let shading = unit(tangent * mapped.x + bitangent * mapped.y + n * mapped.z, n);
    return SurfaceNormals(shading, geometric);
}

fn toward_light(light: Light, world: vec3<f32>) -> vec4<f32> {
    if light.kind == DIRECTIONAL {
        return vec4(-light.direction_outer.xyz, 1.0);
    }
    let delta = light.position_range.xyz - world;
    let distance = length(delta);
    let l = unit(delta, vec3(0.0));
    let relative = distance / light.position_range.w;
    let window = max(0.0, 1.0 - pow(relative, 4.0));
    var attenuation = window * window / max(distance * distance, 0.01);
    if light.kind == SPOT {
        let cos_angle = dot(-l, light.direction_outer.xyz);
        let outer = light.direction_outer.w;
        let ramp = clamp((cos_angle - outer) / max(light.inner - outer, 0.00001), 0.0, 1.0);
        attenuation *= ramp * ramp;
    }
    return vec4(l, attenuation);
}
