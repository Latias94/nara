use super::*;

#[test]
fn dirty_intervals_bridge_clip_and_reuse_storage() {
    let mut dirty = DirtyRangePolicy::new(0.75);
    for r in [12..16, 2..4, 9..13, 4..9, 19..19, 24..28] {
        dirty.mark(r);
    }
    assert_eq!(dirty.ranges(), [2..16, 24..28]);
    let capacity = dirty.ranges.capacity();
    dirty.prepare(20, 20);
    assert_eq!(dirty.ranges(), std::slice::from_ref(&(0..16)));
    for _ in 0..64 {
        dirty.clear();
        dirty.mark_elements::<u16>(1..3);
        dirty.mark(7..8);
        dirty.prepare(20, 20);
        assert_eq!(dirty.ranges(), std::slice::from_ref(&(0..8)));
        assert_eq!(dirty.ranges.capacity(), capacity);
    }
}

#[test]
fn dirty_threshold_recreation_and_new_tails_initialize_exact_bytes() {
    let mut dirty = DirtyRangePolicy::new(0.5);
    dirty.mark(0..4);
    dirty.mark(12..16);
    dirty.prepare(16, 16);
    assert_eq!(dirty.ranges(), std::slice::from_ref(&(0..16)));
    dirty.clear();
    dirty.prepare(0, 10);
    assert_eq!(dirty.ranges(), std::slice::from_ref(&(0..12)));
    dirty.clear();
    dirty.prepare(8, 10);
    let mut actual = [0xff; 12];
    for r in dirty.ranges() {
        write_range(&[1; 10], r.clone(), |offset, data| {
            assert_eq!(offset, 8);
            actual[8..].copy_from_slice(data);
        });
    }
    assert_eq!(&actual[8..], &[1, 1, 0, 0]);
    dirty.clear();
    dirty.prepare(10, 10);
    assert!(dirty.ranges().is_empty());
}

#[test]
fn growth_is_bounded_and_steady_state_needs_no_recreation() {
    assert_eq!(growth(0, 0, 100).unwrap(), None);
    assert_eq!(growth(0, 1, 100).unwrap(), Some(4));
    assert_eq!(growth(4, 33, 100).unwrap(), Some(64));
    for len in 0..=64 {
        assert_eq!(growth(64, len, 100).unwrap(), None);
    }
    assert_eq!(growth(64, 65, 101).unwrap(), Some(100));
    assert!(growth(64, 101, 101).is_err());
    assert!(ResidentBuffer::new("test", Usage::MAP_READ).is_err());
    for usage in [Usage::STORAGE, Usage::UNIFORM, Usage::INDEX, Usage::VERTEX] {
        let empty = ResidentBuffer::new("test", usage).unwrap();
        assert_eq!(empty.capacity_bytes(), 0);
        assert!(empty.allocation_id().is_none());
    }
}

#[test]
fn frame_payload_obeys_each_alignment_zeroes_padding_and_reuses_capacity() {
    let mut builder = FrameUploadBuilder::new(&wgpu::Limits {
        min_uniform_buffer_offset_alignment: 256,
        min_storage_buffer_offset_alignment: 64,
        max_buffer_size: 272,
        ..Default::default()
    });
    let mut capacity = None;
    for _ in 0..32 {
        builder.clear();
        let a = builder.push_uniform(&[1u32; 4]).unwrap();
        let b = builder.push_storage(&[2u32, 3]).unwrap();
        let c = builder.push_uniform(&[4u32; 4]).unwrap();
        assert_eq!((a.offset, b.offset, c.offset), (0, 64, 256));
        assert_eq!((a.size.get(), b.size.get()), (16, 8));
        assert_eq!(
            &builder.bytes()[64..72],
            bytemuck::cast_slice::<_, u8>(&[2u32, 3])
        );
        assert!(builder.bytes()[72..256].iter().all(|&v| v == 0));
        assert!(builder.push_storage::<u32>(&[]).is_err());
        assert!(builder.push_uniform(&0u32).is_err());
        assert_eq!(builder.bytes().len(), 272);
        assert_eq!(
            *capacity.get_or_insert(builder.bytes.capacity()),
            builder.bytes.capacity()
        );
    }
}

