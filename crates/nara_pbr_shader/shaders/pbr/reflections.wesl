import package::pbr::cluster_grid::cluster_table_start;
import package::pbr::bindings::{cluster_words, view};
import package::pbr::clusters::cluster_index;

import package::pbr::reflection_probe::{
    ProbeData, REFLECTION_PROBE_WORDS, ReflectionProbeData, box_project, decode_reflection_probe, reflection_probe_weight,
};

@group(0) @binding(10) var ibl_specular_cube: texture_cube_array<f32>;
@group(0) @binding(12) var ibl_sampler: sampler;
@group(0) @binding(16) var<storage, read> probe_data: ProbeData;

const IRRADIANCE_STRIDE = 14u;

// A compact block of relative centers follows the shared probe records per view.
fn probe_center(index: u32) -> vec3f {
    let base = probe_data.header.irradiance_offset + probe_data.header.irradiance_count * IRRADIANCE_STRIDE;
    let count = probe_data.header.reflection_count + probe_data.header.irradiance_count;
    return bitcast<vec3f>(probe_data.words[base + view.reflection_view.x * count + index].xyz);
}

fn reflection_probe(index: u32) -> ReflectionProbeData {
    let first = index * REFLECTION_PROBE_WORDS;
    return decode_reflection_probe(
        probe_data.words[first],
        probe_data.words[first + 1u],
        probe_data.words[first + 2u],
        probe_data.words[first + 3u],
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

fn local_reflection(pixel: vec2f, relative: vec3f, ray: vec3f, roughness: f32, fallback: vec3f) -> vec3f {
    if probe_data.header.reflection_count == 0u || view.reflection_view.y == 0u {
        return fallback;
    }
    let start = cluster_table_start(view.reflection_view.y);
    let view_mask = 1u << view.reflection_view.x;
    let cell = start + cluster_index(pixel, relative);
    let first = start + cluster_words[cell];
    let end = start + cluster_words[cell + 1u];
    var remaining = 1.0;
    var radiance = vec3f(0.0);
    for (var index = first; index < end; index += 1u) {
        let probe = reflection_probe(cluster_words[index]);
        if (probe.array_layer.y & view_mask) == 0u {
            continue;
        }
        let origin_offset = relative - probe_center(cluster_words[index]);
        let local = (probe.world_to_box * origin_offset).xyz;
        let weight = reflection_probe_weight(local, probe.center_blend.w);
        if weight == 0.0 {
            continue;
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
