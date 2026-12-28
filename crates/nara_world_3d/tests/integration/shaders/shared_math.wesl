import package::core::particle_math::{PARTICLE_GROUP_SIZE, particle_prefix_sum, particle_random};
import package::core::scattering::henyey_greenstein;
import package::pbr::froxel_lut::{
    nara_surface_froxel_coords, nara_surface_froxel_combine, nara_surface_skip_froxel,
};
import package::pbr::reflection_probe::{box_project, decode_reflection_probe, reflection_probe_weight};

@group(0) @binding(0) var<storage, read_write> results: array<vec4u>;

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn main(@builtin(local_invocation_index) lane: u32) {
    let count = u32(lane < 51u && lane % 3u != 1u);
    let prefix = particle_prefix_sum(lane, count);
    var seed = 0xd523c251u ^ lane;
    let random = particle_random(&seed);
    let second = particle_random(&seed);
    let cosine = array<f32, 8>(-1.01, -1.0, -0.75, -0.25, 0.25, 0.75, 1.0, 1.01)[lane % 8u];
    let g = array<f32, 8>(-1.1, -0.85, -0.45, 0.0, 0.45, 0.85, 0.98, 1.1)[lane / 8u];
    results[lane] = vec4u(prefix, bitcast<u32>(random), bitcast<u32>(second), bitcast<u32>(henyey_greenstein(cosine, g)));

    let probe = decode_reflection_probe(
        bitcast<vec4u>(vec4f(0.5, 0.0, 0.0, 0.25)),
        bitcast<vec4u>(vec4f(0.0, 1.0, 0.0, -0.5)),
        bitcast<vec4u>(vec4f(0.0, 0.0, 2.0, 0.125)),
        bitcast<vec4u>(vec4f(16384.0, 64.0, -8192.0, 0.5)),
        vec4u(7u, 0u, 0u, 0u),
    );
    let center = probe.center_blend.xyz;
    let camera = vec3f(16380.0, 64.0, -8192.0);
    let world = center + vec3f(f32(i32(lane) - 32i) * 0.125, 0.125, -0.25);
    let pbr_local = (probe.world_to_box * (world - center)).xyz;
    let water_offset = (world - camera) - (center - camera);
    let water_local = (probe.world_to_box * water_offset).xyz;
    results[PARTICLE_GROUP_SIZE + lane] = vec4u(
        bitcast<u32>(reflection_probe_weight(pbr_local, probe.center_blend.w)),
        bitcast<u32>(reflection_probe_weight(water_local, probe.center_blend.w)),
        bitcast<u32>(reflection_probe_weight(water_local, 0.0)),
        probe.array_layer.x,
    );
    if lane < 3u {
        let range = vec4f(1.0, 5.0, 1.0, log(5.0));
        let depth = array<f32, 3>(1.0, 3.0, 8.0)[lane];
        if lane == 0u {
            results[2u * PARTICLE_GROUP_SIZE + 4u] = vec4u(
                u32(nara_surface_skip_froxel(vec4f(0.0), 3.0)),
                u32(nara_surface_skip_froxel(range, 1.0)),
                u32(nara_surface_skip_froxel(range, 3.0)),
                u32(nara_surface_skip_froxel(range, 5.0)),
            );
        }
        let coords = nara_surface_froxel_coords(vec3u(1u), vec2f(0.0, 1.0), depth, range);
        let indices = abs(coords.low) + abs(coords.high);
        let index_error = f32(indices.x + indices.y + abs(coords.slice));
        let fog = nara_surface_froxel_combine(vec4f(0.0), vec4f(1.0, 0.0, 0.0, 0.0005), coords, range);
        results[2u * PARTICLE_GROUP_SIZE + 1u + lane] = bitcast<vec4u>(vec4f(index_error, coords.distance, fog.r, fog.a));
    }
    if lane == 0u {
        let ray = vec3f(1.0, 0.0, 0.0);
        let projected = box_project(probe, vec3f(0.0), vec3f(0.0), ray);
        results[2u * PARTICLE_GROUP_SIZE] = vec4u(bitcast<vec3u>(projected), 0u);
    }
}