#[test]
fn invalid_binding_sizes_leave_pending_payload_intact() {
    let mut builder = FrameUploadBuilder::new(&wgpu::Limits {
        max_uniform_buffer_binding_size: 16,
        max_storage_buffer_binding_size: 16,
        ..Default::default()
    });
    builder.push_uniform(&42u32).unwrap();
    assert!(builder.push_storage(&[1u16; 3]).is_err());
    assert!(builder.push_storage(&[0u32; 5]).is_err());
    assert!(builder.push_uniform(&[0u32; 5]).is_err());
    assert_eq!(builder.bytes(), &42u32.to_ne_bytes());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn metered_growth_tracks_epoch_bytes_bindings_and_in_flight_charges() {
    use crate::gpu::{GpuByteBudget, GpuContext, GpuFrameResources, WgpuNativeWorkStats};
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    desc.backend_options.noop.features = Some(wgpu::Features::empty());
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let mut resources = GpuFrameResources::new(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    let mut uploads = PassUploads {
        gpu: &gpu,
        resources: &mut resources,
        work: &mut work,
    };
    let mut buffer = ResidentBuffer::new("test", Usage::STORAGE)
        .unwrap()
        .with_growth(BufferGrowth::Exact);
    let mut budget = GpuByteBudget::new(12);
    let mut dirty = DirtyRangePolicy::default();
    buffer
        .upload_metered(
            &mut uploads,
            &[1u32],
            &mut dirty,
            Some(&budget),
            |_| unreachable!(),
        )
        .unwrap();
    let first = buffer.allocation_id().unwrap();
    assert_eq!(buffer.epoch(), Some(gpu.epoch()));
    assert!(
        buffer
            .upload_metered(
                &mut uploads,
                &[1u32; 3],
                &mut dirty,
                Some(&budget),
                |_| unreachable!()
            )
            .is_err()
    );
    assert_eq!(buffer.allocation_id(), Some(first));
    budget.set_limit(16);
    let mut retired = None;
    buffer
        .upload_metered(&mut uploads, &[1u32; 3], &mut dirty, Some(&budget), |id| {
            retired = Some(id)
        })
        .unwrap();
    assert_eq!(retired, Some(first));
    assert!(!first.is_live());
    assert_eq!(
        (buffer.generation(), buffer.capacity_bytes(), budget.used()),
        (2, 12, 16)
    );
    assert!(uploads.resources.images.has_pending_queue_writes);
    if cfg!(feature = "gpu-resource-stats") {
        assert_eq!(
            (
                uploads.work.pass_allocation_bytes,
                uploads.work.created_buffer_calls,
                uploads.work.issued_buffer_write_calls,
                uploads.work.total_uploaded_bytes
            ),
            (16, 2, 2, 16)
        );
    }
    uploads.resources.retained.clear();
    assert_eq!(budget.used(), 16);
    uploads.resources.queue_charges.clear();
    assert_eq!(budget.used(), 12);
    drop(buffer);
    assert_eq!(budget.used(), 0);
    let stamp = crate::RenderPresentationStamp {
        source_generation: crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let mut indirect =
        ResidentBuffer::new("foliage draw args", Usage::STORAGE | Usage::INDIRECT).unwrap();
    assert!(
        indirect
            .stage_capacity(&mut uploads, stamp, 16, Some(&budget))
            .unwrap()
    );
    assert!(indirect.finish_staged(stamp, true, None, |_| unreachable!()));
    let id = indirect.allocation_id().unwrap();
    dirty.mark(0..4);
    assert!(
        indirect
            .stage_upload(&mut uploads, stamp, &[1u32; 8], Some(&budget))
            .is_err()
    );
    budget.set_limit(80);
    for success in [false, true] {
        indirect
            .stage_upload(&mut uploads, stamp, &[1u32; 8], Some(&budget))
            .unwrap();
        assert_eq!(indirect.allocation_id(), Some(id));
        assert_ne!(indirect.recording().unwrap().id(), id);
        assert!(id.is_live());
        assert!(!dirty.ranges().is_empty());
        assert!(
            indirect.finish_staged(stamp, success, Some(&mut dirty), |old| assert_eq!(old, id))
        );
        assert_eq!(id.is_live(), !success);
        assert_eq!(dirty.ranges().is_empty(), success);
    }
    assert_eq!(indirect.generation(), 2);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn uncached_upload_range_does_not_pin_slots_and_aligns_max_single_bytes() {
    use crate::gpu::{FrameRingBuffer, GpuContext, WgpuNativeWorkStats};

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();

    // Unaligned `max_single_bytes = 31` must align cached arenas down to COPY_BUFFER_ALIGNMENT (4B)
    // and treat > 28B uploads as uncached without consuming pinned slot budget.
    let mut ring = FrameRingBuffer::with_budget(256, 31, 2);
    let mut work = WgpuNativeWorkStats::default();
    assert!(!ring.has_recording_ranges());

    let (cached_buf, cached_range) = ring
        .upload_range(
            &gpu,
            &mut work,
            "aligned_range",
            wgpu::BufferUsages::VERTEX,
            &[1u8; 16],
        )
        .unwrap();
    assert_eq!(cached_range, 0..16);
    assert_eq!(cached_buf.size() % wgpu::COPY_BUFFER_ALIGNMENT, 0);
    assert_eq!(cached_buf.size(), 28);
    assert_eq!(ring.cached_bytes(), 28);
    assert!(ring.has_recording_ranges());

    // Retire the cached arena to idle so we can verify an uncached upload neither pins a slot
    // nor evicts idle slots prematurely.
    let owner = gpu.owner().unwrap();
    let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    ring.end_frame(&gpu, &owner, Some(&ticket));
    drop(owner);
    let _ = gpu.device().poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: None,
    });
    let _ = gpu.poll();
    ring.begin_frame(gpu.epoch());
    assert!(!ring.has_recording_ranges());
    assert_eq!(ring.cached_bytes(), 28);

    // Upload 40 bytes (> 28B aligned_max_single): uncached! Must NOT pin a slot or evict idle.
    let (uncached_buf, uncached_range) = ring
        .upload_range(
            &gpu,
            &mut work,
            "uncached_range",
            wgpu::BufferUsages::STORAGE,
            &[2u8; 40],
        )
        .unwrap();
    assert_eq!(uncached_range, 0..40);
    assert_eq!(uncached_buf.size(), 40);
    assert_eq!(ring.cached_bytes(), 28);
    assert_eq!(ring.active_bytes(), 68);
    assert!(ring.has_recording_ranges());

    // Both pooled slots (max_slots == 2) must still be available for `upload_pooled_batch`.
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let batch = ring
        .upload_pooled_batch(
            &gpu,
            &mut encoder,
            &mut work,
            [
                ("a", wgpu::BufferUsages::VERTEX, &[3u8; 16]),
                ("b", wgpu::BufferUsages::INDEX, &[4u8; 16]),
            ],
        )
        .unwrap();
    assert_eq!(batch.len(), 2);

    let owner = gpu.owner().unwrap();
    let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    ring.end_frame(&gpu, &owner, Some(&ticket));
    assert!(!ring.has_recording_ranges());
}
