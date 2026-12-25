use nara_editor_viewport_wgpu::is_3d;
use std::{collections::BTreeMap, time::Duration};

use nara_asset::{AssetProductRef, AssetServer, Assets};
use nara_core::vfs::DirAssetSource;
use nara_core::{Affine2, Color, EntityUuid, Vec2, Vec3};
use nara_ecs::Component;
use nara_editor_core::{SceneChangeSet, animation_timeline::PropertyAnimationClip};
use nara_editor_viewport::viewport::ViewportCamera2D;
use nara_editor_viewport::viewport3d::ViewportCamera3D;
use nara_reflect::Schema;
use nara_render_3d::{CameraShading3d, RenderLayers};
use nara_render_core::{Extent2d, ViewportRect, image::ImageAsset};
use nara_render_data::Camera;
use nara_scene::components::{
    AmbientLight, CameraSource, Collider3dSource, DirectionalLight, ModelScene3dSource, PointLight,
    SkyboxSource,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, SpriteSource},
    spatial::{EulerRot, OriginExempt, RenderOrder2d, Transform, Visibility, is_origin_exempt},
};

use nara_editor_viewport_wgpu::{PreviewAssets, PreviewError, PreviewScene, PreviewStamp};

use std::fs;

use nara_core::Quat;
use nara_editor_viewport::viewport::{PanelPoint, PanelSize, WorldPoint};
use nara_render_data::{
    LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, PointLight2d, SpotLight2d,
    Unlit2d,
};

#[path = "../support/fixtures.rs"]
mod fixtures;
use fixtures::*;
mod lighting_tier1;
mod sprite3d;
mod unified_spatial;

#[test]
fn loop_end_pose_and_restore_use_the_expanded_prefab_child() {
    use nara_editor_core::{
        EditorDocument, EditorRegistry, EditorSession, animation_timeline::PropertyAnimationClip,
    };
    let [root, local, authored] = [1, 2, 3].map(entity_id);
    let mut child = SceneEntity::new(authored, "Child");
    child.parent = Some(local);
    child.set(&Transform::IDENTITY).unwrap();
    let mut player = SceneEntity::new(local, "Local");
    player
        .set(&nara_scene::components::AnimationSource { clip: asset_id(2) })
        .unwrap();
    let mut prefab = document(vec![player, child]);
    prefab.id = "3a66a71f-f13a-4d5b-8c0c-b561f7838374".parse().unwrap();
    let mut mount = SceneEntity::new(root, "Instance");
    mount.prefab = Some(nara_scene::authoring::PrefabInstance::new(asset_id(1)));
    let mut session = EditorSession::new(
        EditorDocument::new(document(vec![mount])).unwrap(),
        EditorRegistry::default(),
    );
    session
        .set_prefabs(BTreeMap::from([(asset_id(1), prefab)]))
        .unwrap();
    let doc = session.preview_scene();
    let resolved = doc.animation_targets.resolve(root, authored);
    assert_ne!(resolved, authored);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(doc, Some(&PreviewAssets::default()))
        .unwrap();
    let clip = PropertyAnimationClip::from_ron(&format!(
        r#"(duration_ns: 1000000000, mode: Loop, tracks: [(
            target_child: Some("{authored}"), component: "nara.Transform", path: "rotation_z",
            keyframes: [(time_ns: 0, value: F32(0.0)), (time_ns: 1000000000, value: F32(1.0))],
        )])"#
    ))
    .unwrap();
    let stamp = PreviewStamp {
        document: session.stamp(),
        assets: nara_editor_viewport_wgpu::AssetRevision::default(),
    };
    let rotation = |s: &PreviewScene| {
        s.world()
            .get::<Transform>(s.entity(resolved).unwrap())
            .unwrap()
            .rotation
    };
    scene
        .preview_animation(doc, stamp, Some((root, &clip, clip.duration())))
        .unwrap();
    assert!(rotation(&scene).abs_diff_eq(Quat::from_rotation_z(1.0), 1e-6));
    scene.preview_animation(doc, stamp, None).unwrap();
    assert_eq!(rotation(&scene), Quat::IDENTITY);
}

