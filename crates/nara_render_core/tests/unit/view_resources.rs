use super::*;
use crate::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, ViewLoadOp, ViewMapping3d, ViewportRect, build_image_render_frame_packet,
};
#[test]
fn failed_one_shots_and_replacements_never_publish() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let extent = Extent2d::new(4, 4).unwrap();
    let packet = |i| {
        let image = RenderImage2d::allocate_handle().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id,
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            target: RenderTarget::Image(image),
            order: 0,
            viewport: ViewportRect::from_extent(extent).unwrap(),
            mapping: ViewMapping3d::new(nara_core::Mat4::IDENTITY)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(nara_core::Color::BLACK),
        });
        build_image_render_frame_packet(
            source,
            i,
            &views,
            RenderImagePacket::new(image, extent).unwrap(),
        )
        .unwrap()
        .unwrap()
    };
    // One view moving across a batch retires every previous owner exactly once.
    let mut indexed = ViewResourceMap::default();
    let frames: Vec<_> = (0..128).map(packet).collect();
    for frame in &frames {
        let key = (frame.temporal_target(), id);
        indexed.prepare(key, frame.presentation_stamp(), |_| false, || 1);
        indexed.finish(key, frame.presentation_stamp(), true);
    }
    let mut visits = 0;
    indexed.begin(ViewTarget::Temporal, &[], false, |_| {
        visits += 1;
        true
    });
    assert_eq!(visits, frames.len());
    for frame in &frames {
        let key = (frame.temporal_target(), id);
        indexed.prepare(key, frame.presentation_stamp(), |_| false, || 2);
        assert!(indexed.finish_target(ViewTarget::Temporal, frame, true));
        assert_eq!(indexed.len(), 1);
        assert_eq!(indexed.temporal[&id], [key]);
        assert_eq!(indexed[&key], 2);
    }
    for scope in [
        ViewTarget::Logical,
        ViewTarget::Output,
        ViewTarget::Temporal,
    ] {
        let mut map = ViewResourceMap::default();
        let first = packet(0);
        let key = (scope.of(&first), id);
        map.prepare(key, first.presentation_stamp(), |_| false, || 42);
        assert!(map.is_empty());
        map.finish_target(scope, &first, true);
        map.prepare(key, first.presentation_stamp(), |_| false, || 57);
        assert_eq!(
            map.try_prepare(
                key,
                packet(1).presentation_stamp(),
                |_| false,
                || Err("budget")
            ),
            Err("budget")
        );
        assert_eq!(map.recording(&key), Some(&57));
        assert_eq!(map.get(&key), Some(&42));
        map.abort();
        for i in 1..=256 {
            let frame = packet(i);
            map.begin(scope, &[&frame], false, |_| true);
            map.prepare(
                (scope.of(&frame), id),
                frame.presentation_stamp(),
                |_| false,
                || 1,
            );
            map.prepare(key, first.presentation_stamp(), |_| false, || 0);
            if i % 2 == 0 {
                map.abort();
            } else {
                map.finish_target(scope, &frame, false);
                map.finish_target(scope, &first, false);
            }
            assert!(map.staged.is_empty());
            assert_eq!(map.len(), 1);
            assert_eq!(map[&key], 42);
        }
        let sibling = (key.0, RenderViewId::try_acquire().unwrap());
        map.prepare(sibling, first.presentation_stamp(), |_| false, || 91);
        map.finish(sibling, packet(1).presentation_stamp(), true);
        assert!(!map.contains_key(&sibling));
        map.finish(sibling, first.presentation_stamp(), true);
        map.begin(scope, &[&first], false, |_| true);
        map.finish_retirements(true);
        map.finish_target(scope, &first, true);
        assert_eq!(map[&sibling], 91);
        for (complete, submitted) in [(false, true), (true, false), (true, true)] {
            map.begin(scope, &[], complete, |_| true);
            map.finish_retirements(submitted);
            assert_eq!(map.is_empty(), complete && submitted);
        }
    }
}

#[test]
fn residency_checks_exact_ranges_variants_tokens_and_submission_age() {
    use crate::gpu::{GpuAllocation, GpuAllocationId, ResidencyBindGroupCache};
    let a = GpuAllocation::default();
    let b = GpuAllocation::default();
    let mut groups = ResidencyBindGroupCache::new(4, 1);
    let key = (0, 16, false);
    for (i, k) in [key, (4, 16, false), (0, 32, false), (0, 16, true)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(groups.get(k, &[a.id()], || i), i);
        assert_eq!(groups.get(k, &[a.id()], || unreachable!()), i);
    }
    groups.begin_frame();
    assert_eq!(groups.optional(key, [None, Some(a.id())], || 5), 5);
    assert_eq!(groups.optional(key, [Some(a.id()), None], || 6), 6);
    assert_eq!(groups.get(key, &[b.id()], || 7), 7);
    groups.get((8, 16, true), &[a.id()], || 8);
    assert_eq!(groups.len(), 4);
    drop(a);
    groups.get(key, &[b.id()], || unreachable!());
    assert_eq!(groups.len(), 1);
    groups.begin_frame();
    assert_eq!(groups.len(), 1);
    groups.begin_frame();
    assert!(groups.is_empty());
    groups.get(key, &[GpuAllocationId::UNTRACKED], || 0);
    assert!(groups.is_empty());
}

#[test]
fn begin_retaining_preserves_skipped_target_until_retention_ends() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let extent = Extent2d::new(4, 4).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id,
        camera_entity: nara_ecs::Entity::PLACEHOLDER,
        target: RenderTarget::Image(image),
        order: 0,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        mapping: ViewMapping3d::new(nara_core::Mat4::IDENTITY)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(nara_core::Color::BLACK),
    });
    let packet = build_image_render_frame_packet(
        source,
        0,
        &views,
        RenderImagePacket::new(image, extent).unwrap(),
    )
    .unwrap()
    .unwrap();

    let mut map = ViewResourceMap::default();
    let target = ViewTarget::Output.of(&packet);
    let key = (target, id);
    map.prepare(key, packet.presentation_stamp(), |_| false, || 77);
    map.finish_target(ViewTarget::Output, &packet, true);
    assert_eq!(map[&key], 77);

    // Complete extraction omitting the target preserves its cached entry while retained.
    map.begin_retaining(
        ViewTarget::Output,
        &[],
        true,
        |_| true,
        |candidate| candidate == target,
    );
    map.finish_retirements(true);
    assert_eq!(map[&key], 77);

    // Once retention is released, the next complete extraction retires the entry cleanly.
    map.begin_retaining(ViewTarget::Output, &[], true, |_| true, |_| false);
    map.finish_retirements(true);
    assert!(map.is_empty());
}

#[test]
fn view_replacement_retires_after_commit_and_never_crosses_epochs() {
    let stamp = crate::RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let mut map = ViewResourceMap::default();
    let epoch = crate::gpu::GpuEpoch::next().unwrap();
    assert!(map.bind_epoch(epoch));
    map.prepare(1, stamp, |_| false, || 7);
    map.finish(1, stamp, true);
    assert!(!map.bind_epoch(epoch));
    for success in [false, true] {
        map.prepare(1, stamp, |_| false, || 9);
        assert_eq!(map[&1], 7);
        let mut retired = None;
        map.finish_with_retirement(1, stamp, success, |old| retired = Some(old));
        assert_eq!(retired, success.then_some(7));
    }
    assert_eq!(map[&1], 9);
    assert!(map.bind_epoch(crate::gpu::GpuEpoch::next().unwrap()));
    assert!(map.is_empty());
}
