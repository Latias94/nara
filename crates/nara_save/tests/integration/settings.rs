use SettingValue::{Choice, Float, Int};
use SettingsLayer::{Platform, Project, Session, User};
use nara_save::{
    EffectiveSetting, MemorySaveBackend, SaveStore, SettingClampReason, SettingConstraint,
    SettingDescriptor, SettingValue, SettingsError, SettingsGroup, SettingsLayer, SettingsRegistry,
    SettingsSnapshot,
};

const QUALITY: &str = "graphics.quality";
const FPS: &str = "graphics.fps";

#[test]
fn save_plugin_installs_the_registry_for_engine_and_game_groups() {
    let mut app = nara_app::App::new();
    app.add_plugin(nara_save::manager::SavePlugin::default())
        .unwrap();
    let mut settings = app.world_mut().unwrap().resource_mut::<SettingsRegistry>();
    for group in [
        SettingsGroup::graphics(),
        SettingsGroup::audio(),
        SettingsGroup::locale(),
        SettingsGroup::controls(),
        SettingsGroup::accessibility(),
        SettingsGroup::new("gameplay"),
    ] {
        settings.register_group(group).unwrap();
    }
    assert_eq!(
        settings.register_group(SettingsGroup::audio()),
        Err(SettingsError::DuplicateGroup("audio".into()))
    );
}

fn registry() -> SettingsRegistry {
    let mut settings = SettingsRegistry::default();
    settings.register_group(SettingsGroup::graphics()).unwrap();
    for (key, default, constraint) in [
        (
            QUALITY,
            Choice("medium".into()),
            SettingConstraint::AllowedChoices {
                choices: vec!["low".into(), "medium".into(), "high".into()],
            },
        ),
        (
            FPS,
            Int(30),
            SettingConstraint::IntRange { min: 15, max: 240 },
        ),
    ] {
        settings
            .register_descriptor(SettingDescriptor {
                key: key.into(),
                group: "graphics".into(),
                default,
                constraints: vec![constraint],
                description: String::new(),
            })
            .unwrap();
    }
    settings
}

fn webgpu() -> SettingConstraint {
    SettingConstraint::PlatformCap {
        max_choice_index: Some(0),
        max_int: None,
        max_float: None,
        reason: "WebGPU device limit".into(),
    }
}

#[test]
fn clearing_each_override_reveals_the_previous_layer_and_its_source() {
    let mut settings = registry();
    let layers = [
        (SettingsLayer::Default, 40),
        (Project, 50),
        (Platform, 60),
        (User, 90),
        (Session, 120),
    ];
    for (layer, value) in layers {
        settings.set(layer, FPS, Int(value)).unwrap();
    }
    for (layer, value) in layers.into_iter().rev() {
        assert_eq!(
            settings.resolve(FPS).unwrap(),
            EffectiveSetting {
                key: FPS.into(),
                effective: Int(value),
                source_layer: layer,
                authored_user: (layer >= User).then_some(Int(90)),
                clamped: None,
            }
        );
        settings.clear(layer, FPS).unwrap();
    }
    let group = settings.resolve_group("graphics");
    assert_eq!(group.len(), 2);
    assert_eq!(group[0].effective, Int(30));
    assert_eq!(group[0].source_layer, SettingsLayer::Default);
    assert_eq!(group[1].key, QUALITY);
}

#[test]
fn removing_webgpu_cap_immediately_restores_the_authored_choice() {
    let mut settings = registry();
    let high = Choice("high".into());
    settings.set(User, QUALITY, high.clone()).unwrap();
    settings.set_platform_cap(QUALITY, webgpu()).unwrap();
    let low = Choice("low".into());
    assert_eq!(
        settings.resolve(QUALITY).unwrap(),
        EffectiveSetting {
            key: QUALITY.into(),
            effective: low.clone(),
            authored_user: Some(high.clone()),
            source_layer: User,
            clamped: Some(SettingClampReason {
                constraint: "PlatformCap".into(),
                requested: high.clone(),
                effective: low,
                reason: "WebGPU device limit".into(),
            }),
        }
    );
    settings.clear_platform_cap(QUALITY).unwrap();
    let desktop = settings.resolve(QUALITY).unwrap();
    assert_eq!(desktop.effective, high);
    assert_eq!(desktop.clamped, None);
}

#[test]
fn saved_layer_is_deterministic_and_excludes_transient_values_and_caps() {
    let mut settings = registry();
    settings.set(User, QUALITY, Choice("high".into())).unwrap();
    settings.set(User, FPS, Int(300)).unwrap();
    settings.set(Platform, FPS, Int(45)).unwrap();
    settings.set(Session, FPS, Int(60)).unwrap();
    settings.set_platform_cap(QUALITY, webgpu()).unwrap();
    let snapshot = settings.snapshot_layer(User);
    let mut desktop = registry();
    desktop.set(User, FPS, Int(300)).unwrap();
    desktop.set(User, QUALITY, Choice("high".into())).unwrap();
    type MemoryStore = SaveStore<MemorySaveBackend>;
    assert_eq!(
        MemoryStore::encode_snapshot(&snapshot).unwrap(),
        MemoryStore::encode_snapshot(&desktop.snapshot_layer(User)).unwrap()
    );
    let store = MemoryStore::with_backend(MemorySaveBackend::default());
    store.save("settings", &snapshot).unwrap();
    let mut restored = registry();
    restored
        .restore_layer(User, store.load::<SettingsSnapshot>("settings").unwrap())
        .unwrap();
    assert_eq!(
        restored.resolve(QUALITY).unwrap().effective,
        Choice("high".into())
    );
    let fps = restored.resolve(FPS).unwrap();
    assert_eq!(fps.source_layer, User);
    assert_eq!(fps.authored_user, Some(Int(300)));
    assert_eq!(fps.effective, Int(240));
    restored.clear(User, FPS).unwrap();
    assert_eq!(restored.resolve(FPS).unwrap().effective, Int(30));
}

