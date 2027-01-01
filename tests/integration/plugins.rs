#[cfg(all(
    feature = "desktop-winit",
    feature = "render-wgpu",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[test]
fn configured_window_is_installed_and_can_be_replaced_in_place() {
    use nara::{
        DefaultPlugins,
        app::App,
        window::{Window, WindowPlugin, WindowResolution},
    };

    let window = Window::new("Configured", WindowResolution::new(800, 600)).with_resizable(false);
    let plugins = DefaultPlugins::headless().with_window(window.clone());
    let mut app = App::new();
    app.add_plugins(plugins.clone()).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(world.query::<&Window>().single(world).unwrap(), &window);

    let replacement = Window::new("Replacement", WindowResolution::new(1024, 768));
    let mut app = App::new();
    app.add_plugins(plugins.set(WindowPlugin {
        primary_window: Some(replacement.clone()),
    }))
    .unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.query::<&Window>().single(world).unwrap(),
        &replacement
    );
}

#[cfg(all(
    feature = "supervised-play",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[test]
fn live_bridge_is_a_typed_plugin_with_the_window_endpoint() {
    use nara::{
        LiveBridgePlugin,
        app::{App, PluginGroupBuilder, PluginId},
        window::winit::supervised::LiveBridgePlugin as Endpoint,
    };

    assert_eq!(std::mem::size_of::<LiveBridgePlugin>(), 0);
    let mut app = App::new();
    app.add_plugins(
        PluginGroupBuilder::new()
            .add(LiveBridgePlugin)
            .disable::<LiveBridgePlugin>(),
    )
    .unwrap();
    assert!(!app.world().contains_resource::<Endpoint>());
    app.add_plugins(LiveBridgePlugin).unwrap();
    assert!(app.has_plugin(PluginId::new("nara.live-bridge")));
    assert!(app.world().contains_resource::<Endpoint>());
}

#[cfg(all(feature = "scene-3d", feature = "runtime-ui", feature = "scene-cooked"))]
#[test]
fn minimal_plugins_registers_world_ui_3d_without_render_3d() {
    use nara::{prelude::*, reflect::Schema};

    let mut app = App::new();
    app.add_plugins(MinimalPlugins).unwrap();
    app.update().unwrap();
    let schema = WorldUi3d::type_schema().unwrap();
    let registry = nara::reflect::component_registry(app.world()).unwrap();
    assert!(
        registry.get(WorldUi3d::COMPONENT_ID).is_some(),
        "MinimalPlugins must register WorldUi3d schema when scene-3d and runtime-ui are enabled"
    );
    let scene_registry = app.world().resource::<SceneRegistry>();
    assert!(
        scene_registry.schema_properties(schema.id()).is_some(),
        "SceneRegistry must register WorldUi3d codec when scene-3d, runtime-ui, and scene-cooked are enabled"
    );
}

#[cfg(feature = "scene-cooked")]
#[test]
fn minimal_plugins_can_disable_scene_plugin() {
    use nara::{
        MinimalPlugins,
        app::{App, PluginGroup},
        scene::{SCENE_PLUGIN_ID, ScenePlugin},
    };

    let mut app = App::new();
    app.add_plugins(MinimalPlugins.build().disable::<ScenePlugin>())
        .unwrap();
    assert!(!app.has_plugin(SCENE_PLUGIN_ID));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
}

#[cfg(feature = "audio")]
#[test]
fn default_audio_can_be_disabled_by_type_or_id() {
    use nara::{
        DefaultPlugins,
        app::{App, PluginGroup},
        audio::AudioPlugin,
    };

    for defaults in [DefaultPlugins::headless(), DefaultPlugins::new("Audio")] {
        let by_type = defaults.clone().build().disable::<AudioPlugin>();
        let by_id = defaults.build().disable_id(AudioPlugin::id());
        for group in [by_type, by_id] {
            let mut app = App::new();
            app.add_plugins(group).unwrap();
            assert!(!app.has_plugin(AudioPlugin::id()));
            app.add_plugin(AudioPlugin::mock()).unwrap();
            assert!(app.has_plugin(AudioPlugin::id()));
        }
    }
}

