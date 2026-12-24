use super::*;
use crate::{Sprite3dDirectionalSet, Sprite3dSlice};
use nara_core::{Mat4, Vec2};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    RenderLayerMask, RenderTarget, ViewportRect, build_image_render_frame_packet,
};
use nara_render_data::CameraProjection;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};
use nara_sprite_anim::TextureRegion;

#[test]
fn committed_motion_and_directional_picks_survive_inspection_rejection_and_rebase() {
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    let directions = Sprite3dDirectionalSet {
        slices: (0..4)
            .map(|i| {
                Sprite3dSlice::new(TextureRegion::new(
                    Vec2::new(i as f32 * 0.25, 0.),
                    Vec2::new(0.25, 1.),
                ))
            })
            .collect(),
        ..Default::default()
    };
    let sprite = crate::tests::sprite().with_pivot(Vec2::ZERO);
    let entity = world
        .spawn((
            sprite,
            directions,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut feature = Sprite3dFeature::default();
    let extent = Extent2d::new(128, 128).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = CameraProjection::Orthographic {
        zoom: 1.,
        height: 4.,
        near: 0.1,
        far: 20.,
    };
    let mut views = ExtractedViews::default();
    let ids = [
        RenderViewId::try_acquire().unwrap(),
        RenderViewId::try_acquire().unwrap(),
    ];
    for (i, id) in ids.into_iter().enumerate() {
        let pose = Mat4::from_rotation_y(i as f32 * std::f32::consts::PI)
            * Mat4::from_translation(Vec3::Z * 5.);
        views.push(ExtractedView::from_camera(
            id,
            world.spawn_empty().id(),
            RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            projection.view_mapping(pose, viewport).unwrap(),
            i as i32,
            (i == 0).then_some(nara_core::Color::BLACK),
        ));
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = |i| {
        build_image_render_frame_packet(generation, i, &views, image)
            .unwrap()
            .unwrap()
    };
    let first = packet(1);
    feature.inspect_demand(&world, &[&first]);
    assert!(feature.histories.is_empty());
    feature.extract_inspected(&world, &[&first]);
    feature.finish_target(&first, true);
    let rejected = packet(2);
    world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(Transform::from_xyz(
            7., 0., 0.,
        )));
    feature.extract(&world, &[&rejected]);
    feature.finish_target(&rejected, false);
    let rebased = packet(3).with_world_origin_offset([10000., 0., 0.]);
    world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(Transform::from_xyz(
            -10000., 0., 0.,
        )));
    feature.extract(&world, &[&rebased]);
    world.init_resource::<Sprite3dPickSnapshot>();
    let mut publish = nara_ecs::Schedule::default();
    publish.add_systems(publish_views);
    publish.run(&mut world);
    for (i, id) in ids.into_iter().enumerate() {
        let history = &feature.histories[&id];
        let origin = Vec3::X * (-10000.);
        assert_eq!(
            history.previous(entity, origin, false).unwrap().center,
            Vec3::ZERO
        );
        assert!(history.previous(entity, origin, true).is_none());
        let quads = world
            .resource::<Sprite3dPickSnapshot>()
            .quads_for_view(Some(id));
        assert_eq!(quads[0].uv_min.x, i as f32 * 0.5);
        assert_eq!(quads[0].center, Vec3::ZERO);
    }
    world.despawn(entity);
    // Reuse is allocator-dependent. Construct the next incarnation of this exact slot.
    let replacement =
        Entity::from_index_and_generation(entity.index(), entity.generation().after_versions(1));
    assert_eq!(entity.index(), replacement.index());
    assert_ne!(entity, replacement);
    assert!(
        feature.histories[&ids[0]]
            .previous(replacement, Vec3::ZERO, false)
            .is_none()
    );
}