#[test]
fn material_only_image_and_project_shader_refresh_in_the_preview() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let [texture, material, shader, module] = [1, 2, 3, 4].map(asset_id);
    write_image(root, "assets/mask.png", texture, PNG);
    let path = "assets/mask.mat2d.ron";
    fs::write(
        root.join(path),
        format!(r#"Material2d(shader: "{shader}", textures: {{"mask": "{texture}"}})"#),
    )
    .unwrap();
    write_sidecar(root, path, material, nara_asset::MATERIAL_2D_IMPORTER);
    fs::write(
        root.join("assets/tuning.wesl"),
        "fn gain() -> f32 { return 0.25; }",
    )
    .unwrap();
    write_sidecar(
        root,
        "assets/tuning.wesl",
        module,
        nara_asset::SHADER_LIB_IMPORTER,
    );
    fs::write(
        root.join("assets/mask.2d.wesl"),
        r#"import package::tuning::gain;
        @if(BOOST) fn factor() -> f32 { return gain(); }
        @else fn factor() -> f32 { return 1.0; }
        fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
            return sampled * tint * textureSample(mask, sprite_sampler, uv) * factor();
        }"#,
    )
    .unwrap();
    let toggle = |enabled: bool| {
        fs::write(root.join("assets/mask.2d.wesl.meta"), format!(
        r#"AssetMeta(id: "{shader}", importer: "nara.shader-2d", settings: (features: {{"BOOST": {enabled}}}))"#)).unwrap()
    };
    toggle(true);
    let mut sprite = sprite_entity(entity_id(1), 0, None);
    sprite
        .set(&SpriteSource {
            material: Some(material),
            ..Default::default()
        })
        .unwrap();
    let doc = document(vec![sprite]);
    let source = DirAssetSource::new(root).unwrap();
    let load = |old: &PreviewAssets| PreviewAssets::load(&doc, &source, &scan(root), old).unwrap();
    let first = load(&PreviewAssets::default());
    let check = |assets: &PreviewAssets, expected: &str| {
        let wgsl = assets
            .material(material)
            .unwrap()
            .generation()
            .shader()
            .user_source();
        assert!(!wgsl.contains("import package"));
        assert!(wgsl.contains(expected), "{wgsl}");
    };
    check(&first, "0.25");
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&first)).unwrap();
    let product = AssetProductRef::primary(texture);
    let handle = scene
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<ImageAsset>(product)
        .unwrap();
    let hash = |scene: &PreviewScene| {
        scene
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .unwrap()
            .content_hash()
    };
    let original = hash(&scene);
    fs::write(
        root.join("assets/mask.png.meta"),
        format!(r#"AssetMeta(id: "{texture}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();
    let updated = load(&first);
    assert!(!first.same_content(&updated));
    scene.install_document(&doc, Some(&updated)).unwrap();
    assert_ne!(original, hash(&scene));
    fs::write(
        root.join("assets/tuning.wesl"),
        "fn gain() -> f32 { return 0.75; }",
    )
    .unwrap();
    let changed = load(&updated);
    assert!(!updated.same_content(&changed));
    check(&changed, "0.75");
    toggle(false);
    let disabled = load(&changed);
    assert!(!disabled.same_content(&changed));
    check(&disabled, "return 1.0;");
}

#[test]
fn switching_preview_pipelines_keeps_view_ids_separate_and_cuts_pbr_history() {
    let mut scene = PreviewScene::new().unwrap();
    let size = PanelSize::new(640., 360.).unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    let flat = ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap();
    let pbr = ViewportCamera3D::new(size, Vec3::Z * 5., Vec3::ZERO, Default::default()).unwrap();
    let mut last_cut = None;
    for _ in 0..2 {
        let input = scene.render_input(flat, extent).unwrap();
        let [view] = input.packet().views() else {
            panic!("expected one flat preview")
        };
        assert!(view.mapping_2d().is_some());
        let flat_id = view.id;
        let input = scene
            .render_input_3d(pbr, extent, CameraShading3d::Lit, &[])
            .unwrap();
        let [view] = input.packet().views() else {
            panic!("expected one PBR preview")
        };
        assert!(view.mapping_3d().is_some());
        assert_ne!(view.id, flat_id);
        let cut = scene
            .world()
            .get::<Camera>(scene.camera_3d())
            .unwrap()
            .pbr()
            .unwrap()
            .history_cut;
        assert_ne!(last_cut, cut);
        last_cut = cut;
    }
}

#[test]
fn extracted_camera_matches_logical_picking_after_dpi_rounding() {
    let camera = ViewportCamera2D::new(
        PanelSize::new(501.25, 263.75).unwrap(),
        WorldPoint(Vec2::new(7.0, -23.0)),
        1.7,
    )
    .unwrap();
    let mut scene = PreviewScene::new().unwrap();
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let extent = nara_editor_viewport_wgpu::physical_extent(&camera, scale).unwrap();
        let input = scene.render_input(camera, extent).unwrap();
        let view = &input.packet().views()[0];
        let physical = Vec2::new(extent.width as f32, extent.height as f32);
        for point in [Vec2::ZERO, Vec2::new(45.0, 29.0), Vec2::new(-80.0, -52.0)] {
            let expected = camera.world_to_panel(WorldPoint(point)).unwrap().0;
            let viewport = view.world_to_viewport(point).unwrap();
            let actual = viewport / physical * camera.panel_size().as_vec2();
            assert!(
                (expected - actual).length() < 0.0002,
                "{scale}: {expected} != {actual}"
            );
            assert!((view.viewport_to_world(viewport).unwrap() - point).length() < 0.0002);
        }
    }
}

