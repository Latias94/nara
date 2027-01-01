import package::core::math::unit;

const REFLECTION_PROBE_WORDS: u32 = 5u;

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
    irradiance_clusters: array<u32, 16>,
    ambient_cubes: array<u32, 16>,
};

const IRRADIANCE_STRIDE: u32 = 14u;

// Per-view relative centers follow both record arrays, reflections first.
fn probe_center_word_index(header: ProbeHeader, view_index: u32, probe_index: u32) -> u32 {
    let base = header.irradiance_offset + header.irradiance_count * IRRADIANCE_STRIDE;
    let count = header.reflection_count + header.irradiance_count;
    return base + view_index * count + probe_index;
}

struct ProbeData {
    header: ProbeHeader,
    // Reflection and irradiance records, diffuse clusters and RGB9E5 grid blocks.
    words: array<vec4u>,
};

fn decode_reflection_probe(x: vec4u, y: vec4u, z: vec4u, center: vec4u, layer: vec4u) -> ReflectionProbeData {
    return ReflectionProbeData(
        mat3x4f(bitcast<vec4f>(x), bitcast<vec4f>(y), bitcast<vec4f>(z)),
        bitcast<vec4f>(center),
        layer,
    );
}

fn reflection_probe_weight(local: vec3f, blend: f32) -> f32 {
    let edge = 1.0 - max(abs(local.x), max(abs(local.y), abs(local.z)));
    if edge <= 0.0 { return 0.0; }
    if blend <= 0.0 { return 1.0; }
    return smoothstep(0.0, blend, edge);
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