#[cfg(feature = "full-3d")]
mod audio_occlusion_tests {
    use nara::{
        DefaultPlugins,
        app::{AddPluginsError, App, FixedTime, PluginGroup, PluginGroupBuilder, PluginPlanError},
        audio::{AUDIO_OCCLUSION_3D_PLUGIN_ID, AudioOcclusion3dPlugin},
        audio::{AudioOcclusion3d, AudioPlugin, SpatialAudio3d},
        physics3d::Physics3dPlugin,
        scene::spatial::SpatialPlugin,
    };

    fn occlusion_after_step(app: &mut App) -> f32 {
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                SpatialAudio3d::default(),
                AudioOcclusion3d {
                    smoothing_speed: 0.0,
                    occlusion_factor: 1.0,
                    ..Default::default()
                },
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        app.world()
            .get::<AudioOcclusion3d>(entity)
            .unwrap()
            .occlusion_factor
    }

    fn assert_audio_disabled(plugins: PluginGroupBuilder) {
        let mut app = App::new();
        app.add_plugins(plugins).unwrap();
        assert!(!app.has_plugin(AudioPlugin::id()));
        assert!(!app.has_plugin(AUDIO_OCCLUSION_3D_PLUGIN_ID));
        assert_eq!(occlusion_after_step(&mut app), 1.0);
    }

    #[test]
    fn full_3d_can_disable_audio_by_type() {
        for defaults in [
            DefaultPlugins::headless(),
            DefaultPlugins::new("No audio").without_gamepad(),
        ] {
            assert_audio_disabled(defaults.build().disable::<AudioPlugin>());
        }
    }

    #[test]
    fn full_3d_can_disable_audio_by_id() {
        for defaults in [
            DefaultPlugins::headless(),
            DefaultPlugins::new("No audio").without_gamepad(),
        ] {
            assert_audio_disabled(defaults.build().disable_id(AudioPlugin::id()));
        }
    }

    #[test]
    fn default_occlusion_runs_with_audio_and_can_be_disabled_by_id() {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        assert!(app.has_plugin(AUDIO_OCCLUSION_3D_PLUGIN_ID));
        assert_eq!(occlusion_after_step(&mut app), 0.0);

        let mut app = App::new();
        app.add_plugins(
            DefaultPlugins::headless()
                .build()
                .disable_id(AUDIO_OCCLUSION_3D_PLUGIN_ID),
        )
        .unwrap();
        assert!(app.has_plugin(AudioPlugin::id()));
        assert!(!app.has_plugin(AUDIO_OCCLUSION_3D_PLUGIN_ID));
        assert_eq!(occlusion_after_step(&mut app), 1.0);
    }

    #[test]
    fn skipped_default_occlusion_can_be_installed_with_audio_in_a_later_batch() {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless().build().disable::<AudioPlugin>())
            .unwrap();
        assert!(!app.has_plugin(AUDIO_OCCLUSION_3D_PLUGIN_ID));
        app.add_plugins((AudioOcclusion3dPlugin, AudioPlugin::mock()))
            .unwrap();
        assert_eq!(occlusion_after_step(&mut app), 0.0);
    }

    #[test]
    fn full_3d_can_disable_physics_without_activating_its_default_bridges() {
        let mut app = App::new();
        app.add_plugins(
            DefaultPlugins::headless()
                .build()
                .disable::<Physics3dPlugin>(),
        )
        .unwrap();
        assert!(app.has_plugin(AudioPlugin::id()));
        assert_eq!(occlusion_after_step(&mut app), 1.0);
        assert!(
            !app.world()
                .contains_resource::<nara::physics3d::PhysicsWorld3d>()
        );
    }

    #[test]
    fn standalone_occlusion_requires_audio() {
        let mut app = App::new();
        assert_eq!(
            app.add_plugins((SpatialPlugin, Physics3dPlugin, AudioOcclusion3dPlugin))
                .err(),
            Some(AddPluginsError::Plan(PluginPlanError::MissingPlugin {
                plugin: AUDIO_OCCLUSION_3D_PLUGIN_ID,
                required: AudioPlugin::id(),
            }))
        );
    }

    #[test]
    fn full_3d_can_disable_scene_plugin_without_failing_world_partition() {
        use nara::{
            app::Plugin,
            scene::{SCENE_PLUGIN_ID, ScenePlugin, WorldPartitionGrid, WorldPartitionPlugin},
        };

        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless().build().disable::<ScenePlugin>())
            .unwrap();
        assert!(!app.has_plugin(SCENE_PLUGIN_ID));
        assert!(!app.has_plugin(WorldPartitionPlugin::declaration().id));
        assert!(!app.world().contains_resource::<WorldPartitionGrid>());
        app.update_with_delta(std::time::Duration::ZERO).unwrap();

        let mut standalone = App::new();
        assert!(matches!(
            standalone
                .add_plugins((SpatialPlugin, WorldPartitionPlugin))
                .err(),
            Some(AddPluginsError::Plan(PluginPlanError::MissingPlugin {
                required,
                ..
            })) if required == SCENE_PLUGIN_ID
        ));
    }
}

