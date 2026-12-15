use super::*;

#[cfg(not(target_family = "wasm"))]
impl CullBuffers {
    pub(in crate::gpu::gpu_driven) fn static_uploads(&self) -> (usize, usize) {
        (self.bounds_upload.writes, self.templates_upload.writes)
    }
}

#[test]
fn alternating_workloads_preserve_both_cull_buffer_high_water_marks() {
    let fit = |capacity: Capacities, instances, slots, arguments| {
        capacity.grow(1 << 20, instances, slots, arguments).unwrap()
    };
    let many_instances = fit(Capacities::default(), 1024, 1024, 10);
    let both = fit(many_instances, 10, 30, 1024);
    assert_eq!(both.instances, 1024);
    assert_eq!(both.slots, 1024);
    assert_eq!(both.arguments, 1024);
    assert_eq!(fit(both, 1024, 1024, 10), both);
    assert_eq!(fit(both, 10, 30, 1024), both);
}
