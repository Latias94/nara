use super::*;
use nara_render_data::{CameraProjection, CameraShotOverrides, RenderLayers, ShotOverride};

#[test]
fn route_tests_the_full_body_without_excluding_other_parts_of_the_floor() {
    use nara_physics3d::{CompoundCollider3d, PhysicsPose3d};
    let mut app = physics_app();
    let part = |center: [f32; 3], half: [f32; 3]| {
        (
            PhysicsPose3d::new(center.into(), nara_core::Quat::IDENTITY),
            Collider3d::Cuboid {
                half_extents: half.into(),
            },
        )
    };
    let shape = CompoundCollider3d::new(vec![
        part([0., -0.1, 0.], [3., 0.1, 3.]),
        part([0., 1.5, 0.], [0.5, 0.05, 0.5]),
        part([0.26, 0.42, 0.], [0.02, 0.02, 0.5]),
    ])
    .unwrap();
    app.world_mut().unwrap().spawn((
        Name::new("room"),
        Transform::default(),
        RigidBody3d::Static,
        shape,
    ));
    let mut session = Session::start(app);
    session.run(step(1));
    let query=serde_json::from_value(json!({"waypoints":[[0.,0.,0.],[0.,0.,0.1]],"agent_height":1.9,"foot_radius":0.3,"step_height":0.3})).unwrap();
    let r = session.observe(
        ObserveView::RouteClearance,
        ObserveFilter {
            route_clearance: Some(query),
            ..Default::default()
        },
    );
    let report: RouteClearanceReport = serde_json::from_value(r.data).unwrap();
    assert!(report.gaps.is_empty());
    assert_eq!(report.headroom_intrusions.len(), 2);
    assert_eq!(report.body_collisions.len(), 2, "{report:?}");
    assert!(
        report
            .body_collisions
            .iter()
            .all(|c| c.blocker_entity.as_deref() == Some("room") && c.measured > 0.)
    );
}

fn pick_at(x: f32, y: f32) -> ObserveFilter {
    ObserveFilter {
        pick_screen_pos: Some([x, y]),
        ..Default::default()
    }
}
fn sightline() -> ObserveFilter {
    ObserveFilter {
        sightline: Some(SightlineQuery {
            camera_name: None,
            target_entity: "hero".into(),
            target_height: 2.,
            reference_height_px: 1000.,
            landmark_entities: vec!["outside".into()],
        }),
        ..Default::default()
    }
}

#[test]
fn orthographic_shot_uses_parallel_rays_and_actual_viewport() {
    let mut app = physics_app();
    let w = app.world_mut().unwrap();
    let camera = w
        .spawn((
            Name::new("camera"),
            Camera::pbr_3d()
                .with_viewport(nara_core::ViewportRect::new(100, 50, 800, 400).unwrap()),
            Transform::default(),
        ))
        .id();
    let mut shots = CameraShotOverrides::default();
    shots.insert(
        camera,
        ShotOverride::Pbr {
            world_from_camera: nara_core::Mat4::from_translation(Vec3::new(0., 1., 9.)),
            projection: CameraProjection::Orthographic {
                height: 4.,
                zoom: 1.,
                near: 1.,
                far: 12.,
            },
            local_offset: Some(nara_core::Mat4::from_translation(Vec3::Z)),
        },
    );
    w.insert_resource(shots);
    w.spawn((Name::new("hero"), Transform::from_translation(Vec3::X * 2.)));
    w.spawn((
        Name::new("outside"),
        Transform::from_translation(Vec3::X * 10.),
    ));
    collider(w, "before near", [2., 1., 9.5], [0.1, 2., 0.1]);
    collider(w, "wall", [2., 1., 5.], [0.1, 2., 0.1]);
    collider(w, "beyond far", [0., 1., -2.5], [0.1, 2., 0.1]);
    let mut s = Session::start(app);
    s.run(step(1));
    let info = s.observe(ObserveView::Camera, Default::default());
    assert_eq!(info.data["cameras"][0]["pose_source"], "extracted");
    assert_eq!(info.data["cameras"][0]["position"], json!([0., 1., 10.]));
    let r = s.observe(ObserveView::Sightline, sightline());
    let report: SightlineReport = serde_json::from_value(r.data).unwrap();
    assert_eq!(report.screen_rect, Some([700., 150., 0., 200.]));
    assert_eq!(report.hero_px_720p, 360.);
    assert!(!report.landmarks[0].in_frustum && !report.landmarks[0].clear);
    assert!(
        report
            .body_points
            .iter()
            .all(|p| p.blocker_entity.as_deref() == Some("wall")),
        "{report:?}"
    );
    assert_eq!(
        s.observe(ObserveView::Pick, pick_at(700., 250.)).data["hits"][0]["entity"],
        "wall"
    );
    assert_eq!(
        s.observe(ObserveView::Pick, pick_at(500., 250.)).data["hits"],
        json!([])
    );
}

