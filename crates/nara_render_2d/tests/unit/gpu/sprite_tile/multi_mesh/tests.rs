use nara_render_core::gpu::OffscreenRunner;

use super::*;

#[test]
fn multimesh_upload_coalesces_small_gaps_and_limits_fragmented_writes() {
    let base = MultiMesh2dInstance::default();
    let changed = MultiMesh2dInstance {
        rotation: 1.0,
        ..base
    };
    let mut data = MultiMesh2dInstances::new(vec![base; 1000]).unwrap();
    let revision = data.revision();
    data.set_ranges(&[(35, &[changed]), (17, &[changed]), (0, &[changed])])
        .unwrap();
    assert_eq!(upload_spans(&data, revision), [0..18, 35..36]);
    let revision = data.revision();
    for i in 0..17 {
        data.set_range(100 + i * 20, &[changed]).unwrap();
    }
    assert_eq!(
        upload_spans(&data, revision).as_slice(),
        std::slice::from_ref(&(100..421))
    );
    let revision = data.revision();
    data.set_ranges(&[(1, &[changed; 300]), (600, &[changed; 300])])
        .unwrap();
    assert_eq!(
        upload_spans(&data, revision).as_slice(),
        std::slice::from_ref(&(1..900))
    );
}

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