#[test]
fn spatial_only_components_select_3d_mode() {
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue};
    for component in [
        "nara.RigidBody3d",
        "nara.Billboard3dSource",
        "nara.WorldUi3d",
        "nara.Light3d",
        "nara.SpotLight",
        "nara.Decal3dSource",
        "nara.PointLight2d",
        "nara.SpriteSource",
    ] {
        let mut row = SceneEntity::new(entity_id(1), "marker");
        row.components.insert(
            ComponentTypeId::new(component),
            nara_scene::authoring::SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::Bool(true),
            ),
        );
        assert_eq!(
            is_3d(&row),
            !matches!(component, "nara.PointLight2d" | "nara.SpriteSource")
        );
    }
}

#[test]
fn bare_camera_retains_pick_bounds_without_a_clay_mesh() {
    let id = entity_id(1);
    let mut camera = SceneEntity::new(id, "Camera");
    camera.set(&CameraSource::pbr_3d()).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(&document(vec![camera]), None)
        .unwrap();
    let marker = scene.marker(id).unwrap();
    assert!(marker.is_camera() && marker.is_empty());
    assert!(
        scene
            .world()
            .get::<nara_render_3d::Mesh3d>(scene.entity(id).unwrap())
            .is_none()
    );
    assert!(
        nara_editor_viewport::viewport3d::PickCandidate3D::new(
            id,
            marker.bounds(),
            scene.world_3d(id).unwrap()
        )
        .is_some()
    );
}

#[test]
fn hidden_parent_light_restores_studio_lighting() {
    use nara_render_3d::{ProceduralSky, Skybox};
    let mut parent = SceneEntity::new(entity_id(1), "Rig");
    parent.set(&Transform::IDENTITY).unwrap();
    let mut light = SceneEntity::new(entity_id(2), "Key");
    light.parent = Some(parent.id);
    light.set(&DirectionalLight::default()).unwrap();
    let mut doc = document(vec![parent, light]);
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::default();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let camera = scene.camera_3d();
    let changes = SceneChangeSet {
        updated: vec![entity_id(1)],
        ..Default::default()
    };
    for hidden in [true, false, true] {
        doc.entities[0]
            .set(&if hidden {
                Visibility::Hidden
            } else {
                Visibility::Inherited
            })
            .unwrap();
        scene.install_changes(&doc, &assets, &changes).unwrap();
        assert_eq!(scene.world().get::<ProceduralSky>(camera).is_some(), hidden);
        assert_eq!(scene.visible_pose(entity_id(2)).is_none(), hidden);
    }
    doc.entities[1].set(&SkyboxSource::default()).unwrap();
    let mut sky = SceneEntity::new(entity_id(3), "Visible sky");
    sky.set(&SkyboxSource {
        color: Color::WHITE,
        ..Default::default()
    })
    .unwrap();
    doc.entities.push(sky);
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_eq!(
        scene.world().get::<Skybox>(camera).unwrap().color,
        Color::WHITE
    );
}

