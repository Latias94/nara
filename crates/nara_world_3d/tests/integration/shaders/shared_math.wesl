import package::core::particle_math::{PARTICLE_GROUP_SIZE, particle_prefix_sum, particle_random};
import package::core::scattering::henyey_greenstein;
import package::pbr::froxel_lut::{
    nara_surface_Atmosphere, nara_surface_aerial_extend, nara_surface_froxel_bilerp,
    nara_surface_froxel_coords, nara_surface_froxel_combine, nara_surface_skip_froxel,
};
import package::pbr::relative_space::{relative_eye, relative_translation};
import package::pbr::reflection_probe::{
    ProbeHeader, box_project, decode_reflection_probe, probe_center_word_index, reflection_probe_weight,
};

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
    var header = ProbeHeader();
    header.reflection_count = 2u;
    header.irradiance_offset = 10u;
    header.irradiance_count = 1u;
    let word = probe_center_word_index(header, 1u, 1u);
    var words: array<vec4u, 30>;
    words[28] = bitcast<vec4u>(vec4f(0.00048828125, 0.0, 0.0, 0.0));
    let center = bitcast<vec3f>(words[word].xyz);
    let offset = vec3f(f32(i32(lane) - 32i) * 0.125, 0.125, -0.25);
    let pbr_local = (probe.world_to_box * offset).xyz;
    let water_offset = (vec3f(0.00048828125, 0.0, 0.0) + offset) - center;
    let water_local = (probe.world_to_box * water_offset).xyz;
    results[PARTICLE_GROUP_SIZE + lane] = vec4u(
        bitcast<u32>(reflection_probe_weight(pbr_local, probe.center_blend.w)),
        bitcast<u32>(reflection_probe_weight(water_local, probe.center_blend.w)),
        bitcast<u32>(reflection_probe_weight(water_local, 0.0)),
        probe.array_layer.x,
    );
    // Shadowed local fog has R = -E * alpha. Include a completely opaque
    // neighbor and a clear one, and vary both interpolation axes.
    let uv = vec2f(f32(lane % 8u), f32(lane / 8u)) / 7.0;
    let residual = vec4f(-0.5, -1.0, -2.0, 1.0);
    let front = nara_surface_froxel_bilerp(residual * 0.25, residual * 0.5,
        vec4f(0.0), residual * 0.75, uv);
    let back = nara_surface_froxel_bilerp(residual * 0.75, residual,
        vec4f(0.0), residual * 0.875, uv);
    let interval = vec4f(1.0, 9.0, 1.0, log(9.0));
    let sample = nara_surface_froxel_coords(vec3u(2u), uv, 6.0, interval);
    let local = nara_surface_froxel_combine(front, back, sample, interval);
    let halo = local.rgb - residual.rgb * (1.0 - local.a);
    results[2u * PARTICLE_GROUP_SIZE + 13u + lane] = bitcast<vec4u>(vec4f(halo, local.a));

    // Evaluate the actual surface helper on both sides of the last froxel.
    if lane < 4u {
        let depth = array<f32, 4>(159.5, 160.0, 160.5, 600.0)[lane];
        let range = vec4f(0.25, 160.0, 1.5, log(640.0));
        let medium = nara_surface_Atmosphere(range, vec4f(0.0005, 0.001, 0.002, 0.0005),
            vec4f(0.0, 1.0, 0.0, 1.0), vec4f(0.0));
        let coords = nara_surface_froxel_coords(vec3u(32, 18, 16), vec2f(0.5), depth, range);
        let path = nara_surface_aerial_extend(medium, depth, coords, vec4f(0.0), vec4f(0.0),
            vec4f(0.5, 0.75, 1.0, 1.25), false);
        results[2u * PARTICLE_GROUP_SIZE + 9u + lane] = bitcast<vec4u>(vec4f(path.transmission, path.scatter.b));
    }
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
        results[2u * PARTICLE_GROUP_SIZE] = vec4u(bitcast<vec3u>(projected), word);
        // A perspective eye offset smaller than an absolute f32 ULP at 100 km.
        let inverse = mat4x4f(vec4f(1,0,0,0), vec4f(0,1,0,0),
            vec4f(0.01, 0.0, 0.0, 20.0), vec4f(0,0,-1,0));
        results[2u * PARTICLE_GROUP_SIZE + 5u] = bitcast<vec4u>(relative_eye(inverse));
        let delta = relative_translation(vec3f(1000000.0, -100000.125, 4294967296.0),
            vec3f(999999.9375, -99999.875, 4294967296.0), vec3f(0.000244140625));
        results[2u * PARTICLE_GROUP_SIZE + 6u] = bitcast<vec4u>(vec4f(delta, 0.0));
        // Orthographic inverse projection has eye.w == 0.0 -> vec4f(0.0).
        let ortho_inverse = mat4x4f(vec4f(1,0,0,0), vec4f(0,1,0,0),
            vec4f(0.0, 0.0, -10.0, 0.0), vec4f(0,0,0,1));
        results[2u * PARTICLE_GROUP_SIZE + 7u] = bitcast<vec4u>(relative_eye(ortho_inverse));
        // Opposite-sign inputs at >= 2^30 must shift to prevent signed i32 cell overflow.
        let wide = relative_translation(
            vec3f(1073741824.0, -1073741824.0, 2147483648.0),
            vec3f(-1073741824.0, 1073741824.0, -2147483648.0),
            vec3f(0.0),
        );
        results[2u * PARTICLE_GROUP_SIZE + 8u] = bitcast<vec4u>(vec4f(wide, 0.0));
    }
}
