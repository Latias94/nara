#![cfg(feature = "runtime-core")]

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