#[test]
fn preview_2d_lighting_updates_removes_and_surfaces_support_manifest() {
    use nara_editor_viewport::viewport::Preview2dSupportLevel;
    use nara_reflect::ComponentTypeId;
    use nara_render_2d::lighting::capture_lighting_2d;
    use nara_render_data::ParticleEmitter2d;

    let [lamp_id, blocker_id, fx_id] = [330, 331, 332].map(entity_id);
    let mut lamp = SceneEntity::new(lamp_id, "Lamp");
    let initial_point = PointLight2d::default()
        .with_radius(48.0)
        .with_intensity(1.5);
    let spot = SpotLight2d::default().with_radius(72.0);
    let shadow = LightShadow2d::default().with_source_radius(3.0);
    let ambient = Lighting2d {
        ambient: Color::rgb(0.25, 0.3, 0.4),
    };
    lamp.set(&Transform::from_xy(10.0, 12.0)).unwrap();
    lamp.set(&initial_point).unwrap();
    lamp.set(&spot).unwrap();
    lamp.set(&shadow).unwrap();
    lamp.set(&ambient).unwrap();

    let mut blocker = SceneEntity::new(blocker_id, "Wall");
    let occluder = LightOccluder2d::rect(Vec2::new(24.0, 8.0));
    let polygon = LightOccluderShape2d::polygon(vec![
        Vec2::new(-12.0, -4.0),
        Vec2::new(12.0, -4.0),
        Vec2::new(0.0, 8.0),
    ])
    .unwrap();
    blocker.set(&Transform::from_xy(20.0, 12.0)).unwrap();
    blocker.set(&occluder).unwrap();
    blocker.set(&polygon).unwrap();
    blocker.set(&Unlit2d).unwrap();

    let mut fx = SceneEntity::new(fx_id, "Sparks");
    fx.set(&Transform::IDENTITY).unwrap();
    fx.set(&ParticleEmitter2d::default()).unwrap();

    let mut doc = document(vec![lamp, blocker, fx]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let initial_rebuilds = scene.full_rebuilds();

    let lamp_entity = scene.entity(lamp_id).unwrap();
    let blocker_entity = scene.entity(blocker_id).unwrap();
    assert_eq!(
        scene.world().get::<PointLight2d>(lamp_entity),
        Some(&initial_point)
    );
    assert_eq!(scene.world().get::<SpotLight2d>(lamp_entity), Some(&spot));
    assert_eq!(
        scene.world().get::<LightShadow2d>(lamp_entity),
        Some(&shadow)
    );
    assert_eq!(
        scene.world().get::<Lighting2d>(scene.camera_2d()),
        Some(&ambient)
    );
    assert_eq!(
        scene.world().get::<LightOccluder2d>(blocker_entity),
        Some(&occluder)
    );
    assert_eq!(
        scene.world().get::<LightOccluderShape2d>(blocker_entity),
        Some(&polygon)
    );
    assert_eq!(scene.world().get::<Unlit2d>(blocker_entity), Some(&Unlit2d));

    let captured = capture_lighting_2d(scene.world()).expect("2D lighting snapshot");
    assert_eq!(captured.point_lights().len(), 1);
    assert_eq!(captured.point_lights()[0].radius, 48.0);
    assert_eq!(captured.spot_lights().len(), 1);
    assert_eq!(captured.occluders().len(), 1);

    let report = scene.support_2d();
    assert!(report.has_unsupported());
    assert_eq!(report.unsupported.len(), 1);
    assert_eq!(
        report.unsupported[0].component_id,
        ParticleEmitter2d::COMPONENT_ID
    );
    assert_eq!(report.unsupported[0].entity_ids, vec![fx_id]);
    assert_eq!(
        report.unsupported[0].support,
        Preview2dSupportLevel::PlayOnly
    );

    // Incremental radius update updates preview ECS and extracted lighting without full rebuild.
    let resized = initial_point.with_radius(112.0);
    doc.entities[0].set(&resized).unwrap();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![lamp_id],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.full_rebuilds(), initial_rebuilds);
    assert_eq!(
        scene.world().get::<PointLight2d>(lamp_entity),
        Some(&resized)
    );
    let resized_capture = capture_lighting_2d(scene.world()).expect("resized lighting snapshot");
    assert_eq!(resized_capture.point_lights()[0].radius, 112.0);

    // Hiding the entity with Lighting2d clears the preview camera ambient; unhiding restores it.
    assert!(!scene.sync_hidden(&[lamp_id].into()).unwrap());
    assert_eq!(scene.world().get::<Lighting2d>(scene.camera_2d()), None);
    assert!(!scene.sync_hidden(&Default::default()).unwrap());
    assert_eq!(
        scene.world().get::<Lighting2d>(scene.camera_2d()),
        Some(&ambient)
    );

    // Undo / removal cleans up components and restores camera ambient + support report.
    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(PointLight2d::COMPONENT_ID));
    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(Lighting2d::COMPONENT_ID));
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(LightOccluderShape2d::COMPONENT_ID));
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(LightOccluder2d::COMPONENT_ID));
    doc.entities.pop();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![lamp_id, blocker_id],
                removed: vec![fx_id],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.world().get::<PointLight2d>(lamp_entity), None);
    assert_eq!(scene.world().get::<Lighting2d>(scene.camera_2d()), None);
    assert_eq!(scene.world().get::<LightOccluder2d>(blocker_entity), None);
    assert_eq!(
        scene.world().get::<LightOccluderShape2d>(blocker_entity),
        None
    );
    assert!(!scene.support_2d().has_unsupported());
}