#[cfg(all(
    feature = "desktop-winit",
    feature = "render-wgpu",
    feature = "presentation-ui",
    not(target_family = "wasm")
))]
#[test]
fn desktop_plugins_can_disable_the_builtin_ui() {
    use nara::{
        DefaultPlugins,
        app::{App, PluginGroup},
        render_core::gpu::RenderPassRegistry,
        ui::{SCREEN_UI_PASS, UI_PLUGIN_ID, UiPlugin},
        window::WINDOW_PLUGIN_ID,
    };

    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("No HUD").build().disable::<UiPlugin>())
        .unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(!app.has_plugin(UI_PLUGIN_ID));
    assert!(
        app.world()
            .get_non_send::<RenderPassRegistry>()
            .is_none_or(|passes| passes.overlay_ids().all(|id| id != SCREEN_UI_PASS))
    );
    assert!(app.has_plugin(WINDOW_PLUGIN_ID));
}

#[cfg(all(
    feature = "desktop-winit",
    feature = "render-wgpu",
    feature = "gamepad",
    any(windows, target_os = "linux", target_os = "macos")
))]
mod gamepad_tests {
    use nara::{
        DefaultPlugins,
        app::{App, PluginGroup},
        input::{GAMEPAD_PLUGIN_ID, GamepadPlugin},
    };

    #[test]
    fn desktop_gamepad_selection_respects_platform_and_opt_in() {
        let desktop = || DefaultPlugins::new("Gamepad");
        for (plugins, expected) in [
            (
                desktop(),
                cfg!(all(feature = "gamepad", not(target_os = "linux"))),
            ),
            (desktop().with_process_owned_gamepad(false), true),
            (desktop().with_process_owned_gamepad(true), true),
            (
                desktop().with_process_owned_gamepad(true).without_gamepad(),
                false,
            ),
            (
                DefaultPlugins::headless().with_process_owned_gamepad(true),
                false,
            ),
        ] {
            let mut app = App::new();
            app.add_plugins(plugins).unwrap();
            assert_eq!(app.has_plugin(GAMEPAD_PLUGIN_ID), expected);
        }
    }

    #[test]
    fn process_owned_gamepad_can_be_disabled_by_type_or_id() {
        let group = || {
            DefaultPlugins::new("Gamepad")
                .with_process_owned_gamepad(true)
                .build()
        };
        for plugins in [
            group().disable::<GamepadPlugin>(),
            group().disable_id(GAMEPAD_PLUGIN_ID),
        ] {
            let mut app = App::new();
            app.add_plugins(plugins).unwrap();
            assert!(!app.has_plugin(GAMEPAD_PLUGIN_ID));
        }
    }
}

#[cfg(all(
    feature = "debug-draw",
    feature = "net-rollback",
    not(feature = "scene-cooked")
))]
#[test]
fn offscreen_debug_geometry_accepts_strict_rollback() {
    use nara::{
        app::{App, PluginGroup, PluginId},
        net::{
            input::QuantizedInputFrame,
            reelback_core::{BeforeFrame, RollbackBackend},
            rollback::{NaraSimulation, RollbackAdmissionPolicy, RollbackWorldRunner},
        },
    };
    let mut app = App::new();
    app.add_plugins(
        nara::DefaultPlugins::offscreen()
            .build()
            .disable::<nara::asset::AssetPlugin>(),
    )
    .unwrap();
    assert!(app.has_plugin(PluginId::new("nara.debug-geometry")));
    let runner =
        RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict).unwrap();
    let simulation = NaraSimulation::<QuantizedInputFrame>::new(runner).unwrap();
    assert!(simulation.runner().coverage_audit().is_same_world_ready());
    assert_eq!(simulation.tick().unwrap(), BeforeFrame(0));
}

