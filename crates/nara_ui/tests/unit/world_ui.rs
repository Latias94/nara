use std::time::Duration;

use nara_asset::{AssetPlugin, AssetProductRef};
use nara_core::{Mat4, Vec3};
use nara_input::InputPlugin;
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewMapping3d, ViewportRect,
};
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform, Visibility};

use super::*;
use crate::{UiDocument, UiPlugin};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, SpatialPlugin, UiPlugin))
        .unwrap();
    app
}

#[test]
fn directed_panel_mount_resolves_after_camera_publication_and_restores_next_frame() {
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
    use nara_ecs::{IntoScheduleConfigs, ResMut};

    let mut app = app();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let (id, panel) = mount(&mut app);
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xyz(100.0, 0.0, 0.0)).id();
    let child = world
        .spawn((panel, Transform::from_xyz(0.0, 0.0, -3.0), ChildOf(parent)))
        .id();
    world.init_resource::<CameraPresentationPoses>();
    app.add_systems(
        CoreStage::Extract,
        (move |mut poses: ResMut<CameraPresentationPoses>| {
            poses.clear_poses();
            if poses.get_director(parent).is_some() {
                poses.insert_pose(
                    child,
                    Affine3A::from_translation(Vec3::new(20.0, 0.0, -3.0)),
                );
            }
        })
        .in_set(SpatialExtractSet::PbrViews),
    )
    .unwrap();
    for directed in [true, false, true, false] {
        let mut poses = app
            .world_mut()
            .unwrap()
            .resource_mut::<CameraPresentationPoses>();
        poses.clear_directors();
        if directed {
            poses.insert_director(parent, Affine3A::from_translation(Vec3::X * 20.0));
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let Some(UiSurfaceMode::WorldSpace3d { transform, .. }) =
            world.non_send::<Ui>().surface_mode(id)
        else {
            panic!("missing panel")
        };
        assert_eq!(transform.w_axis.x, if directed { 20.0 } else { 100.0 });
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation().x,
            100.0
        );
    }
}

fn mount(app: &mut App) -> (UiId, (WorldUi3d, WorldUiMount)) {
    let document = UiDocument::from_fretb(
        include_bytes!("../fixtures/simple.fretb"),
        "SmallPanelButton",
    )
    .unwrap();
    let id = app.world_mut().unwrap().non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    (
        id,
        WorldUiMount::from_ui_id(id, Vec2::new(1.0, 0.5), Extent2d::new(100, 50).unwrap()),
    )
}

fn cooked_panel_source(app: &mut App) -> (AssetProductRef, Handle<UiDocumentAsset>) {
    use nara_asset::{
        AssetAppExt, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        fret::FretDocumentAsset,
        source::{MemoryAssetSource, asset_id_path},
    };
    use std::sync::Arc;

    let id = "ed887534-027e-4735-a0ff-871c4aeefaaf".parse().unwrap();
    let reference = AssetProductRef::primary(id);
    // Two templates require both the asset reference and template to survive cloning.
    let document = FretDocumentAsset::new(
        Arc::from(&include_bytes!("../fixtures/simple.fretb")[..]),
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let mut source = MemoryAssetSource::new();
    source
        .insert(&asset_id_path(id), document.encode_cooked().unwrap())
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        source,
        [(id, NpakEntryKind::FretBundle)],
    ))
    .unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .reserve_product(reference)
        .unwrap();
    (reference, handle)
}