#[test]
fn game_camera_mode_disables_studio_fill_and_never_mutates_scene_document() {
    use nara_editor_viewport::viewport::{Preview3dCameraStatus, Preview3dViewMode};
    use nara_render_3d::{OutlineSettings3d, ProceduralSky};

    let room_id = entity_id(401);
    let mut room = SceneEntity::new(room_id, "Unlit Room");
    room.set(&Transform::IDENTITY).unwrap();
    room.set(&Collider3dSource::default()).unwrap();

    let doc = document(vec![room]);
    let snapshot_before = doc.clone();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, None).unwrap();

    // Default Studio mode illuminates an unlit room via studio helper lights and enables outlines.
    assert_eq!(scene.view_mode_3d(), Preview3dViewMode::Studio);
    assert!(scene.parity_3d().studio_fill_active);
    assert_eq!(scene.parity_3d().authored_light_count, 0);
    assert_eq!(scene.parity_3d().proxies.len(), 1);
    assert!(matches!(
        scene.parity_3d().camera,
        Preview3dCameraStatus::NoAuthoredCamera { .. }
    ));
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.studio_light())
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<AmbientLight>(scene.studio_light())
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<ProceduralSky>(scene.camera_3d())
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<OutlineSettings3d>(scene.camera_3d())
            .unwrap()
            .enabled
    );

    // Switching to GameCamera removes ALL implicit studio fill lights, fallback sky, and outlines.
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();
    assert_eq!(scene.view_mode_3d(), Preview3dViewMode::GameCamera);
    assert!(!scene.parity_3d().studio_fill_active);
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.studio_light())
            .is_none()
    );
    assert!(
        scene
            .world()
            .get::<AmbientLight>(scene.studio_light())
            .is_none()
    );
    assert!(
        scene
            .world()
            .get::<ProceduralSky>(scene.camera_3d())
            .is_none()
    );
    assert!(
        !scene
            .world()
            .get::<OutlineSettings3d>(scene.camera_3d())
            .unwrap()
            .enabled
    );

    let studio_cam = ViewportCamera3D::new(
        PanelSize::new(640.0, 360.0).unwrap(),
        Vec3::new(0.0, 2.0, 6.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Lit, &[room_id])
        .unwrap();
    assert_eq!(
        scene
            .world()
            .get::<Camera>(scene.camera_3d())
            .unwrap()
            .clear_color,
        Some(Color::BLACK)
    );
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.studio_light())
            .is_none()
    );

    // Returning to Studio restores fill lighting, fallback sky, and outline settings cleanly.
    scene.set_view_mode_3d(Preview3dViewMode::Studio).unwrap();
    assert!(scene.parity_3d().studio_fill_active);
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.studio_light())
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<AmbientLight>(scene.studio_light())
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<ProceduralSky>(scene.camera_3d())
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<OutlineSettings3d>(scene.camera_3d())
            .unwrap()
            .enabled
    );
    // Studio helper lights must never leak into the authored SceneDocument.
    assert_eq!(scene.document(), Some(&snapshot_before));
}

