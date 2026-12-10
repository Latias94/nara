import package::core::math::unit;
import package::pbr::bindings::{cluster_words, view};
import package::pbr::clusters::cluster_index;

struct ReflectionProbeData {
    world_to_box: mat3x4f, // The W lanes hold the completed capture's offset from the box center.
    center_blend: vec4f,
    array_layer: vec4u,
};

struct ProbeHeader {
    reflection_count: u32,
    irradiance_offset: u32,
    irradiance_count: u32,
    irradiance_views: u32,
    camera_slots: array<u32, 16>,
};

struct ProbeData {
    header: ProbeHeader,
    // Reflection records followed by irradiance records. Offsets count vec4 words.
    words: array<vec4u>,
};

@group(0) @binding(10) var ibl_specular_cube: texture_cube_array<f32>;
@group(0) @binding(12) var ibl_sampler: sampler;
@group(0) @binding(16) var<storage, read> probe_data: ProbeData;

fn reflection_probe(index: u32) -> ReflectionProbeData {
    let first = index * 5u;
    return ReflectionProbeData(
        mat3x4f(bitcast<vec4f>(probe_data.words[first]),
            bitcast<vec4f>(probe_data.words[first + 1u]),
            bitcast<vec4f>(probe_data.words[first + 2u])),
        bitcast<vec4f>(probe_data.words[first + 3u]),
        probe_data.words[first + 4u],
    );
}

fn sample_reflection(direction: vec3f, roughness: f32, layer: u32) -> vec3f {
    let mip = roughness * f32(textureNumLevels(ibl_specular_cube) - 1u);
    return textureSampleLevel(ibl_specular_cube, ibl_sampler, direction, i32(layer), mip).rgb;
}

fn sample_camera_reflection(direction: vec3f, roughness: f32) -> vec3f {
    return sample_reflection(direction, roughness, probe_data.header.camera_slots[view.reflection_view.x]);
}

fn box_project(probe: ReflectionProbeData, local: vec3f, origin_offset: vec3f, direction: vec3f) -> vec3f {
    let ray = (probe.world_to_box * direction).xyz;
    let moving = abs(ray) > vec3f(1e-30);
    let faces = select(vec3f(-1.0), vec3f(1.0), ray > vec3f(0.0));
    let distances = (faces - local) / select(vec3f(1.0), ray, moving);
    let exit = select(vec3f(1e30), distances, moving);
    let travel = min(exit.x, min(exit.y, exit.z));
    let capture_offset = vec3f(probe.world_to_box[0].w, probe.world_to_box[1].w, probe.world_to_box[2].w);
    return unit(origin_offset - capture_offset + direction * travel, direction);
}

fn local_reflection(pixel: vec2f, world: vec3f, ray: vec3f, roughness: f32, fallback: vec3f) -> vec3f {
    if probe_data.header.reflection_count == 0u {
        return fallback;
    }
    let start = view.reflection_view.y;
    let cell = start + cluster_index(pixel, world);
    let first = start + cluster_words[cell];
    let end = start + cluster_words[cell + 1u];
    var remaining = 1.0;
    var radiance = vec3f(0.0);
    for (var index = first; index < end; index += 1u) {
        let probe = reflection_probe(cluster_words[index]);
        let origin_offset = world - probe.center_blend.xyz;
        let local = (probe.world_to_box * origin_offset).xyz;
        let edge = 1.0 - max(abs(local.x), max(abs(local.y), abs(local.z)));
        if edge <= 0.0 {
            continue;
        }
        var weight = 1.0;
        if probe.center_blend.w > 0.0 {
            weight = smoothstep(0.0, probe.center_blend.w, edge);
        }
        let contribution = min(weight, remaining);
        let projected = box_project(probe, local, origin_offset, ray);
        radiance += contribution * sample_reflection(projected, roughness, probe.array_layer.x);
        remaining -= contribution;
        if remaining == 0.0 {
            break;
        }
    }
    return radiance + remaining * fallback;
}
