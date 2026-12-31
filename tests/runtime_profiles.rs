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

    #[cfg(feature = "gridmap-3d")]
    #[test]
    fn gridmap_adapters_follow_active_subsystems() {
        use nara_app::PluginId;
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        assert!(app.has_plugin(nara_gridmap_3d::GRIDMAP_3D_PLUGIN_ID));
        for (name, active) in [
            ("nara.gridmap3d.render", true),
            ("nara.gridmap3d.physics", cfg!(feature = "physics-3d")),
            ("nara.gridmap3d.nav", cfg!(feature = "nav-3d")),
        ] {
            assert_eq!(app.has_plugin(PluginId::new(name)), active, "{name}");
        }
    }

    #[cfg(all(feature = "headless", feature = "physics-2d"))]
    #[test]
    fn headless_2d_physics_steps_a_dynamic_body() {
        use nara::prelude::{Collider2d, PhysicsWorld2d, RigidBody2d, Transform};

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        let body = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::default(),
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

        let world = app.world();
        let pose = world.resource::<PhysicsWorld2d>().body_pose(body).unwrap();
        assert!(pose.translation.y < 0.0);
        assert_eq!(world.get::<Transform>(body).unwrap().xy(), pose.translation);
    }

    #[cfg(not(feature = "render-wgpu"))]
    #[test]
    fn default_plugins_offscreen_requires_render_wgpu_feature() {
        let mut app = App::new();
        let error = app
            .add_plugins(DefaultPlugins::offscreen())
            .err()
            .expect("offscreen rendering requires render-wgpu")
            .to_string();
        assert!(
            error.contains("render-wgpu") && error.contains("DefaultPlugins::headless()"),
            "unexpected error: {error}"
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

    #[cfg(all(
        feature = "world-3d-sim",
        feature = "scene-cook",
        not(any(
            feature = "runtime-2d",
            feature = "render-3d",
            feature = "presentation-ui"
        ))
    ))]
    #[test]
    fn strict_headless_terrain_scenes_load_without_an_image_loader() {
        use nara::{
            asset::{
                AssetAppExt, AssetProductRef, AssetServer, NpakEntryKind, RuntimeAssetMode,
                RuntimeAssetSource,
                image::ImageAsset,
                source::{MemoryAssetSource, asset_id_path},
            },
            core::Vec2,
            reflect::{ComponentSchemaCatalog, Schema},
            scene::{
                SceneLoadState, SceneManager,
                authoring::{SceneDocument, SceneEntity},
                cook::cook_flattened_scene,
                switch_scene_sync,
            },
            world3d::{Heightfield3dAsset, Terrain3d, Terrain3dSource},
        };

        let scene = "0193a100-1111-7000-8000-000000000003".parse().unwrap();
        let heightfield = "0193a100-1111-7000-8000-000000000004".parse().unwrap();
        let image = "0193a100-1111-7000-8000-000000000005".parse().unwrap();
        let entity = "0193a100-1111-7000-8000-000000000006".parse().unwrap();
        let mut document =
            SceneDocument::new("0193a100-1111-7000-8000-000000000007".parse().unwrap());
        let mut row = SceneEntity::new(entity, "Textured terrain");
        let mut terrain = Terrain3dSource {
            heightfield: Some(AssetProductRef::primary(heightfield)),
            ..Default::default()
        };
        terrain.settings.layers[0].albedo_texture = Some(AssetProductRef::primary(image).into());
        row.set(&terrain).unwrap();
        document.entities.push(row);
        let schemas =
            ComponentSchemaCatalog::from_components([Terrain3dSource::type_schema().unwrap()])
                .unwrap();
        let cooked = cook_flattened_scene(&document, &schemas).unwrap();
        assert!(
            cooked
                .asset_dependencies
                .contains(&AssetProductRef::primary(image))
        );
        let mut source = MemoryAssetSource::new();
        source.insert(&asset_id_path(scene), cooked.bytes).unwrap();
        source
            .insert(
                &asset_id_path(heightfield),
                Heightfield3dAsset::flat(2, 2, Vec2::ONE, 2.0)
                    .unwrap()
                    .encode_cooked()
                    .unwrap(),
            )
            .unwrap();
        source.insert(&asset_id_path(image), Vec::new()).unwrap();
        let source = RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            source,
            [
                (scene, NpakEntryKind::Scene),
                (heightfield, NpakEntryKind::Heightfield),
                (image, NpakEntryKind::Image),
            ],
        );

        for asynchronous in [false, true] {
            let mut app = App::new();
            app.add_plugins(DefaultPlugins::headless()).unwrap();
            assert!(
                !app.world()
                    .resource::<AssetServer>()
                    .loader_registry()
                    .contains::<ImageAsset>()
            );
            app.set_asset_source(source.clone()).unwrap();
            let world = app.world_mut().unwrap();
            let instance = if asynchronous {
                let instance = world.resource_mut::<SceneManager>().switch_scene(scene);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
                    let manager = app.world().resource::<SceneManager>();
                    match manager.state(instance) {
                        Some(SceneLoadState::Ready) => break,
                        Some(SceneLoadState::Failed(error)) => panic!("{error}"),
                        _ => assert!(
                            std::time::Instant::now() < deadline,
                            "terrain load timed out"
                        ),
                    }
                    std::thread::yield_now();
                }
                instance
            } else {
                switch_scene_sync(world, scene).unwrap()
            };
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app.world();
            let manager = world.resource::<SceneManager>();
            let entity = manager.entities(instance).unwrap()[&entity];
            let terrain = world.get::<Terrain3d>(entity).unwrap();
            assert_eq!(terrain.heightfield.sample_height(0.0, 0.0), Some(2.0));
        }
    }

    #[cfg(feature = "world-3d")]
    #[test]
    fn world_3d_defaults_expose_both_plugins_and_allow_disabling_rendering() {
        use nara::world3d::{
            WORLD_3D_RENDER_PLUGIN_ID, WORLD_3D_SIMULATION_PLUGIN_ID, WaterPlanarReflections,
            World3dRenderPlugin, WorldInteractorState3d,
        };

        let mut headless = App::new();
        headless.add_plugins(DefaultPlugins::headless()).unwrap();
        assert!(headless.has_plugin(WORLD_3D_SIMULATION_PLUGIN_ID));
        assert!(
            !headless.has_plugin(WORLD_3D_RENDER_PLUGIN_ID),
            "DefaultPlugins::headless() must not install GPU render plugins"
        );
        assert!(
            headless
                .world()
                .contains_resource::<WorldInteractorState3d>()
        );
        assert!(
            !headless
                .world()
                .contains_resource::<WaterPlanarReflections>()
        );
        headless.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen()).unwrap();
        let installed: Vec<_> = app.installed_plugins().map(|plugin| plugin.id).collect();
        let simulation = installed
            .iter()
            .position(|&id| id == WORLD_3D_SIMULATION_PLUGIN_ID)
            .unwrap();
        let render = installed
            .iter()
            .position(|&id| id == WORLD_3D_RENDER_PLUGIN_ID)
            .unwrap();
        assert!(simulation < render);

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen().disable::<World3dRenderPlugin>())
            .unwrap();
        assert!(app.has_plugin(WORLD_3D_SIMULATION_PLUGIN_ID));
        assert!(!app.has_plugin(WORLD_3D_RENDER_PLUGIN_ID));
        assert!(app.world().contains_resource::<WorldInteractorState3d>());
        assert!(!app.world().contains_resource::<WaterPlanarReflections>());
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }

    #[cfg(feature = "render-3d")]
    #[test]
    fn default_plugins_registers_stock_post_process_before_3d_passes() {
        use nara::{
            post_process::{COLOR_GRADING_PASS, FXAA_PASS},
            prelude::{App, CustomPostProcess, DefaultPlugins, PostProcessStage},
            render_wgpu::RenderPassRegistry,
            render3d::SELECTION_OUTLINE_3D_PASS_ID,
        };

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen()).unwrap();
        let ids: Vec<_> = app
            .world()
            .non_send::<RenderPassRegistry>()
            .post_processes()
            .map(|(_, id, _, _, _)| id)
            .collect();
        let expected_prefix = [
            COLOR_GRADING_PASS,
            FXAA_PASS,
            CustomPostProcess::pass_id(PostProcessStage::BeforeTransparent),
            CustomPostProcess::pass_id(PostProcessStage::AfterView),
            CustomPostProcess::pass_id(PostProcessStage::BeforeToneMapping),
            CustomPostProcess::pass_id(PostProcessStage::AfterBloom),
            CustomPostProcess::pass_id(PostProcessStage::AfterToneMapping),
            SELECTION_OUTLINE_3D_PASS_ID,
        ];
        assert!(
            ids.starts_with(&expected_prefix),
            "expected stock post-process passes before 3D passes, got {ids:?}"
        );
    }

    #[cfg(feature = "animation-3d")]
    #[test]
    fn gameplay_facade_exposes_the_fixed_animation_clock() {
        use nara::{animation, animation::AnimationRetargetClock, prelude::SimClock};

        let clock = AnimationRetargetClock(animation::SimClock::Fixed);
        assert_eq!(clock.0, SimClock::Fixed);
    }

    #[cfg(feature = "supervised-play")]
    #[test]
    fn supervised_play_hooks_can_use_the_facade_frame_types() {
        use nara::winit::{
            WinitSession,
            supervised::{DevChannelFrame, DevChannelSender, DevFrameKind, SupervisedPlayHooks},
        };

        struct Hooks;

        impl SupervisedPlayHooks for Hooks {
            fn on_channel_frame(
                &mut self,
                _: &mut WinitSession,
                frame: DevChannelFrame,
                _: &DevChannelSender,
            ) -> Result<bool, Box<dyn std::error::Error>> {
                Ok(matches!(frame.kind, DevFrameKind::Event))
            }
        }

        let _: &dyn SupervisedPlayHooks = &Hooks;
    }

    #[cfg(feature = "full-3d")]
    mod bridges {
        use super::*;
        use nara::{
            app::{Plugin, PluginGroup},
            audio::AudioOcclusion3dPlugin,
            audio::{AUDIO_PLUGIN_ID, AudioPlugin},
            physics3d::ragdoll::Ragdoll3dPlugin,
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
        fn disabling_physics_leaves_terrain_colliders_and_step_forces_untouched() {
            use nara::{
                core::{Vec2, Vec3},
                physics3d::{Collider3d, RigidBody3d, StepForce3d},
                scene::spatial::Transform,
                world3d::{
                    Heightfield3dAsset, Terrain3d, TerrainCollider3d, Water3d, WaterFloater3d,
                },
            };
            let mut app = App::new();
            app.add_plugins(DefaultPlugins::headless().disable::<Physics3dPlugin>())
                .unwrap();
            let world = app.world_mut().unwrap();
            let terrain = world
                .spawn((
                    Terrain3d::new(Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.0).unwrap()),
                    TerrainCollider3d,
                ))
                .id();
            world.spawn((Transform::IDENTITY, Water3d::default()));
            let initial = StepForce3d {
                force: Vec3::X,
                torque: Vec3::Z,
            };
            let floater = world
                .spawn((
                    Transform::from_xyz(0.0, -0.5, 0.0),
                    RigidBody3d::Dynamic,
                    WaterFloater3d::default(),
                    initial,
                ))
                .id();
            for _ in 0..3 {
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            }
            assert!(app.world().get::<Collider3d>(terrain).is_none());
            assert_eq!(app.world().get::<StepForce3d>(floater), Some(&initial));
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
            use nara::physics3d::ragdoll::RagdollBodies3d;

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
        feature = "ragdoll",
        feature = "world-3d-sim",
        not(feature = "render-wgpu")
    ))]
    #[test]
    fn headless_3d_simulation_profile_steps_world_physics_and_gameplay_without_gpu() {
        use nara::{
            animation::{AnimationRetargetPlugin, PosePostProcessPlugin},
            app::Plugin,
            physics3d::ragdoll::Ragdoll3dPlugin,
            physics3d::{Collider3d, Physics3dPlugin, RigidBody3d},
            scene::spatial::Transform,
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
        world.spawn((Transform::IDENTITY, Water3d::default()));
        let buoy = world
            .spawn((
                Transform::from_xyz(0.0, -0.5, 0.0),
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                WaterFloater3d::default(),
            ))
            .id();
        for _ in 0..10 {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let pos = app.world().get::<Transform>(buoy).unwrap().translation;
        assert!(pos.is_finite());
        assert!(pos.y > -0.5, "buoyancy should lift submerged body: {pos:?}");
    }

    #[cfg(feature = "full-3d")]
    #[test]
    fn deterministic_rollback_profile_omits_ragdoll_and_enables_deterministic_nav_bakes() {
        use nara::{
            app::Plugin,
            nav::{TiledNavMesh3dPlugin, TiledNavMeshBakeSettings},
            physics3d::ragdoll::Ragdoll3dPlugin,
        };

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless().with_deterministic_rollback())
            .unwrap();
        assert!(!app.has_plugin(Ragdoll3dPlugin::declaration().id));
        assert!(app.has_plugin(TiledNavMesh3dPlugin::declaration().id));
        assert!(
            app.world()
                .resource::<TiledNavMeshBakeSettings>()
                .deterministic
        );
        #[cfg(feature = "net-rollback")]
        {
            use nara::{
                input::InputPlugin,
                nav::Nav3dPlugin,
                net::{
                    prelude::{NaraSimulation, QuantizedInputFrame, RollbackWorldRunner},
                    reelback_core::{BeforeFrame, RollbackBackend},
                },
                physics3d::Physics3dPlugin,
            };
            let runner = RollbackWorldRunner::new(app).unwrap();
            let audit = runner.coverage_audit();
            for id in [
                InputPlugin::declaration().id,
                Physics3dPlugin::declaration().id,
                Nav3dPlugin::declaration().id,
                TiledNavMesh3dPlugin::declaration().id,
            ] {
                assert!(runner.app().has_plugin(id));
                assert!(
                    !audit.uncovered_checkpointable_plugins.contains(&id),
                    "{audit:?}"
                );
            }
            let mut simulation = NaraSimulation::<QuantizedInputFrame>::new(runner).unwrap();
            let mut slot = None;
            simulation.capture(&mut slot).unwrap();
            simulation
                .step_standalone(BeforeFrame(0), &[QuantizedInputFrame::default()])
                .unwrap();
            assert_eq!(simulation.tick().unwrap(), BeforeFrame(1));
            simulation.restore(slot.as_ref().unwrap()).unwrap();
            simulation.recycle_slot(&mut slot);
            assert_eq!(simulation.tick().unwrap(), BeforeFrame(0));
            assert!(
                simulation
                    .runner()
                    .app()
                    .world()
                    .resource::<TiledNavMeshBakeSettings>()
                    .deterministic
            );
        }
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
