enable wgpu_ray_query;
@group(0) @binding(0) var acc: acceleration_structure;
@group(0) @binding(1) var<storage, read_write> result: u32;

@compute @workgroup_size(1)
fn trace() {
    var rq: ray_query;
    let ray = RayDesc(0u, 255u, 0.001, 10.0, vec3f(0.0), vec3f(0.0, 0.0, -1.0));
    rayQueryInitialize(&rq, acc, ray);
    while rayQueryProceed(&rq) {}
    result = rayQueryGetCommittedIntersection(&rq).kind;
}
