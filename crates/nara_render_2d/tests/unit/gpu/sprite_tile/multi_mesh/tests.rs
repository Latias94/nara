use nara_render_host::OffscreenRunner;

use super::*;

impl MultiMeshBuffers {
    // Authoring accepts only positive UV extents. Exercise signed vertex attributes
    // directly on the resident buffer without relaxing that contract.
    pub(in crate::gpu::sprite_tile) fn mirror_atlas_uvs(&self, queue: &wgpu::Queue, revision: u64) {
        let resident = &self.revisions[&revision];
        let mut attributes = resident.streams.attributes.clone();
        for attr in &mut attributes {
            attr.uv_min[0] = 1.0 - attr.uv_min[0];
            attr.uv_size[0] = -attr.uv_size[0];
        }
        let capacity = resident.buffer.size() / STRIDE;
        queue.write_buffer(
            &resident.buffer,
            capacity * (TRANSFORM + TINT),
            bytemuck::cast_slice(&attributes),
        );
    }
}

fn upload_spans(data: &MultiMesh2dInstances, previous: u64) -> Vec<Range<usize>> {
    let mut plan = UploadPlan::default();
    for range in data.dirty_spans_since(previous) {
        plan.push(range, [true, false, false]);
    }
    plan.coalesce(data.as_slice().len());
    plan.spans.into_iter().next().unwrap()
}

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
#[ignore = "requires a native WGPU adapter"]
fn budget_evicts_the_least_recent_idle_revision_before_the_working_set() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let mut buffers = MultiMeshBuffers::default();
    let retained_revisions = [7, 8, 9].map(std::sync::Arc::new);
    for revision in &retained_revisions {
        buffers.revisions.insert(
            **revision,
            ResidentInstances {
                usage: Usage::default(),
                streams: Streams::default(),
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

#[test]
fn multi_mesh_streams_track_tint_transform_and_signed_zero_independently() {
    let mut streams = Streams::default();
    streams.resize(2).unwrap();
    let mut item = MultiMesh2dInstance::default();
    assert_eq!(streams.update(0, &[item; 2], true), [true; 3]);
    item.color.r = 0.25;
    assert_eq!(streams.update(1, &[item], false), [false, true, false]);
    item.rotation = 1.0;
    assert_eq!(streams.update(1, &[item], false), [true, false, false]);
    item.custom_data.x = -0.0;
    assert_eq!(streams.update(1, &[item], false), [false, false, true]);
    assert_eq!(streams.update(1, &[item], false), [false; 3]);
    assert_eq!(streams.tints[0], [1.0; 4]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn low_utilization_counts_consecutive_submissions_once_and_keeps_50k_stable() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let mut resident = ResidentInstances {
        buffer: gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 65536 * STRIDE,
            usage: wgpu::BufferUsages::VERTEX,
            mapped_at_creation: false,
        }),
        streams: Streams::default(),
        usage: Usage::default(),
        revision: Weak::new(),
        last_used: 0,
    };
    for frame in 1..=128 {
        assert_eq!(resident.shrink_target(frame, 50_000), None);
    }
    for frame in 129..192 {
        for _ in 0..2 {
            assert_eq!(resident.shrink_target(frame, 32), None);
        }
    }
    assert_eq!(resident.shrink_target(192, 16384), None);
    for frame in 193..256 {
        assert_eq!(resident.shrink_target(frame, 32), None);
    }
    assert_eq!(resident.shrink_target(256, 32), Some(1024));
}

#[test]
fn multi_mesh_mirrors_reclaim_a_spike_after_64_low_frames() {
    let mut streams = Streams::default();
    let mut usage = Usage::default();
    streams.resize(50_000).unwrap();
    let storage = (
        streams.transforms.as_ptr(),
        streams.tints.as_ptr(),
        streams.attributes.as_ptr(),
    );
    for _ in 0..128 {
        streams.resize(50_000).unwrap();
        usage.observe(50_000);
        assert_eq!(usage.finish(65_536, 1024), None);
        assert_eq!(
            storage,
            (
                streams.transforms.as_ptr(),
                streams.tints.as_ptr(),
                streams.attributes.as_ptr()
            )
        );
    }
    streams.resize(32).unwrap();
    for frame in 1..=64 {
        usage.observe(32);
        let target = usage.finish(65_536, 1024);
        assert_eq!(target, (frame == 64).then_some(1024));
        if let Some(target) = target {
            streams.shrink_to(target);
        }
    }
    assert_eq!(streams.transforms.capacity(), 1024);
    assert_eq!(streams.tints.capacity(), 1024);
    assert_eq!(streams.attributes.capacity(), 1024);
}
