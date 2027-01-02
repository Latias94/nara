use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{Camera, CameraProjection, Mesh3d, RenderLayers, geometry};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
};
use nara_scene::spatial::{GlobalTransform, Transform};
use std::sync::Arc;

include!("../common/batch_frame.rs");

#[test]
fn frozen_selection_keeps_material_mesh_and_camera_after_world_edits() {
    use nara_render_3d::{
        DetailLayer3d, Material3dAsset, Material3dDescriptor, SelectionMask3dPass, StandardMaterial,
    };
    use nara_render_core::{FrozenTargetOutcome, TargetInvalidationReason};

    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let view = frame.views()[0];
    let RenderTarget::Image(image) = view.target else {
        unreachable!()
    };
    let pose = |position| GlobalTransform::from_transform(Transform::from_translation(position));
    let camera_pose = pose(Vec3::new(1.0, 2.0, 5.0));
    world.entity_mut(view.camera_entity).insert(camera_pose);
    // A later ECS pose edit must not replace the packet's extracted camera.
    let mapping = view.mapping_3d().unwrap();
    let material = |base_color, roughness| {
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color,
                roughness,
                ..Default::default()
            })
            .unwrap(),
        ))
    };
    let color = Color::rgba(0.125, 0.375, 0.75, 1.0);
    let roughness = 0.4375_f32;
    let surface = DetailLayer3d {
        detail_uv_scale: 2.5,
        detail_roughness_strength: 0.625,
        ..Default::default()
    };
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let transform = pose(Vec3::new(-0.75, 0.5, 1.25));
    let entity = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&mesh)),
            transform,
            material(color, roughness),
            surface.clone(),
        ))
        .id();
    let mut pass = SelectionMask3dPass::from_materials(image, view.camera_entity, |draw| {
        draw.material
            .as_ref()
            .is_some_and(|base| base.descriptor().roughness < 0.5)
            && draw.surface.detail_roughness_strength > 0.5
    });
    let frozen = pass.extract(&world, &frame, 31);
    world.entity_mut(entity).insert((
        material(Color::BLACK, 0.95),
        DetailLayer3d::default(),
        pose(Vec3::splat(10.0)),
    ));
    world
        .entity_mut(view.camera_entity)
        .insert(pose(Vec3::NEG_Z));
    assert!(world.despawn(entity));
    assert!(world.despawn(view.camera_entity));

    pass.prepare_frozen(frozen.clone());
    let snapshot = frozen.snapshot();
    let mut plan = snapshot.plan();
    assert_eq!(plan.len(), 1);
    let (draw, selected) = plan.next().unwrap();
    assert!(selected);
    assert_eq!(draw.entity, entity);
    assert!(Arc::ptr_eq(&draw.mesh, &mesh));
    let base = draw.material.as_ref().unwrap().descriptor();
    let channels = |color: Color| [color.r, color.g, color.b, color.a].map(f32::to_bits);
    assert_eq!(channels(base.base_color), channels(color));
    assert_eq!(base.roughness.to_bits(), roughness.to_bits());
    assert_eq!(draw.surface.procedural_key(), surface.procedural_key());
    let bits = |matrix: Mat4| matrix.to_cols_array().map(f32::to_bits);
    assert_eq!(bits(draw.transform), bits(transform.matrix()));
    assert_eq!(snapshot.camera_entity, view.camera_entity);
    let camera = snapshot.camera.unwrap();
    assert_eq!(
        bits(camera.world_to_clip_matrix()),
        bits(mapping.world_to_clip_matrix())
    );
    assert_eq!(
        bits(camera.clip_to_world_matrix()),
        bits(mapping.clip_to_world_matrix())
    );
    assert_eq!(
        frozen.target_outcome([16, 16], 31),
        FrozenTargetOutcome::Valid
    );
    assert_eq!(
        frozen.target_outcome([16, 32], 31),
        FrozenTargetOutcome::Cancelled(TargetInvalidationReason::SizeChanged {
            extracted: [16, 16],
            current: [16, 32]
        })
    );
    assert_eq!(
        frozen.target_outcome([16, 16], 32),
        FrozenTargetOutcome::Cancelled(TargetInvalidationReason::DeviceEpochMismatch {
            extracted: 31,
            current: 32
        })
    );
}