#[test]
fn reserved_document_is_loaded_and_entity_clones_keep_reusable_sources_only() {
    use nara_ecs::bevy_ecs::entity::EntityCloner;
    use std::time::Instant;

    let mut app = app();
    let (asset, handle) = cooked_panel_source(&mut app);
    let (external_id, external) = mount(&mut app);
    let world = app.world_mut().unwrap();
    let authored = world
        .spawn(WorldUi3d::new(
            WorldUiSource::Document {
                asset,
                template: Some("Panel".into()),
            },
            Vec2::ONE,
            WorldUiResolution {
                width: 100,
                height: 50,
            },
        ))
        .id();
    let (panel, code_mount) =
        WorldUiMount::from_document(handle, Vec2::ONE, Extent2d::new(100, 50).unwrap());
    let code_first = world.spawn((panel, code_mount.with_template("Panel"))).id();
    let external = world.spawn(external).id();
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.world().non_send::<Ui>().world_ui_id(authored).is_none() {
        let state = app.world().resource::<AssetStates>().state(handle.id());
        let error = app
            .world()
            .non_send::<Ui>()
            .world_mounts
            .get(&authored)
            .and_then(|mount| mount.error.as_ref());
        assert!(error.is_none(), "UI mounting failed: {error:?}");
        assert!(
            Instant::now() < deadline
                && !matches!(
                    state.map(nara_asset::AssetState::load_state),
                    Some(nara_asset::LoadState::Failed { .. })
                ),
            "reserved UI document never mounted: {state:?}"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<Assets<UiDocumentAsset>>()
            .get(handle)
            .is_some()
    );
    let mut cloner = EntityCloner::build_opt_out(world).finish();
    let copied = cloner.spawn_clone(world, code_first);
    let copied_external = cloner.spawn_clone(world, external);
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    let original = ui.world_ui_id(code_first).unwrap();
    let clone = ui.world_ui_id(copied).unwrap();
    assert_ne!(
        ui.document(original).unwrap().tree().id(),
        ui.document(clone).unwrap().tree().id()
    );
    assert_eq!(ui.world_ui_id(external), Some(external_id));
    assert_eq!(ui.world_ui_id(copied_external), None);
}

#[test]
fn document_mount_requeues_after_its_staged_image_is_prefetched() {
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetSourcePath, LoadState, NpakEntryKind,
        RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetRequest, RuntimeAssetSource,
        SegmentCancellation,
        fret::{FretAssetLink, FretDocumentAsset},
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_core::AssetId;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Instant,
    };

    struct StagedPanel {
        document: AssetId,
        bundle: Vec<u8>,
        image: AssetId,
        image_bytes: Vec<u8>,
        resident: AtomicBool,
        document_reads: Arc<AtomicUsize>,
    }

    impl RuntimeAssetBackend for StagedPanel {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            _: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            if id == self.document {
                self.document_reads.fetch_add(1, Ordering::Relaxed);
                return Ok(self.bundle.clone());
            }
            if id == self.image && self.resident.load(Ordering::Relaxed) {
                return Ok(self.image_bytes.clone());
            }
            Err(AssetLoadError::NotResident {
                reference: AssetProductRef::primary(id),
            })
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            if reference == AssetProductRef::primary(self.document)
                || (reference == AssetProductRef::primary(self.image)
                    && self.resident.load(Ordering::Relaxed))
            {
                return Ok(());
            }
            Err(AssetLoadError::NotResident { reference })
        }

        fn request<'a>(
            &'a self,
            reference: AssetProductRef,
            _: &'a SegmentCancellation,
        ) -> RuntimeAssetRequest<'a> {
            Box::pin(async move {
                assert_eq!(reference, AssetProductRef::primary(self.image));
                self.resident.store(true, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    let document = "ed887534-027e-4735-a0ff-871c4aeefaaf".parse().unwrap();
    let image = "ed887534-027e-4735-a0ff-871c4aeefab0".parse().unwrap();
    let image_reference = AssetProductRef::primary(image);
    let bundle = FretDocumentAsset::new(
        Arc::from(&include_bytes!("../fixtures/panel.fretb")[..]),
        Default::default(),
        Default::default(),
        [(
            AssetSourcePath::new("image.png").unwrap(),
            FretAssetLink {
                product: image_reference,
                kind: NpakEntryKind::Image,
            },
        )]
        .into(),
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let image_bytes = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let source = RuntimeAssetSource::new(StagedPanel {
        document,
        bundle,
        image,
        image_bytes,
        resident: AtomicBool::new(false),
        document_reads: reads.clone(),
    });
    let mut app = app();
    app.set_asset_source(source).unwrap();
    let world = app.world_mut().unwrap();
    let asset = AssetProductRef::primary(document);
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<UiDocumentAsset>(asset)
        .unwrap();
    let entity = world
        .spawn(WorldUi3d::new(
            WorldUiSource::Document {
                asset,
                template: Some("Panel".into()),
            },
            Vec2::ONE,
            WorldUiResolution {
                width: 100,
                height: 50,
            },
        ))
        .id();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app
        .world()
        .resource::<AssetStates>()
        .state(handle.id())
        .is_some_and(|state| {
            state.load_state()
                == &LoadState::NotResident {
                    reference: image_reference,
                }
        })
    {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            Instant::now() < deadline,
            "the panel must defer on its image resource"
        );
        std::thread::yield_now();
    }
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().non_send::<Ui>().world_ui_id(entity).is_none());
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    let prefetch = app
        .world()
        .resource::<AssetServer>()
        .prefetch_product(image_reference, SegmentCancellation::default());
    nara_app::tasks::block_on(prefetch).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.world().non_send::<Ui>().world_ui_id(entity).is_none() {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            Instant::now() < deadline,
            "the panel must mount after prefetch"
        );
        std::thread::yield_now();
    }
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

#[test]
fn zero_resolution_hides_and_disables_a_panel_until_it_recovers() {
    let mut app = app();
    let (id, panel) = mount(&mut app);
    let entity = app.world_mut().unwrap().spawn(panel).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    let tree = ui.document(id).unwrap().tree().id();
    assert!(ui.surfaces.borrow()[&id].world.visible);
    #[cfg(feature = "wgpu")]
    assert!(ui.surfaces.borrow()[&id].world.interactive);

    app.world_mut()
        .unwrap()
        .get_mut::<WorldUi3d>(entity)
        .unwrap()
        .resolution
        .width = 0;
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert_eq!(ui.world_ui_id(entity), Some(id));
    assert!(!ui.surfaces.borrow()[&id].world.visible);
    #[cfg(feature = "wgpu")]
    assert!(!ui.surfaces.borrow()[&id].world.interactive);

    app.world_mut()
        .unwrap()
        .get_mut::<WorldUi3d>(entity)
        .unwrap()
        .resolution
        .width = 120;
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert_eq!(ui.world_ui_id(entity), Some(id));
    assert_eq!(ui.document(id).unwrap().tree().id(), tree);
    assert!(ui.surfaces.borrow()[&id].world.visible);
    #[cfg(feature = "wgpu")]
    assert!(ui.surfaces.borrow()[&id].world.interactive);
    assert!(
        matches!(ui.surface_mode(id), Some(UiSurfaceMode::WorldSpace3d { resolution, .. }) if resolution.width == 120)
    );
}

#[test]
fn invalid_affines_hide_panels_without_unmounting_and_recover() {
    use nara_scene::spatial::{DAffine3, SpatialAffineOverride};

    for billboard in [
        WorldUiBillboard::None,
        WorldUiBillboard::Spherical,
        WorldUiBillboard::CylindricalY,
    ] {
        let mut app = app();
        let (id, (mut panel, mount)) = mount(&mut app);
        panel.billboard = billboard;
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::IDENTITY).id();
        let entity = world
            .spawn((
                panel,
                mount,
                ChildOf(parent),
                Transform::from_rotation_z(std::f32::consts::FRAC_PI_4),
            ))
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let tree = app
            .world()
            .non_send::<Ui>()
            .document(id)
            .unwrap()
            .tree()
            .id();
        for invalid in [
            DAffine3::from_scale(Vec3::new(0.0, 1.0, 1.0).as_dvec3()),
            DAffine3::from_scale(Vec3::new(1.0, 0.0, 1.0).as_dvec3()),
            DAffine3::from_translation(Vec3::new(f32::NAN, 0.0, 0.0).as_dvec3()),
            DAffine3::from_scale(Vec3::new(1.0, 1.0, f32::INFINITY).as_dvec3()),
        ] {
            app.world_mut()
                .unwrap()
                .entity_mut(parent)
                .insert(SpatialAffineOverride(invalid));
            app.update_with_delta(Duration::ZERO).unwrap();
            let ui = app.world().non_send::<Ui>();
            assert_eq!(ui.world_ui_id(entity), Some(id));
            assert_eq!(ui.document(id).unwrap().tree().id(), tree);
            assert!(ui.surface_mode(id).unwrap().world_surface().is_none());
            assert!(!ui.surfaces.borrow()[&id].world.visible);
            #[cfg(feature = "wgpu")]
            assert!(!ui.surfaces.borrow()[&id].world.interactive);
            app.world_mut()
                .unwrap()
                .entity_mut(parent)
                .remove::<SpatialAffineOverride>();
            app.update_with_delta(Duration::ZERO).unwrap();
            let ui = app.world().non_send::<Ui>();
            assert_eq!(ui.world_ui_id(entity), Some(id));
            assert_eq!(ui.document(id).unwrap().tree().id(), tree);
            assert!(ui.surface_mode(id).unwrap().world_surface().is_some());
            assert!(ui.surfaces.borrow()[&id].world.visible);
            #[cfg(feature = "wgpu")]
            assert!(ui.surfaces.borrow()[&id].world.interactive);
        }
    }
}

