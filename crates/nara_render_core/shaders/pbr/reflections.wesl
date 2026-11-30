import package::core::math::unit;
import package::pbr::bindings::view;
import package::pbr::clusters::cluster_index;

struct ReflectionProbeData {
    world_to_box: mat4x4f,
    center_blend: vec4f,
    array_layer: vec4u,
};

struct ReflectionData {
    // Number of local probes, followed by the camera layers in packet order.
    info: vec4u,
    camera_slots: array<u32, 16>,
    probes: array<ReflectionProbeData>,
};

@group(0) @binding(10) var ibl_specular_cube: texture_cube_array<f32>;
@group(0) @binding(12) var ibl_sampler: sampler;
@group(0) @binding(15) var<storage, read> probe_clusters: array<u32>;
@group(0) @binding(16) var<storage, read> reflection_data: ReflectionData;

fn sample_reflection(direction: vec3f, roughness: f32, layer: u32) -> vec3f {
    let mip = roughness * f32(textureNumLevels(ibl_specular_cube) - 1u);
    return textureSampleLevel(ibl_specular_cube, ibl_sampler, direction, i32(layer), mip).rgb;
}

fn sample_camera_reflection(direction: vec3f, roughness: f32) -> vec3f {
    return sample_reflection(direction, roughness, reflection_data.camera_slots[view.reflection_view.x]);
}

fn box_project(probe: ReflectionProbeData, local: vec3f, origin: vec3f, direction: vec3f) -> vec3f {
    let ray = (probe.world_to_box * vec4f(direction, 0.0)).xyz;
    let moving = abs(ray) > vec3f(1e-30);
    let faces = select(vec3f(-1.0), vec3f(1.0), ray > vec3f(0.0));
    let distances = (faces - local) / select(vec3f(1.0), ray, moving);
    let exit = select(vec3f(1e30), distances, moving);
    let travel = min(exit.x, min(exit.y, exit.z));
    return unit((origin - probe.center_blend.xyz) + direction * travel, direction);
}

fn local_reflection(pixel: vec2f, world: vec3f, ray: vec3f, roughness: f32, fallback: vec3f) -> vec3f {
    if reflection_data.info.x == 0u {
        return fallback;
    }
    let cell = cluster_index(pixel, world);
    let first = probe_clusters[cell];
    let end = probe_clusters[cell + 1u];
    var weight_sum = 0.0;
    var radiance = vec3f(0.0);
    for (var index = first; index < end; index += 1u) {
        let probe = reflection_data.probes[probe_clusters[index]];
        let local = (probe.world_to_box * vec4f(world, 1.0)).xyz;
        let edge = 1.0 - max(abs(local.x), max(abs(local.y), abs(local.z)));
        if edge <= 0.0 {
            continue;
        }
        var weight = 1.0;
        if probe.center_blend.w > 0.0 {
            weight = smoothstep(0.0, probe.center_blend.w, edge);
        }
        let projected = box_project(probe, local, world, ray);
        radiance += weight * sample_reflection(projected, roughness, probe.array_layer.x);
        weight_sum += weight;
    }
    if weight_sum <= 0.0 {
        return fallback;
    }
    return mix(fallback, radiance / weight_sum, min(weight_sum, 1.0));
}
