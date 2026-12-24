use super::*;
use nara_render_data::CameraPresentationPoses;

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
