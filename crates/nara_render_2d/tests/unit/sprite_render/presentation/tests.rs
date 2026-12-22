use super::*;
use nara_core::Mat3;
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderImageTargets, ViewMapping2d, ViewportRect,
};
use nara_render_core::{PresentedSpritePicks2d, RenderTarget};
use std::sync::Arc;

#[test]
fn submitted_quad_eligibility_is_frozen_but_despawn_reveals_the_next_hit() {
    use nara_render_data::Pickable2d;

    let mut world = World::new();
    let back = world.spawn(Pickable2d).id();
    let front = world.spawn(Pickable2d).id();
    let camera = world.spawn_empty().id();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        target,
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 8.0, viewport).unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let mut targets = RenderImageTargets::default();
    targets.insert(image);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(source, 1, &views);
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    let packet = &frame.packets()[0];
    let mut capture = PresentedTarget2d::capture(packet);
    let draws = capture.pick_list(view.id).unwrap();
    for (index, entity) in [back, front].into_iter().enumerate() {
        draws.geometry.push(PresentedPick2d::Quad(PickQuad2d {
            position: DrawPosition(0, index),
            entity,
            center: Vec2::ZERO,
            x: Vec2::X,
            y: Vec2::Y,
        }));
    }
    let picks = PresentedSpritePicks2d::default();
    picks.publish(packet, Some(Box::new(capture)));
    let pick = |world: &World| {
        picks
            .pick_target_pixel(
                target,
                packet.presentation_stamp(),
                view.id,
                Vec2::splat(4.0),
                world.entities(),
            )
            .map(|hit| hit.entity)
    };
    assert_eq!(pick(&world), Some(front));
    assert_eq!(
        picks
            .pick_filtered(
                target,
                packet.presentation_stamp(),
                view.id,
                SpritePickPosition2d::Raster(Vec2::splat(4.0)),
                world.entities(),
                |entity| entity != front,
            )
            .unwrap()
            .entity,
        back
    );
    world.entity_mut(front).remove::<Pickable2d>();
    assert_eq!(pick(&world), Some(front));
    world.despawn(front);
    assert_eq!(pick(&world), Some(back));
    world.despawn(back);
    assert_eq!(pick(&world), None);
}

#[test]
fn registered_image_picks_are_revoked_with_their_producer_epoch() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let camera = world.spawn_empty().id();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        target,
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 8.0, viewport).unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let mut targets = RenderImageTargets::default();
    targets.insert(image);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let snapshot = |index, epoch: &Arc<PickLiveness>| {
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_image_targets(&targets);
        let frame = builder.build().unwrap();
        let packet = &frame.packets()[0];
        let mut capture = PresentedTarget2d::capture(packet);
        capture
            .pick_list(view.id)
            .unwrap()
            .geometry
            .push(PresentedPick2d::Quad(PickQuad2d {
                position: DrawPosition(0, 0),
                entity,
                center: Vec2::ZERO,
                x: Vec2::X,
                y: Vec2::Y,
            }));
        let registration = capture.registration.clone().unwrap();
        capture.set_producer_live(Arc::downgrade(epoch));
        let stamp = packet.presentation_stamp();
        (packet.clone(), capture, stamp, registration)
    };
    let picks = PresentedSpritePicks2d::default();
    let pick =
        |stamp| picks.pick_target_pixel(target, stamp, view.id, Vec2::splat(4.0), world.entities());
    let epoch: Arc<PickLiveness> = Arc::new(|| true);
    let (packet, capture, old_stamp, registration) = snapshot(1, &epoch);
    picks.publish(&packet, Some(Box::new(capture)));
    assert_eq!(pick(old_stamp).unwrap().entity, entity);
    drop(epoch);
    assert!(registration.is_live());
    assert!(pick(old_stamp).is_none());
    let epoch: Arc<PickLiveness> = Arc::new(|| true);
    let (packet, capture, new_stamp, _) = snapshot(2, &epoch);
    picks.publish(&packet, Some(Box::new(capture)));
    assert!(pick(old_stamp).is_none());
    assert_eq!(pick(new_stamp).unwrap().entity, entity);
}

#[test]
fn pick_list_uses_only_the_captured_views_layer_mask() {
    use crate::mesh2d::Mesh2dVertex;
    let mut world = World::new();
    let camera = world.spawn(crate::Camera::flat_2d()).id();
    let entity = world.spawn_empty().id();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let layers = RenderLayers::layer(5);
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        layers.mask(),
        RenderTarget::Image(image.image()),
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 8., viewport).unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let mut targets = RenderImageTargets::default();
    targets.insert(image);
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    let mut capture = PresentedTarget2d::capture(&frame.packets()[0]);
    assert!(capture.pick_list(view.id.subview(1)).is_none());
    for (mask, expected) in [(RenderLayers::DEFAULT, None), (layers, Some(entity))] {
        let vertices =
            [Vec2::splat(-1.), Vec2::new(1., -1.), Vec2::Y].map(|position| Mesh2dVertex {
                position,
                uv: position,
                color: [1.; 4],
            });
        capture
            .pick_list(view.id)
            .unwrap()
            .geometry
            .push(PresentedPick2d::Mesh(PickMesh2d {
                entity,
                geometry: Mesh2dAsset::new(vertices.to_vec(), vec![0, 1, 2]).unwrap(),
                affine: Affine2::IDENTITY,
                layers: mask,
                palette: None,
            }));
        assert_eq!(
            capture
                .pick(
                    view.id,
                    SpritePickPosition2d::Raster(Vec2::splat(4.)),
                    world.entities()
                )
                .map(|hit| hit.entity),
            expected
        );
    }
}
