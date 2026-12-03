import package::core::math::{unit};
import package::pbr::bindings::{BASE_COLOR_PREMULTIPLIED, DIRECTIONAL, Light, SPOT, SurfaceData, UvRows, base_image, base_sampler};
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

fn transform_uv(uv: vec3f, rows: UvRows) -> vec2f {
    return vec2f(dot(rows.u.xyz, uv), dot(rows.v.xyz, uv));
}

fn material_uv(uv0: vec2f, uv1: vec2f, surface: SurfaceData, slot: u32) -> vec2f {
    let uv = select(uv0, uv1, (surface.flags.x & (1u << slot)) != 0u);
    return transform_uv(vec3f(uv, 1.0), surface.uv_transform[slot]);
}

fn base_color(input: Varyings, surface: SurfaceData) -> vec4f {
    let uv = material_uv(input.uv0, input.uv1, surface, 0u);
    var sampled = textureSample(base_image, base_sampler, uv);
    if (surface.flags.w & BASE_COLOR_PREMULTIPLIED) != 0u {
        var straight = vec3f(0.0);
        if sampled.a > 0.0 {
            straight = sampled.rgb / sampled.a;
        }
        sampled = vec4f(straight, sampled.a);
    }
    return sampled * surface.base_color * input.color;
}

struct MaterialGradients {
    dx: vec3f,
    dy: vec3f,
    uv_dx: vec4f,
    uv_dy: vec4f,
};

fn material_gradients(input: Varyings) -> MaterialGradients {
    let uv = vec4f(input.uv0, input.uv1);
    return MaterialGradients(dpdx(input.world), dpdy(input.world), dpdx(uv), dpdy(uv));
}

struct TextureCoordinates {
    uv: vec2f,
    dx: vec2f,
    dy: vec2f,
};

fn material_coordinates(input: Varyings, surface: SurfaceData, g: MaterialGradients, slot: u32) -> TextureCoordinates {
    let second = (surface.flags.x & (1u << slot)) != 0u;
    let rows = surface.uv_transform[slot];
    return TextureCoordinates(
        transform_uv(vec3f(select(input.uv0, input.uv1, second), 1.0), rows),
        transform_uv(vec3f(select(g.uv_dx.xy, g.uv_dx.zw, second), 0.0), rows),
        transform_uv(vec3f(select(g.uv_dy.xy, g.uv_dy.zw, second), 0.0), rows),
    );
}

fn sample_material(map: texture_2d<f32>, filter_sampler: sampler, coord: TextureCoordinates) -> vec4f {
    return textureSampleGrad(map, filter_sampler, coord.uv, coord.dx, coord.dy);
}

fn mapped_normal(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool,
    n: vec3f, slot: u32, normal_scale: f32, map: texture_2d<f32>, filter_sampler: sampler,
) -> vec3f {
    let bit = 1u << slot;
    if (surface.flags.z & bit) == 0u {
        return n;
    }
    let coord = material_coordinates(input, surface, g, slot);
    var texture_normal = sample_material(map, filter_sampler, coord).xyz * 2.0 - 1.0;
    if (surface.flags.z & (bit << 16u)) != 0u {
        texture_normal.z = sqrt(max(0.0, 1.0 - dot(texture_normal.xy, texture_normal.xy)));
    }

    // Asset tangents follow untransformed UV0. Use the sampled mapping for derivative tangents.
    var tangent = input.tangent.xyz;
    var handedness = input.tangent.w;
    if handedness == 0.0 || (surface.flags.y & bit) != 0u {
        let du = coord.dx;
        let dv = coord.dy;
        let determinant = du.x * dv.y - du.y * dv.x;
        if !(abs(determinant) > 0.0) {
            return n;
        }
        tangent = (g.dx * dv.y - g.dy * du.y) * sign(determinant);
        let bitangent = (g.dy * du.x - g.dx * dv.x) * sign(determinant);
        handedness = sign(dot(cross(n, tangent), bitangent));
    } else {
        handedness = sign(handedness) * select(-1.0, 1.0, front);
    }
    tangent = unit(tangent - n * dot(n, tangent), vec3(0.0));
    let bitangent = cross(n, tangent) * handedness;
    let mapped = vec3f(texture_normal.xy * normal_scale, texture_normal.z);
    return unit(tangent * mapped.x + bitangent * mapped.y + n * mapped.z, n);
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