#[test]
fn pick_checks_viewport_before_raycast_and_surfaces_missing_geometry() {
    let mut app = App::new();
    app.world_mut().unwrap().spawn((
        Camera::pbr_3d().with_viewport(nara_core::ViewportRect::new(10, 20, 200, 100).unwrap()),
        Transform::default(),
    ));
    let mut s = Session::start(app);
    for pos in [[9., 50.], [210., 50.], [60., 120.]] {
        assert_eq!(
            s.observe(ObserveView::Pick, pick_at(pos[0], pos[1])).data["hits"],
            json!([])
        );
    }
    let reply = s.rpc(Request::Observe(ObserveRequest {
        view: ObserveView::Pick,
        filter: pick_at(50., 50.),
        fence: None,
        max_bytes: None,
    }));
    assert!(
        matches!(reply,Response::Error{code,message} if code=="observe_failed" && message.contains("geometry"))
    );
}

#[test]
fn perspective_pick_obeys_off_axis_clip_distance_visibility_and_layers() {
    let mut app = App::new();
    let w = app.world_mut().unwrap();
    let mut camera =
        Camera::pbr_3d().with_viewport(nara_core::ViewportRect::new(0, 0, 400, 400).unwrap());
    camera.projection = CameraProjection::Perspective {
        near: 1.,
        far: Some(10.),
        fov_y: std::f32::consts::FRAC_PI_2,
    };
    w.spawn((camera, Transform::default()));
    for (name, z, layer, visibility) in [
        ("hidden", -2., 0, nara_scene::Visibility::Hidden),
        ("masked", -3., 2, nara_scene::Visibility::Visible),
        ("outside", -10.1, 0, nara_scene::Visibility::Visible),
        ("target", -9.9, 0, nara_scene::Visibility::Visible),
    ] {
        let mesh = nara_asset::model::MeshAsset::new(
            vec![Vec3::new(-1., -1., 0.), Vec3::new(1., -1., 0.), Vec3::Y],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap();
        w.spawn((
            Name::new(name),
            nara_render_data_3d::Mesh3d::from_mesh(mesh),
            Transform::from_translation(Vec3::new(-0.8 * z, 0., z)),
            RenderLayers::layer(layer),
            visibility,
        ));
    }
    let mut s = Session::start(app);
    let r = s.observe(ObserveView::Pick, pick_at(360., 200.));
    assert_eq!(r.data["hits"][0]["entity"], "target", "{r:?}");
    assert!(r.data["hits"][0]["distance"].as_f64().unwrap() > 10.);
}

#[test]
fn image_camera_resolves_its_normalized_viewport_before_extraction() {
    use nara_render_data::{NormalizedViewport, RenderImage2d, RenderTarget};
    let mut app = App::new();
    let mut images = nara_asset::Assets::<RenderImage2d>::default();
    let handle = RenderImage2d::allocate_handle().unwrap();
    images.insert(
        handle,
        RenderImage2d {
            width: 600,
            height: 300,
        },
    );
    let w = app.world_mut().unwrap();
    w.insert_resource(images);
    w.spawn((
        Camera::pbr_3d()
            .with_target(RenderTarget::Image(handle))
            .with_normalized_viewport(NormalizedViewport::new(0.5, 0., 1., 1.).unwrap()),
        Transform::default(),
    ));
    let mut session = Session::start(app);
    let info = session.observe(ObserveView::Camera, Default::default());
    let camera = &info.data["cameras"][0];
    assert_eq!(camera["viewport"], json!([300, 0, 300, 300]));
    assert_eq!(camera["pose_source"], "transform_fallback");
}

#[test]
fn sprite_pick_ignores_hidden_entities_and_non_intersecting_snapshot_layers() {
    use nara_render_data_3d::{Sprite3dFilterMode, Sprite3dPickQuad, Sprite3dPickSnapshot};
    let mut app = App::new();
    let world = app.world_mut().unwrap();
    world.spawn((Camera::pbr_3d(), Transform::from_translation(Vec3::Z * 5.)));
    let mut snapshot = Sprite3dPickSnapshot::default();
    let mut quads = vec![];
    for (name, z, visibility, layer) in [
        ("hidden", 3., nara_scene::Visibility::Hidden, 0),
        ("masked", 2., nara_scene::Visibility::Visible, 1),
        ("visible", 1., nara_scene::Visibility::Visible, 0),
    ] {
        let entity = world.spawn((Name::new(name), visibility)).id();
        quads.push(Sprite3dPickQuad {
            entity,
            render_layers: RenderLayers::layer(layer),
            center: Vec3::Z * z,
            right_half: Vec3::X,
            up_half: Vec3::Y,
            uv_min: nara_core::Vec2::ZERO,
            uv_max: nara_core::Vec2::ONE,
            flip_x: false,
            flip_y: false,
            alpha_cutoff: 0.,
            double_sided: true,
            filter_mode: Sprite3dFilterMode::Linear,
            outline_alpha: 0.,
            outline_width_texels: 0.,
            sort_key: 0.,
            image: None,
            layer_images: Vec::new(),
            depth_map: None,
        });
    }
    snapshot.set_fallback_quads(quads);
    world.insert_resource(snapshot);
    let mut session = Session::start(app);
    let r = session.observe(ObserveView::Pick, pick_at(640., 360.));
    assert_eq!(r.data["hits"][0]["entity"], "visible");
}