#[test]
fn ecs_mount_follows_hierarchy_visibility_and_component_lifetime() {
    let mut app = app();
    let (id, panel) = mount(&mut app);
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((Transform::from_translation(Vec3::X), Visibility::Visible))
        .id();
    let entity = world.spawn((panel, ChildOf(parent))).id();
    assert!(world.get::<Transform>(entity).is_some());
    app.add_systems(
        CoreStage::Extract,
        (move |mut transforms: Query<&mut Transform>| {
            transforms.get_mut(entity).unwrap().translation = Vec3::Y;
        })
        .run_if(nara_ecs::bevy_ecs::schedule::common_conditions::run_once)
        .in_set(SpatialExtractSet::PrepareCamera),
    )
    .unwrap();

    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert_eq!(ui.world_ui_id(entity), Some(id));
    assert_eq!(
        ui.surface_mode(id),
        Some(UiSurfaceMode::WorldSpace3d {
            transform: Mat4::from_translation(Vec3::X + Vec3::Y),
            size_meters: Vec2::new(1.0, 0.5),
            resolution: Extent2d::new(100, 50).unwrap(),
            double_sided: false,
            depth_test: true,
        })
    );

    *app.world_mut()
        .unwrap()
        .get_mut::<Visibility>(parent)
        .unwrap() = Visibility::Hidden;
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<InheritedVisibility>(entity),
        Some(&InheritedVisibility::HIDDEN)
    );
    assert!(!world.non_send::<Ui>().surfaces.borrow()[&id].world.visible);

    let world = app.world_mut().unwrap();
    *world.get_mut::<Visibility>(parent).unwrap() = Visibility::Visible;
    world.get_mut::<WorldUi3d>(entity).unwrap().visible = false;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        !app.world().non_send::<Ui>().surfaces.borrow()[&id]
            .world
            .visible
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<WorldUi3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().non_send::<Ui>().document(id).is_none());

    let (id, panel) = mount(&mut app);
    app.world_mut().unwrap().entity_mut(entity).insert(panel);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    app.world_mut().unwrap().despawn(entity);
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.world_ui_id(entity).is_none());
    assert!(ui.document(id).is_none());
}

