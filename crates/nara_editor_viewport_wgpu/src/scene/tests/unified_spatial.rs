use nara_editor_core::{EditorDocument, EditorRegistry, EditorSession, ToolMode};
use nara_editor_viewport::viewport::{GizmoDelta2D, GizmoSelection2D, Preview3dViewMode};
use nara_editor_viewport::viewport3d::GizmoSpace;
use nara_reflect::ComponentTypeId;
use nara_render_2d::sprite_render::batching::ExtractedSprites;
use nara_render_data::{CameraPresentationPoses, LightInfluence2d, LightReceiver2d, LightZRange2d};
use nara_scene::authoring::builtin_component_schemas;
use nara_scene::spatial::{FloatingOrigin3d, WorldOriginOffset3d, has_valid_origin_domain};

use crate::{ViewportLayout, ViewportMode, ViewportSnapshotRequest};

use super::*;

fn session_transform(session: &EditorSession, id: EntityUuid) -> Transform {
    session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .typed::<Transform>()
        .unwrap()
        .unwrap()
}

fn assert_snapshot_pose(scene: &PreviewScene, session: &EditorSession, id: EntityUuid) {
    let snapshot = session.authoring_snapshot();
    assert_eq!(snapshot.snapshot_version, 2);
    let expected = snapshot.entity(id).unwrap().world_affine.unwrap();
    let actual = scene.world_3d(id).unwrap();
    assert!(
        actual.abs_diff_eq(expected, 2e-5),
        "{actual:?} != {expected:?}"
    );
    let projected = Affine2::from_cols(
        Vec3::from(expected.matrix3.x_axis).truncate(),
        Vec3::from(expected.matrix3.y_axis).truncate(),
        Vec3::from(expected.translation).truncate(),
    );
    assert!(scene.world_affine(id).unwrap().abs_diff_eq(projected, 2e-5));
}

#[test]
fn transform_only_rows_support_3d_picking_and_gizmos_without_changing_auto_mode() {
    let [parent_id, child_id] = [498, 499].map(entity_id);
    let parent_position = Vec3::new(2.0, 1.0, 3.0);
    let child_local_position = Vec3::new(2.0, -1.0, 3.0);
    let child_position = parent_position + child_local_position;
    let mut parent = SceneEntity::new(parent_id, "Transform parent");
    parent
        .set(&Transform::from_translation(parent_position))
        .unwrap();
    let mut child = SceneEntity::new(child_id, "New 3D Entity");
    child.parent = Some(parent_id);
    child
        .set(&Transform::from_translation(child_local_position))
        .unwrap();
    let mut session = EditorSession::new(
        EditorDocument::new(document(vec![parent, child])).unwrap(),
        EditorRegistry::default(),
    );
    session.selection_mut().replace([child_id]);
    let doc = session.preview_scene();
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(doc, Some(&assets)).unwrap();
    assert!(!scene.has_3d());
    assert!(scene.parity_3d().proxies.is_empty());
    for (id, position) in [(parent_id, parent_position), (child_id, child_position)] {
        assert!(scene.marker(id).unwrap().empty);
        assert_eq!(scene.bounds_3d(&[id]).unwrap().center(), position);
    }

    let size = PanelSize::new(320.0, 240.0).unwrap();
    let camera = ViewportCamera3D::new(
        size,
        child_position + Vec3::Z * 10.0,
        child_position,
        Default::default(),
    )
    .unwrap();
    let snapshot = scene.snapshot(ViewportSnapshotRequest {
        document: doc,
        selection: session.selection(),
        stamp: PreviewStamp {
            document: session.stamp(),
            assets: crate::AssetRevision::default(),
        },
        camera,
        layout: ViewportLayout {
            origin: Vec2::ZERO,
            size,
            scale: 1.0,
        },
        mode: ViewportMode::ThreeD,
        tool: ToolMode::Move,
        space: GizmoSpace::World,
        active_handle: None,
    });
    assert_eq!(snapshot.candidates.len(), 2);
    let (cursor, _) = camera.world_to_panel(child_position).unwrap();
    assert_eq!(snapshot.select(cursor, cursor, false), [child_id]);
    assert_eq!(snapshot.gizmo.unwrap().0.pivot(), child_position);

    let mut doc = doc.clone();
    doc.entities[1].set(&Collider3dSource::default()).unwrap();
    let changes = SceneChangeSet {
        updated: vec![child_id],
        ..Default::default()
    };
    scene.install_changes(&doc, &assets, &changes).unwrap();
    assert!(scene.has_3d());
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(Collider3dSource::COMPONENT_ID));
    scene.install_changes(&doc, &assets, &changes).unwrap();
    assert!(!scene.has_3d());
    assert!(scene.marker(child_id).unwrap().empty);
    assert!(scene.parity_3d().proxies.is_empty());
}

