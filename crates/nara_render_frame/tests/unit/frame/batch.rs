use nara_core::{Color, Mat3};
use nara_ecs::Entity;
use nara_window::WindowResolution;

use crate::{Extent2d, RenderViewId, ViewMapping2d, ViewportRect};

use super::*;

#[test]
fn reinserting_an_image_retires_captured_registration_even_at_the_same_extent() {
    let mut images = RenderImageTargets::default();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    images.insert(image);
    let captured = images.clone();
    let views = ExtractedViews::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let build = |images: &RenderImageTargets| {
        let mut builder = RenderFrameBuilder::new(source, 1, &views);
        builder.add_image_targets(images);
        builder.build().unwrap().packets()[0].clone()
    };
    let previous = build(&captured);
    let registration = previous.image_registration().unwrap();
    assert!(registration.is_live());
    images.remove(image.image());
    images.insert(image);
    assert!(!registration.is_live());
    let current = build(&images);
    let current = current.image_registration().unwrap();
    assert!(current.is_live());
    assert!(current.generation() > registration.generation());
    assert!(!build(&captured).image_registration().unwrap().is_live());
}

#[test]
fn dormant_invalidates_snapshots_and_reactivation_renews_the_registration() {
    let mut targets = RenderImageTargets::default();
    let id = RenderImage2d::allocate_handle().unwrap();
    let packet = RenderImagePacket::new(id, Extent2d::new(16, 16).unwrap()).unwrap();
    targets.insert(packet);
    let old = targets.registration(packet).unwrap();
    targets.set_state(id, ImageTargetState::Dormant);
    assert!(!old.is_live());
    assert_eq!(targets.get(id), Some(packet));
    targets.set_state(id, ImageTargetState::Active);
    let current = targets.registration(packet).unwrap();
    assert!(current.is_live() && !old.is_live());
    assert_ne!(current.generation(), old.generation());
}

#[test]
fn image_presentation_loses_its_epoch_without_retiring_the_logical_registration() {
    let mut images = RenderImageTargets::default();
    let handle = RenderImage2d::allocate_handle().unwrap();
    let image = RenderImagePacket::new(handle, Extent2d::new(8, 8).unwrap()).unwrap();
    images.insert(image);
    let registration = images.registration(image).unwrap();
    let mut old = registration.clone();
    let old_epoch = Arc::new(AtomicBool::new(false));
    old.bind_presentation_to_epoch(&old_epoch);
    assert!(old.is_live());
    old_epoch.store(true, Ordering::Release);
    assert!(!old.is_live());
    assert!(registration.is_live());

    let new_epoch = Arc::new(AtomicBool::new(false));
    let mut new = images.registration(image).unwrap();
    new.bind_presentation_to_epoch(&new_epoch);
    assert_eq!(new.generation(), old.generation());
    assert!(new.is_live());
    drop(new_epoch);
    assert!(!new.is_live());
}