#[test]
fn discarded_code_first_panels_release_mounts_even_before_the_first_extract() {
    let mut app = app();
    let (discarded, short_lived) = mount(&mut app);
    let (replaced, original) = mount(&mut app);
    let (kept, replacement) = mount(&mut app);
    let world = app.world_mut().unwrap();
    let short_lived = world.spawn(short_lived).id();
    world.despawn(short_lived);
    let current = world.spawn(original).insert(replacement.clone()).id();
    let duplicate = world.spawn(replacement).id();
    world.despawn(duplicate);

    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(discarded).is_none());
    assert!(ui.document(replaced).is_none());
    assert_eq!(ui.world_ui_id(current), Some(kept));
    assert!(ui.document(kept).is_some());
}

#[test]
fn billboard_mounts_keep_the_authored_world_pose_during_extraction() {
    let mut app = app();
    let (id, mut panel) = mount(&mut app);
    panel.0.billboard = WorldUiBillboard::Spherical;
    let transform = Transform {
        translation: Vec3::X,
        scale: Vec3::new(2.0, 3.0, 1.0),
        ..Transform::IDENTITY
    };
    let world = app.world_mut().unwrap();
    let entity = world.spawn((panel, transform)).id();
    let eye = Vec3::new(4.0, 4.0, 3.0);
    let camera = world.spawn(Transform::from_translation(eye)).id();
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        ViewportRect::new(0, 0, 100, 100).unwrap(),
        ViewMapping3d::from_camera(Mat4::from_translation(eye), projection).unwrap(),
        1,
        None,
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    world.insert_resource(views);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let Some(UiSurfaceMode::WorldSpace3d {
        transform: mounted, ..
    }) = world.non_send::<Ui>().surface_mode(id)
    else {
        panic!("missing panel")
    };
    assert_eq!(world.get::<Transform>(entity), Some(&transform));
    assert_eq!(
        world.get::<GlobalTransform>(entity).unwrap().matrix(),
        transform.matrix()
    );
    assert_eq!(mounted, transform.matrix());
}