#[test]
fn origin_exempt_hydrates_and_updates_without_activating_floating_origin() {
    let [relay_id, root_id, child_id, anchor_id] = [520, 521, 522, 523].map(entity_id);
    let relay = SceneEntity::new(relay_id, "Relay");
    let mut root = SceneEntity::new(root_id, "Origin domain");
    root.parent = Some(relay_id);
    root.set(&OriginExempt).unwrap();
    let mut child = sprite_entity(child_id, 0, None);
    child.parent = Some(root_id);
    let anchor_position = Vec3::new(30_000.0, 0.0, 0.0);
    let mut anchor = SceneEntity::new(anchor_id, "Authored floating origin anchor");
    anchor
        .set(&Transform::from_translation(anchor_position))
        .unwrap();
    anchor.set(&FloatingOrigin3d).unwrap();
    let mut doc = document(vec![relay, root, child, anchor]);
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::default();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let root = scene.entities[&root_id];
    let child = scene.entities[&child_id];
    assert!(
        scene
            .world()
            .get::<Transform>(scene.entities[&relay_id])
            .is_none()
    );
    assert!(scene.world().get::<Transform>(root).is_none());
    assert_eq!(
        scene.world().get::<Transform>(child),
        Some(&Transform::IDENTITY)
    );
    assert_eq!(scene.world().get::<OriginExempt>(root), Some(&OriginExempt));
    assert!(is_origin_exempt(scene.world(), child));
    assert!(has_valid_origin_domain(scene.world(), child));
    assert!(
        scene
            .world()
            .get::<FloatingOrigin3d>(scene.entities[&anchor_id])
            .is_none()
    );
    assert_eq!(
        scene.world().resource::<WorldOriginOffset3d>().generation,
        0
    );
    assert_eq!(
        Vec3::from(scene.world_3d(anchor_id).unwrap().translation),
        anchor_position
    );

    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(OriginExempt::COMPONENT_ID));
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![root_id],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!is_origin_exempt(scene.world(), child));
}

