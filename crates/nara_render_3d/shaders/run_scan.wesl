// Every lane participates, including the zero-padded tail of the last chunk.
var<workgroup> scan: array<vec2u, 64>;
var<workgroup> batch_meta: vec2u;

fn inclusive_scan(lane: u32, value: vec2u) -> vec2u {
    scan[lane] = value;
    workgroupBarrier();
    for (var step = 1u; step < 64u; step *= 2u) {
        var add = vec2u(0u);
        if lane >= step { add = scan[lane - step]; }
        workgroupBarrier();
        scan[lane] += add;
        workgroupBarrier();
    }
    return scan[lane];
}