#[test]
fn game_camera_applies_authored_pose_fov_quality_tier_and_reports_parity() {
    use nara_editor_viewport::viewport::{Preview3dCameraStatus, Preview3dViewMode};
    use nara_render_3d::{CameraProjection, MsaaSamples, RenderQualityTier, ShadowConfig3d};
    use nara_render_data::{BloomSettings, DdgiVolume3d};
    use nara_scene::components::ParticleEmitter3dSource;

    let [cam_id, lamp_id, proxy_id, missing_model_id, fx_id] =
        [410, 411, 412, 413, 414].map(entity_id);
    let cam_pose = Transform::from_xyz(3.0, 2.5, 7.0).looking_at(Vec3::ZERO, Vec3::Y);
    let custom_clear = Color::rgb(0.05, 0.08, 0.14);
    let authored_fov = 42.0_f32.to_radians();

    let mut cam = SceneEntity::new(cam_id, "Hero Cam");
    cam.set(&cam_pose).unwrap();
    cam.set(&CameraSource {
        enabled: true,
        order: 0,
        clear_color: Some(custom_clear),
        aspect_ratio: Some(16.0 / 9.0),
        msaa_4x: true,

        orthographic_height: None,
        fov_y: authored_fov,
        near: 0.25,
        far: Some(120.0),
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    cam.set(&RenderLayers::layer(2)).unwrap();
    cam.set(&BloomSettings::default()).unwrap();

    let mut lamp = SceneEntity::new(lamp_id, "Key Lamp");
    lamp.set(&Transform::from_xyz(0.0, 4.0, 2.0)).unwrap();
    lamp.set(&PointLight::default()).unwrap();

    let mut proxy = SceneEntity::new(proxy_id, "Crate Proxy");
    proxy.set(&Transform::IDENTITY).unwrap();
    proxy.set(&Collider3dSource::default()).unwrap();

    let missing_ref = AssetProductRef::primary(asset_id(413));
    let mut missing = SceneEntity::new(missing_model_id, "Pending Prop");
    missing.set(&Transform::from_xyz(-2.0, 0.0, 0.0)).unwrap();
    missing
        .set(&ModelScene3dSource {
            model: missing_ref,
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();

    let mut fx = SceneEntity::new(fx_id, "Vault FX");
    fx.set(&Transform::IDENTITY).unwrap();
    fx.set(&ParticleEmitter3dSource::default()).unwrap();
    fx.set(&DdgiVolume3d::default()).unwrap();

    let doc = document(vec![cam, lamp, proxy, missing, fx]);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(&doc, Some(&PreviewAssets::default()))
        .unwrap();
    scene.set_quality_3d(RenderQualityTier::Low).unwrap();
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();

    let studio_cam = ViewportCamera3D::new(
        PanelSize::new(800.0, 520.0).unwrap(),
        Vec3::new(10.0, 9.0, 12.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(800, 520).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Wireframe, &[proxy_id])
        .unwrap();

    let camera_entity = scene.camera_3d();
    let camera_comp = scene.world().get::<Camera>(camera_entity).unwrap();
    assert_eq!(
        camera_comp.projection,
        CameraProjection::Perspective {
            fov_y: authored_fov,
            near: 0.25,
            far: Some(120.0),
        }
    );
    assert_eq!(camera_comp.pbr().unwrap().aspect_ratio, Some(16.0 / 9.0));
    assert_eq!(camera_comp.clear_color, Some(custom_clear));
    assert_eq!(camera_comp.pbr().unwrap().msaa, MsaaSamples::X4);
    assert_eq!(camera_comp.pbr().unwrap().shading, CameraShading3d::Lit);
    assert_eq!(camera_comp.render_layers, RenderLayers::layer(2));
    let actual_pose = scene.world().get::<Transform>(camera_entity).unwrap();
    assert!(
        actual_pose
            .translation
            .abs_diff_eq(cam_pose.translation, 1e-4)
    );
    assert!(
        (actual_pose.rotation * Vec3::NEG_Z).abs_diff_eq(cam_pose.rotation * Vec3::NEG_Z, 1e-4)
    );
    assert_eq!(
        *scene.world().resource::<RenderQualityTier>(),
        RenderQualityTier::Low
    );
    assert_eq!(
        *scene.world().resource::<nara_render_3d::ShadowConfig3d>(),
        ShadowConfig3d::for_quality_tier(RenderQualityTier::Low)
    );

    let parity = scene.parity_3d();
    assert_eq!(parity.view_mode, Preview3dViewMode::GameCamera);
    assert_eq!(parity.quality_tier, RenderQualityTier::Low);
    assert!(!parity.studio_fill_active);
    assert_eq!(
        parity.camera,
        Preview3dCameraStatus::AuthoredEntity {
            entity: cam_id,
            name: "Hero Cam".to_owned(),
            order: 0,
        }
    );
    assert_eq!(parity.authored_light_count, 1);
    assert_eq!(parity.authored_camera_count, 1);
    assert_eq!(parity.proxies.len(), 3);
    let proxy_ids: Vec<EntityUuid> = parity.proxies.iter().map(|entry| entry.entity).collect();
    assert!(proxy_ids.contains(&proxy_id));
    assert!(proxy_ids.contains(&missing_model_id));
    assert!(proxy_ids.contains(&fx_id));
    assert_eq!(parity.missing_products.len(), 1);
    assert_eq!(parity.missing_products[0].product, missing_ref);
    assert_eq!(parity.missing_products[0].kind, "model");
    let skipped_ids: Vec<&str> = parity
        .skipped_components
        .iter()
        .map(|entry| entry.component_id.as_str())
        .collect();
    assert!(skipped_ids.contains(&BloomSettings::COMPONENT_ID));
    assert!(skipped_ids.contains(&DdgiVolume3d::COMPONENT_ID));
    assert!(skipped_ids.contains(&ParticleEmitter3dSource::COMPONENT_ID));

    // Toggling back to Studio restores the orbital Studio camera, shading, and clears camera layers.
    scene.set_view_mode_3d(Preview3dViewMode::Studio).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Wireframe, &[proxy_id])
        .unwrap();
    let restored = scene.world().get::<Camera>(camera_entity).unwrap();
    assert_eq!(restored.pbr().unwrap().shading, CameraShading3d::Wireframe);
    assert_eq!(restored.pbr().unwrap().msaa, MsaaSamples::Off);
    assert_eq!(restored.render_layers, RenderLayers::DEFAULT);
    let restored_pose = scene.world().get::<Transform>(camera_entity).unwrap();
    assert!(
        restored_pose
            .translation
            .abs_diff_eq(studio_cam.position(), 1e-4)
    );
}