#[test]
fn views_route_to_targets_and_dependencies_order_reverse_declarations() {
    let extent = Extent2d::new(32, 32).unwrap();
    let producer = RenderImage2d::allocate_handle().unwrap();
    let image = RenderImagePacket::new(producer, extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut window = Window::new("test", WindowResolution::new(32, 32));
    window.id = WindowId::new(7);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let first = ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let mut views = ExtractedViews::default();
    views.push(first);
    views.push(ExtractedView {
        id: first.id.subview(1),
        target: RenderTarget::Image(producer),
        ..first
    });
    views.push(ExtractedView {
        id: first.id.subview(2),
        order: 1,
        load: ViewLoadOp::Load,
        ..first
    });
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        3,
        &views,
    );
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    builder.add_image(image);
    builder.add_dependency(RenderTargetDependency {
        producer,
        consumer: RenderTarget::PrimaryWindow,
    });
    let frame = builder.build().unwrap();
    let [offscreen, onscreen] = frame.packets() else {
        panic!("expected both destinations")
    };
    assert_eq!(offscreen.target(), RenderFrameTarget::Image(image));
    assert_eq!(onscreen.source_window(), Some(window.id));
    assert_eq!(onscreen.image_inputs(), [producer]);
    assert_eq!(onscreen.image_input(producer), Some(image));
    assert_eq!(offscreen.post_process_mode(), PostProcessMode::Disabled);
    assert_eq!(onscreen.post_process_mode(), PostProcessMode::Inherit);
    assert_eq!(onscreen.local_view_index(0), Some(0));
    assert_eq!(onscreen.local_view_index(1), None);
    assert_eq!(onscreen.local_view_index(2), Some(1));

    window.resolution = WindowResolution::new(0, 0);
    let mut suspended = RenderFrameBuilder::new(onscreen.source_generation(), 4, &views);
    suspended.primary_window(Some(window.id));
    suspended.add_window(&window, false);
    suspended.add_image(image);
    suspended.add_dependency(RenderTargetDependency {
        producer,
        consumer: RenderTarget::PrimaryWindow,
    });
    let frame = suspended.build().unwrap();
    assert_eq!(frame.packets().len(), 1);
    assert_eq!(frame.packets()[0].target(), RenderFrameTarget::Image(image));
}

#[test]
fn rejects_cycles_and_undeclared_image_dependencies() {
    let views = ExtractedViews::default();
    let extent = Extent2d::new(1, 1).unwrap();
    let left = RenderImage2d::allocate_handle().unwrap();
    let right = RenderImage2d::allocate_handle().unwrap();
    let create = || {
        RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        )
    };
    let mut builder = create();
    builder.add_image(RenderImagePacket::new(left, extent).unwrap());
    builder.add_dependency(RenderTargetDependency {
        producer: right,
        consumer: RenderTarget::Image(left),
    });
    assert_eq!(
        builder.build(),
        Err(RenderFramePacketError::MissingTarget {
            target: RenderTarget::Image(right)
        })
    );
    let mut builder = create();
    for image in [left, right] {
        builder.add_image(RenderImagePacket::new(image, extent).unwrap());
    }
    builder.add_dependency(RenderTargetDependency {
        producer: left,
        consumer: RenderTarget::Image(right),
    });
    builder.add_dependency(RenderTargetDependency {
        producer: right,
        consumer: RenderTarget::Image(left),
    });
    assert_eq!(
        builder.build(),
        Err(RenderFramePacketError::TargetCycle {
            targets: vec![
                RenderTarget::Image(left),
                RenderTarget::Image(right),
                RenderTarget::Image(left)
            ],
        })
    );
}

#[test]
fn retained_image_targets_skip_empty_packets_until_released() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d::new(16, 16).unwrap();
    let primary = RenderImage2d::allocate_handle().unwrap();
    let reflection = RenderImage2d::allocate_handle().unwrap();
    let primary_packet = RenderImagePacket::new(primary, extent).unwrap();
    let reflection_packet = RenderImagePacket::new(reflection, extent).unwrap();

    let mut targets = RenderImageTargets::default();
    targets.insert(primary_packet);
    targets.insert(reflection_packet);
    targets.retain_target(reflection);
    assert!(targets.is_retained_target(RenderTarget::Image(reflection)));
    assert!(!targets.is_retained_target(RenderTarget::Image(primary)));

    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(source, 1, &views);
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    assert_eq!(frame.packets().len(), 1);
    assert_eq!(
        frame.packets()[0].target(),
        RenderFrameTarget::Image(primary_packet)
    );

    targets.release_retained_target(reflection);
    assert!(!targets.is_retained_target(RenderTarget::Image(reflection)));
    let mut builder = RenderFrameBuilder::new(source, 2, &views);
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    assert_eq!(frame.packets().len(), 2);

    targets.retain_target(reflection);
    assert!(targets.is_retained_target(RenderTarget::Image(reflection)));
    targets.remove(reflection);
    assert!(!targets.is_retained_target(RenderTarget::Image(reflection)));
}

