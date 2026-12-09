use nara_render_core::gpu::OffscreenRunner;

use super::*;

#[test]
#[ignore = "requires native Vulkan"]
fn budget_evicts_the_least_recent_idle_revision_before_the_working_set() {
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    let mut buffers = MultiMeshBuffers::default();
    let retained_revisions = [7, 8, 9].map(std::sync::Arc::new);
    for revision in &retained_revisions {
        buffers.revisions.insert(
            **revision,
            ResidentInstances {
                buffer: gpu.device().create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: 64,
                    usage: wgpu::BufferUsages::VERTEX,
                    mapped_at_creation: false,
                }),
                revision: std::sync::Arc::downgrade(revision),
                last_used: **revision,
            },
        );
    }
    buffers.prune_to_budget(10, 128);
    assert!(!buffers.revisions.contains_key(&7));
    assert!(buffers.revisions.contains_key(&8));
    assert!(buffers.revisions.contains_key(&9));
    buffers.prune_to_budget(10, 0);
    assert!(!buffers.revisions.contains_key(&8));
    assert!(buffers.revisions.contains_key(&9));
}