#[cfg(all(feature = "net-rollback", feature = "physics-2d", feature = "nav-2d"))]
#[test]
fn headless_2d_rollback_covers_input_physics_and_navigation() {
    use nara::{
        DefaultPlugins,
        app::{App, Plugin},
        input::InputPlugin,
        nav::Nav2dPlugin,
        net::{
            input::QuantizedInputFrame,
            reelback_core::{BeforeFrame, RollbackBackend},
            rollback::{NaraSimulation, RollbackWorldRunner},
        },
        physics2d::Physics2dPlugin,
    };
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless().with_deterministic_rollback())
        .unwrap();
    let runner = RollbackWorldRunner::new(app).unwrap();
    let audit = runner.coverage_audit();
    for id in [
        InputPlugin::declaration().id,
        Physics2dPlugin::declaration().id,
        Nav2dPlugin::declaration().id,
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
}

#[cfg(all(
    feature = "dev-agent",
    feature = "audio-device",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[test]
fn default_plugins_take_over_from_env_and_deduplicate_windowed_audio() {
    use nara::{
        DefaultPlugins,
        app::{
            App, AppExit, AppExitRequests, CoreStage, PluginError, PluginGroup, PluginPlanError,
        },
        audio,
        dev_runtime::{DevAudioMode, DevLaunchConfig, DevLaunchMode, DevLaunchSettings},
        ecs::ResMut,
        window::Window,
    };
    const CHILD: &str = "NARA_TEST_DEFAULT_LAUNCH";
    if std::env::var_os(CHILD).is_none() {
        for (mode, audio) in [
            (DevLaunchMode::Headless, None),
            (DevLaunchMode::Offscreen, None),
            (DevLaunchMode::Windowed, Some(DevAudioMode::Mock)),
            (DevLaunchMode::Windowed, Some(DevAudioMode::Device)),
        ] {
            let mut config = DevLaunchSettings::new(mode);
            config.audio = audio;
            config.logical_width = 321;
            config.physical_width = 321;
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("NARA_DEV_LAUNCH_CONFIG", config.encode_env().unwrap())
                .env_remove("NARA_DEV_CHANNEL_ADDR")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
        }
        return;
    }
    let mut app = App::new();
    let defaults = DefaultPlugins::new("Takeover");
    let config = DevLaunchConfig::from_env().unwrap().unwrap();
    if config.mode == DevLaunchMode::Windowed {
        let plan = app
            .plan_plugins((defaults.clone(), defaults.clone()))
            .unwrap();
        assert_eq!(
            plan.report()
                .ordered_plugins
                .iter()
                .filter(|entry| entry.id == audio::AUDIO_PLUGIN_ID)
                .count(),
            1
        );
        assert!(
            plan.report()
                .reused_definitions
                .contains(&audio::AUDIO_PLUGIN_ID)
        );
        let device = config.audio_mode() == DevAudioMode::Device;
        let same = app
            .plan_plugins(
                defaults
                    .clone()
                    .build()
                    .add_definition(audio::plugin(device)),
            )
            .unwrap();
        assert!(
            same.report()
                .reused_definitions
                .contains(&audio::AUDIO_PLUGIN_ID)
        );
        assert!(
            matches!(app.plan_plugins(defaults.build().add_definition(audio::plugin(!device))),
            Err(PluginError::Plan(PluginPlanError::Duplicate { plugin })) if plugin == audio::AUDIO_PLUGIN_ID)
        );
        return;
    }
    app.add_plugins(defaults).unwrap();
    assert_eq!(**app.world().resource::<DevLaunchConfig>(), *config);
    let world = app.world_mut().unwrap();
    if config.mode == DevLaunchMode::Offscreen {
        let window = world.query::<&Window>().single(world).unwrap();
        assert_eq!(window.resolution.physical_width, 321);
        assert!(!window.focused);
    } else {
        assert_eq!(world.query::<&Window>().iter(world).count(), 0);
        app.add_systems(CoreStage::Update, |mut exit: ResMut<AppExitRequests>| {
            exit.request_success()
        })
        .unwrap();
        assert_eq!(app.run().unwrap(), AppExit::Success);
    }
}