#[test]
fn snapshot_wire_distinguishes_all_value_variants() {
    let snapshot = SettingsSnapshot {
        values: [
            ("on".into(), SettingValue::Bool(true)),
            ("count".into(), Int(i64::MIN)),
            ("gain".into(), Float(0.125)),
            ("name".into(), SettingValue::Text("高".into())),
            ("tier".into(), Choice("高".into())),
        ]
        .into(),
    };
    assert_eq!(
        nara_save::round_trip_typed_snapshot(&snapshot).unwrap(),
        snapshot
    );
}

#[test]
fn invalid_writes_and_partial_imports_leave_the_layer_intact() {
    let mut settings = registry();
    settings.set(User, FPS, Int(60)).unwrap();
    assert_eq!(
        settings.set(User, QUALITY, Int(1)),
        Err(SettingsError::TypeMismatch(QUALITY.into()))
    );
    assert_eq!(
        settings.set(User, QUALITY, Choice("ultra".into())),
        Err(SettingsError::InvalidValue(QUALITY.into()))
    );
    let snapshot = SettingsSnapshot {
        values: [(FPS.into(), Int(90)), ("missing".into(), Int(0))].into(),
    };
    assert_eq!(
        settings.restore_layer(User, snapshot),
        Err(SettingsError::UnknownKey("missing".into()))
    );
    assert_eq!(settings.resolve(FPS).unwrap().effective, Int(60));
    assert!(settings.resolve("missing").is_none());
    settings
        .set_platform_cap(
            FPS,
            SettingConstraint::PlatformCap {
                max_choice_index: None,
                max_int: Some(45),
                max_float: None,
                reason: "battery saver".into(),
            },
        )
        .unwrap();
    assert_eq!(
        settings.set_platform_cap(FPS, webgpu()),
        Err(SettingsError::InvalidConstraint(FPS.into()))
    );
    assert_eq!(settings.resolve(FPS).unwrap().effective, Int(45));
}

#[test]
fn float_cap_and_range_keep_the_original_request_and_reject_nonfinite_values() {
    let mut settings = SettingsRegistry::default();
    settings.register_group(SettingsGroup::audio()).unwrap();
    let key = "audio.volume";
    settings
        .register_descriptor(SettingDescriptor {
            key: key.into(),
            group: "audio".into(),
            default: Float(1.0),
            constraints: vec![SettingConstraint::FloatRange { min: 0.0, max: 1.0 }],
            description: String::new(),
        })
        .unwrap();
    settings.set(User, key, Float(2.0)).unwrap();
    settings
        .set_platform_cap(
            key,
            SettingConstraint::PlatformCap {
                max_int: None,
                max_choice_index: None,
                max_float: Some(0.5),
                reason: "headphones".into(),
            },
        )
        .unwrap();
    assert_eq!(
        settings.set(User, key, Float(f64::NAN)),
        Err(SettingsError::InvalidValue(key.into()))
    );
    let clamp = settings.resolve(key).unwrap().clamped.unwrap();
    assert_eq!(clamp.requested, Float(2.0));
    assert_eq!(clamp.effective, Float(0.5));
    settings.clear_platform_cap(key).unwrap();
    assert_eq!(settings.resolve(key).unwrap().effective, Float(1.0));
}

#[test]
fn platform_caps_reject_every_foreign_field_even_with_a_valid_limit() {
    let mut settings = registry();
    let gain = "graphics.gain";
    settings
        .register_descriptor(SettingDescriptor {
            key: gain.into(),
            group: "graphics".into(),
            default: Float(1.0),
            constraints: vec![],
            description: String::new(),
        })
        .unwrap();
    for (key, max_choice_index, max_int, max_float) in [
        (QUALITY, Some(0), Some(45), None),
        (QUALITY, Some(0), None, Some(f64::NAN)),
        (FPS, Some(0), Some(45), None),
        (FPS, None, Some(45), Some(0.5)),
        (gain, Some(0), None, Some(0.5)),
        (gain, None, Some(45), Some(0.5)),
    ] {
        let cap = SettingConstraint::PlatformCap {
            max_choice_index,
            max_int,
            max_float,
            reason: String::new(),
        };
        assert_eq!(
            settings.set_platform_cap(key, cap),
            Err(SettingsError::InvalidConstraint(key.into()))
        );
    }
}