#[test]
fn dormant_target_cannot_transition_to_retained_with_dead_registration() {
    let mut targets = RenderImageTargets::default();
    let image = RenderImage2d::allocate_handle().unwrap();
    let packet = RenderImagePacket::new(image, Extent2d::new(16, 16).unwrap()).unwrap();
    targets.insert(packet);
    targets.set_state(image, ImageTargetState::Dormant);
    assert_eq!(targets.state(image), ImageTargetState::Dormant);
    assert!(!targets.registration(packet).unwrap().is_live());

    targets.set_state(image, ImageTargetState::Retained);
    assert_eq!(targets.state(image), ImageTargetState::Dormant);
    assert!(!targets.is_retained_target(RenderTarget::Image(image)));

    targets.retain_target(image);
    assert_eq!(targets.state(image), ImageTargetState::Dormant);
    assert!(!targets.is_retained_target(RenderTarget::Image(image)));

    // Reactivating renews the live registration, allowing Retained again.
    targets.set_state(image, ImageTargetState::Active);
    targets.retain_target(image);
    assert_eq!(targets.state(image), ImageTargetState::Retained);
    assert!(targets.is_retained_target(RenderTarget::Image(image)));
    assert!(targets.registration(packet).unwrap().is_live());
}

#[test]
fn packet_index_tracks_skipped_targets_and_reactivation() {
    let mut targets = RenderImageTargets::default();
    let extent = Extent2d::new(8, 8).unwrap();
    let handles: Vec<_> = (0..128)
        .map(|i| {
            let image = RenderImage2d::allocate_handle().unwrap();
            targets.insert(RenderImagePacket::new(image, extent).unwrap());
            if i % 2 == 0 {
                targets.set_state(image, ImageTargetState::Dormant);
            }
            image
        })
        .collect();
    let views = ExtractedViews::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for count in [64, 128] {
        let mut builder = RenderFrameBuilder::new(source, 1, &views);
        builder.add_image_targets(&targets);
        let frame = builder.build().unwrap();
        assert_eq!(frame.packets().len(), count);
        for &image in &handles {
            let target = RenderTarget::Image(image);
            assert_eq!(
                frame
                    .packet(target)
                    .map(|packet| packet.target().logical_id()),
                (targets.state(image) == ImageTargetState::Active).then_some(target)
            );
            targets.set_state(image, ImageTargetState::Active);
        }
    }
}

#[test]
fn dormant_image_is_required_only_by_an_active_window() {
    let producer = RenderImage2d::allocate_handle().unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(producer, Extent2d::new(16, 16).unwrap()).unwrap());
    targets.set_state(producer, ImageTargetState::Dormant);
    let views = ExtractedViews::default();
    let build = |size| {
        let window = Window::new("consumer", WindowResolution::new(size, size));
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_window(&window, true);
        builder.add_image_targets(&targets);
        builder.add_dependency(RenderTargetDependency {
            producer,
            consumer: RenderTarget::Window(window.id),
        });
        builder.build()
    };
    assert!(build(0).unwrap().packets().is_empty());
    assert!(
        matches!(build(16), Err(RenderFramePacketError::MissingTarget { target: RenderTarget::Image(id) }) if id == producer)
    );
}

#[test]
fn undeclared_producer_is_rejected_even_when_consumer_window_is_suspended() {
    let undeclared = RenderImage2d::allocate_handle().unwrap();
    let views = ExtractedViews::default();
    let window = Window::new("minimized", WindowResolution::new(0, 0));
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, true);
    builder.add_dependency(RenderTargetDependency {
        producer: undeclared,
        consumer: RenderTarget::Window(window.id),
    });
    assert_eq!(
        builder.build(),
        Err(RenderFramePacketError::MissingTarget {
            target: RenderTarget::Image(undeclared),
        })
    );
}
