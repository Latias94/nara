#[cfg(all(
    not(target_family = "wasm"),
    any(feature = "headless", feature = "2d", feature = "3d")
))]
mod native {
    use nara::prelude::{App, DefaultPlugins, FixedTime};

    #[test]
    fn default_plugins_run_a_fixed_tick() {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        let outcome = app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(outcome.exit, None);
        assert_eq!(app.world().resource::<FixedTime>().tick(), 1);
    }

    #[cfg(all(feature = "headless", feature = "physics-2d"))]
    #[test]
    fn headless_2d_physics_steps_a_dynamic_body() {
        use nara::prelude::{Collider2d, PhysicsWorld2d, RigidBody2d, Transform2d};

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        let body = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform2d::default(),
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

        let world = app.world();
        let pose = world.resource::<PhysicsWorld2d>().body_pose(body).unwrap();
        assert!(pose.translation.y < 0.0);
        assert_eq!(
            world.get::<Transform2d>(body).unwrap().translation,
            pose.translation
        );
    }

    #[cfg(not(all(feature = "desktop-winit", feature = "render-wgpu")))]
    #[test]
    fn default_plugins_new_requires_window_and_render_features() {
        let mut app = App::new();
        let error = app
            .add_plugins(DefaultPlugins::new("Runtime profile"))
            .err()
            .expect("opening a window requires the window and render features")
            .to_string();
        assert!(
            error.contains("desktop-winit") && error.contains("DefaultPlugins::headless()"),
            "unexpected error: {error}"
        );
    }

    #[cfg(any(feature = "full-2d", feature = "full-3d"))]
    #[test]
    fn full_profile_exposes_portable_save_storage() {
        use nara::{
            prelude::Schema,
            save::{MemorySaveBackend, SaveOperationId, SavePersistence, SaveSlotKey, SaveStore},
        };

        #[derive(Schema)]
        #[schema(id = "runtime-profile.Checkpoint", version = 1)]
        struct Checkpoint {
            count: u16,
        }

        let store = SaveStore::with_backend(MemorySaveBackend::default());
        let key = SaveSlotKey::new("runtime-profile").unwrap();
        nara::tasks::block_on(async {
            let baseline = store.load_async::<Checkpoint>(&key).await.unwrap();
            assert_eq!(
                baseline.capabilities.cross_session_persistence,
                SavePersistence::Ephemeral
            );
            let receipt = store
                .commit_async(
                    &key,
                    baseline.revision,
                    SaveOperationId(1),
                    &Checkpoint { count: 5 },
                )
                .await
                .unwrap();
            let loaded = store.load_async::<Checkpoint>(&key).await.unwrap();
            assert_eq!(loaded.revision, Some(receipt.revision));
            assert_eq!(loaded.value.unwrap().count, 5);
            assert_eq!(
                store
                    .inspect_operation_async(&key, receipt.operation_id)
                    .await
                    .unwrap(),
                Some(receipt)
            );
        });
    }

    #[cfg(feature = "3d")]
    #[test]
    fn default_3d_plugins_switch_a_cooked_scene_synchronously() {
        use nara::{
            asset::{
                AssetAppExt, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
                source::{MemoryAssetSource, asset_id_path},
            },
            core::EntityUuid,
            scene::{SceneLoadState, SceneManager, switch_scene_sync},
        };

        let scene = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let entity: EntityUuid = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
        let mut bytes = b"NSCN\x01\0\0\0".to_vec();
        bytes.extend(1_u32.to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(entity.as_uuid().into_bytes());
        bytes.extend((-1_i32).to_le_bytes());
        bytes.extend([0; 8]);
        let mut source = MemoryAssetSource::new();
        source.insert(&asset_id_path(scene), bytes).unwrap();

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            source,
            [(scene, NpakEntryKind::Scene)],
        ))
        .unwrap();
        let instance = switch_scene_sync(app.world_mut().unwrap(), scene).unwrap();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