#[test]
fn snapshot_affine_and_planar_gizmo_preserve_shear_reflection_and_geometric_z() {
    let [parent_id, relay_id, child_id] = [500, 501, 502].map(entity_id);
    let parent_pose = Transform::from_xyz(3.0, 5.0, 11.0)
        .with_rotation(Quat::from_euler(EulerRot::XYZ, 0.25, 0.3, 0.4))
        .with_scale(Vec3::new(-2.0, 3.0, 0.5));
    let child_pose = Transform::from_xyz(2.0, -1.0, 7.0)
        .with_rotation_z(0.6)
        .with_scale(Vec3::new(1.25, 0.75, 4.0));
    let mut parent = SceneEntity::new(parent_id, "Reflected parent");
    parent.set(&parent_pose).unwrap();
    let mut relay = SceneEntity::new(relay_id, "Relay");
    relay.parent = Some(parent_id);
    let mut child = sprite_entity(child_id, 0, None);
    child.parent = Some(relay_id);
    child.set(&child_pose).unwrap();
    child.set(&Collider3dSource::default()).unwrap();
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::new(document(vec![parent, relay, child])).unwrap(),
        registry,
    );
    session.selection_mut().replace([child_id]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(session.preview_scene(), Some(&assets))
        .unwrap();
    assert!(
        scene
            .world()
            .get::<Transform>(scene.entities[&relay_id])
            .is_none()
    );
    assert_eq!(scene.world_3d(relay_id), scene.world_3d(parent_id));
    assert_snapshot_pose(&scene, &session, child_id);
    assert!(Transform::try_from_affine(scene.world_3d(child_id).unwrap()).is_none());
    assert!(scene.world_affine(child_id).unwrap().matrix2.determinant() < 0.0);

    let extent = Extent2d::new(320, 240).unwrap();
    let camera_2d = ViewportCamera2D::new(
        PanelSize::new(320.0, 240.0).unwrap(),
        WorldPoint(Vec2::ZERO),
        1.0,
    )
    .unwrap();
    let camera_3d = ViewportCamera3D::new(
        camera_2d.panel_size(),
        Vec3::new(10.0, 9.0, 12.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    scene.render_input(camera_2d, extent).unwrap();
    scene
        .render_input_3d(camera_3d, extent, CameraShading3d::Lit, &[child_id])
        .unwrap();
    scene.render_input(camera_2d, extent).unwrap();
    assert_snapshot_pose(&scene, &session, child_id);

    for delta in [
        GizmoDelta2D::Translation(Vec2::new(4.0, -2.0)),
        GizmoDelta2D::Rotation(0.2),
        GizmoDelta2D::Scale(Vec2::splat(1.1)),
    ] {
        let original = session_transform(&session, child_id);
        let gizmo = scene.active_gizmo_2d(&[child_id]).unwrap();
        let mut gesture = GizmoSelection2D::begin(&mut session, gizmo, |id| scene.world_3d(id))
            .unwrap()
            .unwrap();
        assert!(gesture.apply(&mut session, delta).unwrap());
        assert!(gesture.commit(&mut session));
        let edited = session_transform(&session, child_id);
        assert_eq!(edited.translation.z, original.translation.z);
        assert_eq!(edited.scale.z, original.scale.z);
        scene
            .install_document(session.preview_scene(), Some(&assets))
            .unwrap();
        assert_snapshot_pose(&scene, &session, child_id);
        assert!(session.undo().unwrap());
        assert_eq!(session_transform(&session, child_id), original);
        assert!(session.redo().unwrap());
        assert_eq!(session_transform(&session, child_id), edited);
        let reopened = SceneDocument::parse(&session.preview_scene().to_ron().unwrap()).unwrap();
        scene.install_document(&reopened, Some(&assets)).unwrap();
        assert_snapshot_pose(&scene, &session, child_id);
    }
}

#[test]
fn painter_order_and_receiver_hydration_ignore_geometric_z_and_clear_removed_order() {
    let [parent_id, child_id, other_id, light_id] = [510, 511, 512, 513].map(entity_id);
    let parent_order = RenderOrder2d {
        sub_order: 1.25,
        sort_group: Some(7),
        y_sort_offset: Some(-2.0),
        ..Default::default()
    };
    let child_order = RenderOrder2d {
        sub_order: 0.75,
        ..Default::default()
    };
    let receiver = LightReceiver2d {
        light_mask: 4,
        receives_shadows: false,
        height: 3.0,
    };
    let mut parent = sprite_entity(parent_id, 0, None);
    parent.set(&Transform::from_xyz(0.0, 0.0, -100.0)).unwrap();
    parent.set(&parent_order).unwrap();
    let mut child = sprite_entity(child_id, 0, None);
    child.parent = Some(parent_id);
    child.set(&Transform::from_xyz(0.0, 0.0, -50.0)).unwrap();
    child.set(&child_order).unwrap();
    child
        .set(&SpriteSource {
            size: Vec2::splat(20.0),
            sort_group: Some(7),
            ..Default::default()
        })
        .unwrap();
    child.set(&receiver).unwrap();
    let mut other = sprite_entity(other_id, 0, None);
    other.set(&Transform::from_xyz(0.0, 0.0, 100.0)).unwrap();
    other
        .set(&RenderOrder2d {
            sub_order: 1.5,
            ..Default::default()
        })
        .unwrap();
    let influence = LightInfluence2d {
        light_mask: 4,
        z_range: Some(LightZRange2d { min: 2.0, max: 2.0 }),
        ..Default::default()
    };
    let mut light = SceneEntity::new(light_id, "Painter-depth light");
    light.set(&PointLight2d::default()).unwrap();
    light.set(&influence).unwrap();
    let mut doc = document(vec![parent, child, other, light]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let camera = ViewportCamera2D::new(
        PanelSize::new(80.0, 60.0).unwrap(),
        WorldPoint(Vec2::ZERO),
        1.0,
    )
    .unwrap();
    let extent = Extent2d::new(80, 60).unwrap();
    for (expected_depth, order_present) in [(2.0, true), (1.25, false)] {
        if !order_present {
            doc.entities[1]
                .components
                .remove(&ComponentTypeId::new(RenderOrder2d::COMPONENT_ID));
            scene
                .install_changes(
                    &doc,
                    &assets,
                    &SceneChangeSet {
                        updated: vec![child_id],
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        scene.render_input(camera, extent).unwrap();
        let child_entity = scene.entities[&child_id];
        assert_eq!(
            scene
                .world()
                .get::<LightInfluence2d>(scene.entities[&light_id]),
            Some(&influence)
        );
        assert_eq!(
            scene.world().get::<LightReceiver2d>(child_entity),
            Some(&receiver)
        );
        assert_eq!(
            scene.world().get::<RenderOrder2d>(child_entity).is_some(),
            order_present
        );
        assert_eq!(
            Vec3::from(scene.world_3d(child_id).unwrap().translation).z,
            -150.0
        );
        let mut picks = Vec::new();
        scene.collect_pick_entries(|_| false, &mut picks);
        let picked = picks.iter().find(|pick| pick.entity() == child_id).unwrap();
        let drawn = scene
            .world()
            .resource::<ExtractedSprites>()
            .as_slice()
            .iter()
            .find(|draw| draw.entity == child_entity)
            .unwrap();
        assert_eq!(picked.order.z, expected_depth);
        assert_eq!(picked.order.sort_key, 7);
        assert_eq!(picked.order.sort_y, -2.0);
        assert_eq!(
            (
                drawn.layer,
                drawn.world_z,
                drawn.sort_key,
                drawn.world_sort_y
            ),
            (
                picked.order.layer,
                picked.order.z,
                picked.order.sort_key,
                picked.order.sort_y
            )
        );
        assert_eq!(
            camera.pick_with_policy(
                PanelPoint(Vec2::new(40.0, 30.0)),
                &picks,
                Default::default()
            ),
            Some(if order_present { child_id } else { other_id })
        );
    }
}

#[test]
fn animation_aliases_and_painter_channels_restore_the_authored_pose() {
    let id = entity_id(519);
    let original = Transform::from_xyz(1.0, 2.0, 17.0)
        .with_rotation(Quat::from_euler(EulerRot::XYZ, 0.2, 0.3, 0.4))
        .with_scale(Vec3::new(2.0, 3.0, 5.0));
    let original_order = RenderOrder2d {
        sub_order: 1.25,
        ..Default::default()
    };
    let mut row = sprite_entity(id, 0, None);
    row.set(&original).unwrap();
    row.set(&original_order).unwrap();
    row.set(&nara_scene::components::AnimationSource {
        clip: asset_id(519),
    })
    .unwrap();
    let session = EditorSession::new(
        EditorDocument::new(document(vec![row])).unwrap(),
        EditorRegistry::default(),
    );
    let doc = session.preview_scene();
    let stamp = PreviewStamp {
        document: session.stamp(),
        assets: crate::AssetRevision::default(),
    };
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(doc, Some(&PreviewAssets::default()))
        .unwrap();
    let clip = PropertyAnimationClip::from_ron(r#"(duration_ns: 1000000000, tracks: [
        (component: "nara.Transform", path: "translation.x", keyframes: [
            (time_ns: 0, value: F32(12.0)), (time_ns: 1000000000, value: F32(20.0))]),
        (component: "nara.Transform", path: "scale.y", keyframes: [
            (time_ns: 0, value: F32(2.0)), (time_ns: 1000000000, value: F32(4.0))]),
        (component: "nara.Transform", path: "rotation_z", keyframes: [
            (time_ns: 0, value: F32(0.0)), (time_ns: 1000000000, value: F32(18.849556))]),
        (component: "nara.RenderOrder2d", path: "sub_order", keyframes: [
            (time_ns: 0, value: F32(3.0)), (time_ns: 1000000000, value: F32(5.0))]),
        (component: "nara.RenderOrder2d", path: "layer", keyframes: [(time_ns: 0, value: I64(2))]),
        (component: "nara.RenderOrder2d", path: "sort_group", keyframes: [(time_ns: 0, value: I64(9))]),
        (component: "nara.RenderOrder2d", path: "y_sort_offset", keyframes: [(time_ns: 0, value: F32(-2.0))]),
    ])"#).unwrap();
    scene
        .preview_animation(doc, stamp, Some((id, &clip, Duration::from_millis(500))))
        .unwrap();
    let entity = scene.entities[&id];
    let actual = scene.world().get::<Transform>(entity).unwrap();
    assert_eq!(actual.translation, Vec3::new(16.0, 2.0, 17.0));
    assert_eq!(actual.scale, Vec3::new(2.0, 3.0, 5.0));
    assert!(
        actual
            .rotation
            .abs_diff_eq(Quat::from_rotation_z(3.0 * std::f32::consts::PI), 1e-5)
    );
    assert_eq!(
        scene.world().get::<RenderOrder2d>(entity),
        Some(&RenderOrder2d {
            layer: 2,
            sub_order: 4.0,
            sort_group: Some(9),
            y_sort_offset: Some(-2.0)
        })
    );
    let euler = PropertyAnimationClip::from_ron(
        r#"(duration_ns: 1000000000, tracks: [
        (component: "nara.Transform", path: "rotation_euler", keyframes: [
            (time_ns: 0, value: Vec3((0.5, -0.25, 6.0)))])
    ])"#,
    )
    .unwrap();
    scene
        .preview_animation(doc, stamp, Some((id, &euler, Duration::ZERO)))
        .unwrap();
    assert!(
        scene
            .world()
            .get::<Transform>(entity)
            .unwrap()
            .rotation
            .abs_diff_eq(Quat::from_euler(EulerRot::XYZ, 0.5, -0.25, 6.0), 1e-6)
    );
    assert_eq!(
        scene.world().get::<Transform>(entity).unwrap().translation,
        original.translation
    );
    assert_eq!(
        scene.world().get::<RenderOrder2d>(entity),
        Some(&original_order)
    );
    let conflict=PropertyAnimationClip::from_ron(r#"(duration_ns:100000000,tracks:[
        (component:"nara.Transform",path:"rotation",keyframes:[(time_ns:0,value:Quat((0.0,0.0,0.0,1.0)))]),
        (component:"nara.Transform",path:"rotation_z",keyframes:[(time_ns:0,value:F32(1.0))]),
        (component:"nara.Transform",path:"translation.x",keyframes:[(time_ns:0,value:F32(10.0))])])"#).unwrap();
    let member=PropertyAnimationClip::from_ron(&format!(r#"(duration_ns:100000000,tracks:[
        (target_child:Some("{id}"),component:"nara.Transform",path:"rotation.x",keyframes:[(time_ns:0,value:F32(0.5))]),
        (component:"nara.Transform",path:"rotation_euler",keyframes:[(time_ns:0,value:Vec3((0.0,1.0,0.0)))])])"#)).unwrap();
    let before = *scene.world().get::<Transform>(entity).unwrap();
    for invalid in [&conflict, &member] {
        use nara_animation::PropertyAnimationError::CompetingRotationTracks;
        let result = scene.preview_animation(doc, stamp, Some((id, invalid, Duration::ZERO)));
        assert!(
            matches!(result,Err(PreviewError::Animation(CompetingRotationTracks{entity:e})) if e==entity)
        );
        assert_eq!(scene.world().get::<Transform>(entity), Some(&before));
    }
    scene.preview_animation(doc, stamp, None).unwrap();
    assert_eq!(scene.world().get::<Transform>(entity), Some(&original));
    assert_eq!(
        scene.world().get::<RenderOrder2d>(entity),
        Some(&original_order)
    );
}

#[test]
fn directed_game_camera_uses_presentation_affine_without_mutating_authored_pose() {
    let [domain_id, id] = [530, 531].map(entity_id);
    let authored = Transform::from_xyz(1.0, 2.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y);
    let mut domain = SceneEntity::new(domain_id, "Camera origin domain");
    domain.set(&OriginExempt).unwrap();
    let mut camera_row = SceneEntity::new(id, "Directed camera");
    camera_row.parent = Some(domain_id);
    camera_row.set(&authored).unwrap();
    camera_row.set(&CameraSource::pbr_3d()).unwrap();
    let doc = document(vec![domain, camera_row]);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(&doc, Some(&PreviewAssets::default()))
        .unwrap();
    let source_entity = scene.entities[&id];
    let directed = Transform::from_xyz(-8.0, 4.0, 13.0)
        .looking_at(Vec3::ZERO, Vec3::Y)
        .affine()
        * Affine3A::from_cols(
            Vec3::X.into(),
            Vec3::new(0.25, 1.0, 0.0).into(),
            Vec3::Z.into(),
            Vec3::ZERO.into(),
        );
    assert!(Transform::try_from_affine(directed).is_none());
    scene
        .runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut poses = CameraPresentationPoses::default();
                poses.insert_pose(source_entity, directed);
                world.insert_resource(poses);
            })
        })
        .unwrap();
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();
    let studio = ViewportCamera3D::new(
        PanelSize::new(640.0, 360.0).unwrap(),
        Vec3::new(10.0, 9.0, 12.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    let input = scene
        .render_input_3d(studio, extent, CameraShading3d::Lit, &[])
        .unwrap();
    let preview_camera = scene.shaded.camera;
    let view = input
        .packet()
        .views()
        .iter()
        .find(|view| view.camera_entity == preview_camera)
        .unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let expected = scene
        .world()
        .get::<Camera>(preview_camera)
        .unwrap()
        .mapping_3d(directed.into(), viewport)
        .unwrap();
    for point in [Vec2::new(320.0, 180.0), Vec2::new(100.0, 90.0)] {
        let actual = view.viewport_to_ray(point).unwrap();
        let clip = Vec2::new(point.x / 640.0 * 2.0 - 1.0, 1.0 - point.y / 360.0 * 2.0);
        let expected = expected.ray(clip).unwrap();
        assert!(actual.origin().abs_diff_eq(expected.origin(), 2e-5));
        assert!(actual.direction().abs_diff_eq(expected.direction(), 2e-5));
    }
    assert!(
        scene
            .world()
            .get::<GlobalTransform>(preview_camera)
            .unwrap()
            .affine()
            .abs_diff_eq(directed, 2e-5)
    );
    assert_eq!(
        scene.world().get::<Transform>(source_entity),
        Some(&authored)
    );
    assert_eq!(scene.world_3d(id), Some(authored.affine()));
    assert_eq!(scene.visible_pose(id), Some(directed));
    assert!(is_origin_exempt(scene.world(), preview_camera));
    scene.set_view_mode_3d(Preview3dViewMode::Studio).unwrap();
    scene
        .render_input_3d(studio, extent, CameraShading3d::Lit, &[])
        .unwrap();
    assert!(
        scene
            .world()
            .get::<SpatialAffineOverride>(preview_camera)
            .is_none()
    );
    assert!(!is_origin_exempt(scene.world(), preview_camera));
    assert!(
        scene
            .world()
            .get::<Transform>(preview_camera)
            .unwrap()
            .translation
            .abs_diff_eq(studio.position(), 1e-5)
    );
    assert_eq!(scene.document.as_ref(), Some(&doc));
}

#[test]
fn singular_game_camera_cannot_fault_the_shared_runtime() {
    let [parent, id] = [541, 542].map(entity_id);
    let mut root = SceneEntity::new(parent, "Collapsed parent");
    root.set(&Transform::from_scale(Vec3::new(0., 2., 1.)))
        .unwrap();
    let mut camera = SceneEntity::new(id, "Game Camera");
    camera.parent = Some(parent);
    camera.set(&CameraSource::pbr_3d()).unwrap();
    camera
        .set(&Transform::from_rotation_z(std::f32::consts::FRAC_PI_4))
        .unwrap();
    let mut doc = document(vec![root, camera]);
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::default();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let size = PanelSize::new(640., 360.).unwrap();
    let studio =
        ViewportCamera3D::new(size, Vec3::Z * 10., Vec3::ZERO, Default::default()).unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();
    let flat = ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap();
    let first = scene.render_input(flat, extent).unwrap();
    let [initial] = first.packet().views() else {
        panic!("expected one Flat view")
    };
    assert!(matches!(
        scene.render_input_3d(studio, extent, CameraShading3d::Lit, &[]),
        Err(PreviewError::InvalidCamera)
    ));
    scene.propagate_scene().unwrap();
    let restored = scene.render_input(flat, extent).unwrap();
    let [view] = restored.packet().views() else {
        panic!("expected one restored Flat view")
    };
    assert_eq!(view.camera_entity, scene.camera);
    assert_eq!(view.id, initial.id);
    assert!(view.mapping_2d().is_some());
    assert!(scene.world().get::<Camera>(scene.camera).unwrap().enabled);
    assert!(
        !scene
            .world()
            .get::<Camera>(scene.shaded.camera)
            .unwrap()
            .enabled
    );
    assert!(
        scene
            .world()
            .get::<SpatialAffineOverride>(scene.shaded.camera)
            .is_none()
    );
    doc.entities[0].set(&Transform::IDENTITY).unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    scene
        .render_input_3d(studio, extent, CameraShading3d::Lit, &[])
        .unwrap();
    scene.set_view_mode_3d(Preview3dViewMode::Studio).unwrap();
    scene
        .render_input_3d(studio, extent, CameraShading3d::Lit, &[])
        .unwrap();
    scene
        .render_input(
            ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap(),
            extent,
        )
        .unwrap();
}

#[test]
fn planar_sprite_has_no_studio_pick_or_framing_bounds_until_hybrid() {
    let id = entity_id(544);
    let mut sprite = sprite_entity(id, 0, None);
    sprite.set(&Transform::from_xyz(0., 0., 2.)).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::default();
    scene
        .install_document(&document(vec![sprite.clone()]), Some(&assets))
        .unwrap();
    assert!(scene.marker(id).is_none());
    assert!(scene.bounds_3d(&[id]).is_none());
    sprite.set(&Collider3dSource::default()).unwrap();
    scene
        .install_document(&document(vec![sprite]), Some(&assets))
        .unwrap();
    assert!(scene.marker(id).is_some());
    assert!(scene.bounds_3d(&[id]).is_some());
}

#[test]
fn sampled_camera_selection_layers_pose_and_projection_restore_across_bindings() {
    use nara_render_data::CameraProjection;
    let [first, second] = [560, 561].map(entity_id);
    let mut a = SceneEntity::new(first, "A");
    a.set(&CameraSource {
        enabled: false,
        order: 4,
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    let mut b = SceneEntity::new(second, "B");
    b.set(&CameraSource {
        orthographic_height: Some(15.),
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    let session = EditorSession::new(
        EditorDocument::new(document(vec![a, b])).unwrap(),
        EditorRegistry::default(),
    );
    let doc = session.preview_scene();
    let stamp = PreviewStamp {
        document: session.stamp(),
        assets: crate::AssetRevision::default(),
    };
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(doc, Some(&PreviewAssets::default()))
        .unwrap();
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();
    let size = PanelSize::new(640., 360.).unwrap();
    let studio =
        ViewportCamera3D::new(size, Vec3::Z * 10., Vec3::ZERO, Default::default()).unwrap();
    let frame = |scene: &mut PreviewScene| {
        scene
            .render_input_3d(
                studio,
                Extent2d::new(640, 360).unwrap(),
                CameraShading3d::Lit,
                &[],
            )
            .unwrap();
        *scene.world().get::<Camera>(scene.shaded.camera).unwrap()
    };
    let perspective = PropertyAnimationClip::from_ron(
        r#"(duration_ns:10,tracks:[
        (component:"nara.Camera",path:"enabled",keyframes:[(time_ns:0,value:Bool(true))]),
        (component:"nara.Camera",path:"order",keyframes:[(time_ns:0,value:I64(-3))]),
        (component:"nara.Camera",path:"render_layers",keyframes:[(time_ns:0,value:I64(4))]),
        (component:"nara.Camera",path:"fov_y",keyframes:[(time_ns:0,value:F32(0.7))]),
        (component:"nara.Transform",path:"translation.x",keyframes:[(time_ns:0,value:F32(8.))])])"#,
    )
    .unwrap();
    scene
        .preview_animation(doc, stamp, Some((first, &perspective, Duration::ZERO)))
        .unwrap();
    let sampled = frame(&mut scene);
    assert_eq!((sampled.order, sampled.render_layers.bits()), (-3, 4));
    assert!(matches!(
        sampled.projection,
        CameraProjection::Perspective { fov_y: 0.7, .. }
    ));
    assert_eq!(
        scene
            .world()
            .get::<Transform>(scene.shaded.camera)
            .unwrap()
            .translation
            .x,
        8.
    );
    let ortho=PropertyAnimationClip::from_ron(r#"(duration_ns:10,tracks:[(component:"nara.Camera",path:"orthographic_height",keyframes:[(time_ns:0,value:F32(9.))])])"#).unwrap();
    scene
        .preview_animation(doc, stamp, Some((second, &ortho, Duration::ZERO)))
        .unwrap();
    assert!(matches!(
        frame(&mut scene).projection,
        CameraProjection::Orthographic { height: 9., .. }
    ));
    assert_eq!(
        *scene
            .world()
            .get::<Transform>(scene.entities[&first])
            .unwrap(),
        Transform::IDENTITY
    );
    scene.preview_animation(doc, stamp, None).unwrap();
    let restored = frame(&mut scene);
    assert!(matches!(
        restored.projection,
        CameraProjection::Orthographic { height: 15., .. }
    ));
    assert_eq!((restored.order, restored.render_layers.bits()), (0, 1));
    assert!(doc.entities[0].typed::<Transform>().unwrap().is_none());
}

#[test]
fn game_camera_preserves_viewport_and_gtao_and_uses_only_matching_global_skies() {
    use nara_render_data::{GtaoSettings, ProceduralSky, RenderLayers};
    use nara_scene::components::{RasterRect, UnitRect};
    let [private, mismatch, global, active] = [570, 571, 572, 573].map(entity_id);
    let mut a = SceneEntity::new(private, "Private");
    a.set(&CameraSource {
        order: 2,
        viewport: Some(RasterRect {
            x: 20,
            y: 10,
            width: 200,
            height: 100,
        }),
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    a.set(&ProceduralSky::default()).unwrap();
    let mut b = SceneEntity::new(mismatch, "Other layer");
    b.set(&ProceduralSky::default()).unwrap();
    let mut c = SceneEntity::new(global, "Layer 4");
    let sky = ProceduralSky {
        zenith: Color::rgb(0.3, 0.1, 0.8),
        ..Default::default()
    };
    c.set(&sky).unwrap();
    c.set(&RenderLayers::from_bits(4)).unwrap();
    let mut d = SceneEntity::new(active, "Active");
    let gtao = GtaoSettings {
        radius: 2.5,
        ..Default::default()
    };
    d.set(&gtao).unwrap();
    d.set(&CameraSource {
        render_layers: Some(4),
        normalized_viewport: Some(UnitRect {
            left: 0.5,
            top: 0.,
            right: 1.,
            bottom: 1.,
        }),
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    let mut doc = document(vec![a, b, c, d]);
    let mut scene = PreviewScene::new().unwrap();
    let studio = ViewportCamera3D::new(
        PanelSize::new(800., 400.).unwrap(),
        Vec3::Z * 10.,
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let render = |scene: &mut PreviewScene, mode| {
        scene.set_view_mode_3d(mode).unwrap();
        scene
            .render_input_3d(
                studio,
                Extent2d::new(800, 400).unwrap(),
                CameraShading3d::Lit,
                &[],
            )
            .unwrap();
        *scene.world().get::<Camera>(scene.shaded.camera).unwrap()
    };
    scene
        .install_document(&doc, Some(&PreviewAssets::default()))
        .unwrap();
    let view = render(&mut scene, Preview3dViewMode::GameCamera);
    assert_eq!(view.viewport, ViewportRect::new(400, 0, 400, 400));
    assert_eq!(view.pbr().unwrap().aspect_ratio, Some(1.));
    assert_eq!(
        scene.world().get::<ProceduralSky>(scene.shaded.camera),
        Some(&sky)
    );
    assert_eq!(
        scene.world().get::<GtaoSettings>(scene.shaded.camera),
        Some(&gtao)
    );
    let last = doc.entities.pop().unwrap();
    scene
        .install_document(&doc, Some(&PreviewAssets::default()))
        .unwrap();
    let other = render(&mut scene, Preview3dViewMode::GameCamera);
    assert_eq!(other.viewport, ViewportRect::new(20, 10, 200, 100));
    assert_eq!(other.pbr().unwrap().aspect_ratio, Some(2.));
    assert!(
        scene
            .world()
            .get::<GtaoSettings>(scene.shaded.camera)
            .is_none()
    );
    doc.entities.push(last);
    scene
        .install_document(&doc, Some(&PreviewAssets::default()))
        .unwrap();
    render(&mut scene, Preview3dViewMode::GameCamera);
    assert_eq!(
        scene.world().get::<GtaoSettings>(scene.shaded.camera),
        Some(&gtao)
    );
    render(&mut scene, Preview3dViewMode::Studio);
    assert!(
        scene
            .world()
            .get::<GtaoSettings>(scene.shaded.camera)
            .is_none()
    );
}

#[test]
fn virtual_pbr_camera_suggests_spatial_mode_but_needs_a_physical_camera() {
    use nara_editor_viewport::viewport::{SceneIssue, SceneReadinessReport};
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let schemas = registry.schemas().cloned().collect::<Vec<_>>();
    for (kind, spatial) in [("Pbr3d", true), ("Flat2d", false)] {
        let id = entity_id(600);
        let mut doc=SceneDocument::parse_with(&format!(r#"Scene(version:1,id:"3a66a71f-f13a-4d5b-8c0c-b561f7838373",entities:[
            (id:"{id}",name:"Virtual",components:{{"nara.VirtualCamera":(kind:{{"{kind}":()}})}})])"#),&schemas).unwrap();
        let mut scene = PreviewScene::new().unwrap();
        scene
            .install_document(&doc, Some(&PreviewAssets::default()))
            .unwrap();
        assert_eq!(scene.has_3d(), spatial);
        let report = SceneReadinessReport::inspect(&doc, scene.has_3d());
        let missing = if spatial {
            SceneIssue::MissingCamera3d
        } else {
            SceneIssue::MissingCamera2d
        };
        assert!(report.issues.contains(&missing));
        let nara_editor_core::EditorCommand::Create(camera) =
            missing.quick_fix(entity_id(601)).unwrap()
        else {
            panic!("expected a physical camera")
        };
        doc.entities.push(camera);
        assert!(
            !SceneReadinessReport::inspect(&doc, spatial)
                .issues
                .contains(&missing)
        );
    }
}