#[test]
fn temporarily_disabling_world_ui_entity_preserves_mounted_document() {
    use nara_ecs::bevy_ecs::entity_disabling::Disabled;

    let mut app = app();
    let (id, panel) = mount(&mut app);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, panel))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    assert!(app.world().non_send::<Ui>().document(id).is_some());

    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world().non_send::<Ui>().document(id).is_some(),
        "disabling an entity must not unmount its WorldUi3d document"
    );

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    assert!(app.world().non_send::<Ui>().document(id).is_some());
}

#[test]
fn steady_world_panels_skip_sync_and_invalidate_on_geometry_visibility_and_data() {
    let mut app = app();
    let (id, panel) = mount(&mut app);
    let entity = app.world_mut().unwrap().spawn(panel).id();
    let tick = |app: &mut App, expected| {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().non_send::<Ui>().world_mounts[&entity].sync_count,
            expected
        );
    };
    tick(&mut app, 1);
    tick(&mut app, 1);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(entity)
        .unwrap()
        .translation = Vec3::Z;
    tick(&mut app, 2);
    app.world_mut()
        .unwrap()
        .get_mut::<WorldUi3d>(entity)
        .unwrap()
        .size_meters = Vec2::splat(3.0);
    tick(&mut app, 3);
    assert!(
        matches!(app.world().non_send::<Ui>().surface_mode(id),Some(UiSurfaceMode::WorldSpace3d{size_meters,transform,..}) if size_meters==Vec2::splat(3.0) && transform==Mat4::from_translation(Vec3::Z))
    );
    app.world_mut()
        .unwrap()
        .get_mut::<WorldUi3d>(entity)
        .unwrap()
        .visible = false;
    tick(&mut app, 4);
    tick(&mut app, 4);
    {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(id).unwrap();
        let path = doc.data_mut().path("points");
        assert!(doc.data_mut().set(path, crate::UiValue::I64(42)));
    }
    tick(&mut app, 5);
    tick(&mut app, 5);
}

#[test]
fn world_mount_starts_disabled_and_recovers() {
    for disabled in [true, false] {
        let mut app = app();
        let (id, (mut panel, mount)) = mount(&mut app);
        if !disabled {
            panel.resolution.width = 0;
        }
        let mut entity = app.world_mut().unwrap().spawn((panel, mount));
        if disabled {
            entity.insert(Disabled);
        }
        let entity = entity.id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert_eq!(ui.world_ui_id(entity), Some(id));
        assert!(!ui.surfaces.borrow()[&id].world.visible);
        #[cfg(feature = "wgpu")]
        assert!(!ui.surfaces.borrow()[&id].world.interactive);
        let mut panel = app.world_mut().unwrap().entity_mut(entity);
        panel.remove::<Disabled>();
        panel.get_mut::<WorldUi3d>().unwrap().resolution.width = 100;
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert!(ui.surfaces.borrow()[&id].world.visible);
        #[cfg(feature = "wgpu")]
        assert!(ui.surfaces.borrow()[&id].world.interactive);
    }
}