        let manager = app.world().resource::<SceneManager>();
        assert_eq!(manager.state(instance), Some(&SceneLoadState::Ready));
        assert!(manager.entities(instance).unwrap().contains_key(&entity));
    }

    #[cfg(feature = "full-3d")]
    mod bridges {
        use super::*;
        use nara::{
            app::{Plugin, PluginGroup},
            audio::{AUDIO_PLUGIN_ID, AudioPlugin},
            gameplay3d::{AudioOcclusion3dPlugin, Ragdoll3dPlugin},
            physics3d::{PHYSICS_3D_PLUGIN_ID, Physics3dPlugin},
            scene::{SCENE_PLUGIN_ID, WorldPartitionGrid, WorldPartitionPlugin},
        };

        #[test]
        fn desktop_defaults_can_disable_world_partition_by_type() {
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new("No partition")
                    .without_gamepad()
                    .disable::<WorldPartitionPlugin>()
                    .set(AudioPlugin::mock()),
            )
            .unwrap();

            assert!(!app.has_plugin(WorldPartitionPlugin::declaration().id));
            assert!(!app.world().contains_resource::<WorldPartitionGrid>());
            assert!(app.has_plugin(SCENE_PLUGIN_ID));
            app.update_with_delta(std::time::Duration::ZERO).unwrap();
        }

        #[test]
        fn default_bridges_skip_missing_audio_or_physics() {
            let mut no_audio = App::new();
            no_audio
                .add_plugins(DefaultPlugins::headless().build().disable::<AudioPlugin>())
                .unwrap();
            assert!(!no_audio.has_plugin(AudioOcclusion3dPlugin::declaration().id));
            assert!(no_audio.has_plugin(Ragdoll3dPlugin::declaration().id));
            assert!(no_audio.has_plugin(PHYSICS_3D_PLUGIN_ID));
            no_audio.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

            let mut no_physics = App::new();
            no_physics
                .add_plugins(
                    DefaultPlugins::headless()
                        .build()
                        .disable::<Physics3dPlugin>(),
                )
                .unwrap();
            assert!(!no_physics.has_plugin(AudioOcclusion3dPlugin::declaration().id));
            assert!(!no_physics.has_plugin(Ragdoll3dPlugin::declaration().id));
            assert!(no_physics.has_plugin(AUDIO_PLUGIN_ID));
            no_physics.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }

        #[test]
        fn default_plugins_can_disable_cooked_navigation() {
            use nara::nav::{Nav3dPlugin, TiledNavMesh3dPlugin};

            let mut app = App::new();
            app.add_plugins(DefaultPlugins::headless().disable::<Nav3dPlugin>())
                .unwrap();
            assert!(!app.has_plugin(Nav3dPlugin::declaration().id));
            assert!(app.has_plugin(TiledNavMesh3dPlugin::declaration().id));
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }

        #[test]
        fn active_bridges_build_after_their_prerequisites() {
            use nara::gameplay3d::RagdollBodies3d;

            let mut app = App::new();
            app.add_plugins(DefaultPlugins::headless()).unwrap();

            assert!(app.world().contains_resource::<WorldPartitionGrid>());
            assert!(app.world().contains_resource::<RagdollBodies3d>());
            let installed: Vec<_> = app.installed_plugins().collect();
            for standalone in [
                WorldPartitionPlugin::declaration(),
                Ragdoll3dPlugin::declaration(),
                AudioOcclusion3dPlugin::declaration(),
            ] {
                let index = installed
                    .iter()
                    .position(|p| p.id == standalone.id)
                    .unwrap();
                assert_eq!(
                    installed[index].optional_requires_all,
                    standalone.requires_plugins
                );
                assert_eq!(installed[index].after_plugins, standalone.requires_plugins);
                for required in installed[index].optional_requires_all {
                    assert!(installed[..index].iter().any(|p| p.id == *required));
                }
            }
        }
    }

    #[cfg(all(
        feature = "headless",
        feature = "physics-3d",
        feature = "gameplay-3d",
        feature = "world-3d-sim",
        not(feature = "render-wgpu")
    ))]
    #[test]
    fn headless_3d_simulation_profile_steps_world_physics_and_gameplay_without_gpu() {
        use nara::{
            app::Plugin,
            gameplay3d::{AnimationRetargetPlugin, PosePostProcessPlugin, Ragdoll3dPlugin},
            physics3d::{Collider3d, Physics3dPlugin, RigidBody3d},
            scene::spatial::Transform3d,
            world3d::{Water3d, WaterFloater3d, World3dSimulationPlugin},
        };

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        assert!(app.has_plugin(Physics3dPlugin::declaration().id));
        assert!(app.has_plugin(World3dSimulationPlugin::declaration().id));
        assert!(app.has_plugin(PosePostProcessPlugin::declaration().id));
        assert!(app.has_plugin(AnimationRetargetPlugin::declaration().id));
        assert!(app.has_plugin(Ragdoll3dPlugin::declaration().id));

        let world = app.world_mut().unwrap();
        world.spawn((Transform3d::IDENTITY, Water3d::default()));
        let buoy = world
            .spawn((
                Transform3d::from_xyz(0.0, -0.5, 0.0),
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                WaterFloater3d::default(),
            ))
            .id();
        for _ in 0..10 {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let pos = app.world().get::<Transform3d>(buoy).unwrap().translation;
        assert!(pos.is_finite());
        assert!(pos.y > -0.5, "buoyancy should lift submerged body: {pos:?}");
    }
}

#[cfg(all(
    target_arch = "wasm32",
    target_os = "unknown",
    any(feature = "full-2d", feature = "full-3d")
))]
const _: fn(
    nara::core::DocumentId,
    &str,
) -> Result<nara::prelude::IndexedDbSaveBackend, nara::save::SaveError> =
    nara::save::IndexedDbSaveBackend::new;

#[cfg(all(
    target_arch = "wasm32",
    target_os = "unknown",
    any(feature = "full-2d", feature = "full-3d")
))]
const _: () = {
    use nara::{
        prelude::App,
        save::{ResilientWebSaveBackend, WebSaveStatus, install_web_save_backend},
    };

    async fn install(
        mut app: App,
        project: nara::core::DocumentId,
    ) -> Result<App, nara::save::WebSaveInstallError> {
        let status: WebSaveStatus = install_web_save_backend(&mut app, project, "campaign").await?;
        assert_eq!(
            app.world().resource::<ResilientWebSaveBackend>().kind(),
            status.kind()
        );
        assert_eq!(
            app.world().resource::<WebSaveStatus>().kind(),
            status.kind()
        );
        Ok(app)
    }
    let _ = install;
};
