/// Returns dispatch dimensions for a one-dimensional invocation domain.
#[must_use]
pub const fn dispatch_workgroups_1d(items: u32, workgroup_size: [u32; 3]) -> [u32; 3] {
    dispatch_workgroups_3d([items, 1, 1], workgroup_size)
}

/// Returns dispatch dimensions for a two-dimensional invocation domain.
#[must_use]
pub const fn dispatch_workgroups_2d(extent: [u32; 2], workgroup_size: [u32; 3]) -> [u32; 3] {
    dispatch_workgroups_3d([extent[0], extent[1], 1], workgroup_size)
}

/// Rounds each invocation count up to the next full workgroup. An empty domain or
/// invalid workgroup size returns `[0; 3]`, which callers can use to skip dispatch.
#[must_use]
pub const fn dispatch_workgroups_3d(extent: [u32; 3], workgroup_size: [u32; 3]) -> [u32; 3] {
    let [x, y, z] = extent;
    let [wx, wy, wz] = workgroup_size;
    if x == 0 || y == 0 || z == 0 || wx == 0 || wy == 0 || wz == 0 {
        return [0; 3];
    }
    [x.div_ceil(wx), y.div_ceil(wy), z.div_ceil(wz)]
}
