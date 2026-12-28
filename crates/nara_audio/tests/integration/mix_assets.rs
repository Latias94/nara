use std::{collections::BTreeMap, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, Assets, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
    load_asset_sync, source::asset_id_path,
};
use nara_audio::{
    AudioBusDef, AudioBusSnapshot, AudioMixAsset, AudioMixError, AudioMixSnapshot, AudioMixSource,
    AudioPlugin, BusDuckingDef, BusEffectConfig, BusEffectSnapshot, DistortionKind, EqBandKind,
    FilterMode, LookaheadLimiterSettings, MAX_AUDIO_MIX_COOKED_BYTES, MAX_EFFECTS_PER_BUS,
    ReverbSendConfig, ReverbSendDef,
};
use nara_core::{AssetId, vfs::MemoryAssetSource};

const MIX_ID: &str = "0193a100-1111-7000-8000-000000000002";

fn source() -> AudioMixSource {
    AudioMixSource {
        master: nara_audio::MasterDef {
            volume: 0.8,
            profile: Some(nara_audio::MasteringProfile::Custom(
                LookaheadLimiterSettings::default(),
            )),
            effects: vec![
                BusEffectConfig::Filter {
                    mode: FilterMode::HighPass,
                    cutoff_hz: 80.0,
                    resonance: 0.1,
                    mix: 0.7,
                },
                BusEffectConfig::EqBand {
                    kind: EqBandKind::HighShelf,
                    frequency_hz: 8000.0,
                    gain_db: -4.0,
                    q: 1.0,
                },
                BusEffectConfig::Compressor {
                    threshold_db: -10.0,
                    ratio: 3.0,
                    attack_ms: 2.0,
                    release_ms: 125.0,
                    makeup_gain_db: -1.5,
                    mix: 0.8,
                },
                BusEffectConfig::Delay {
                    delay_seconds: 0.02,
                    feedback: 0.25,
                    damping_hz: Some(2000.0),
                    mix: 0.3,
                },
                BusEffectConfig::Distortion {
                    kind: DistortionKind::SoftClip,
                    drive_db: 2.0,
                    mix: 0.5,
                },
                BusEffectConfig::Reverb {
                    feedback: 0.3,
                    damping: 0.5,
                    stereo_width: 0.8,
                    mix: 0.2,
                },
                BusEffectConfig::LookaheadLimiter(LookaheadLimiterSettings {
                    release_ms: 150.0,
                    enabled: false,
                    ..Default::default()
                }),
            ],
        },
        reverb_sends: vec![
            ReverbSendDef {
                name: "tunnel".into(),
                config: ReverbSendConfig::default(),
            },
            ReverbSendDef {
                name: "room".into(),
                config: ReverbSendConfig {
                    gain: 0.6,
                    pre_filter_hz: Some(9000.0),
                    ..Default::default()
                },
            },
        ],
        buses: vec![
            AudioBusDef {
                parent: "master".into(),
                voice_limit: None,
                name: "voice".into(),
                volume: 0.7,
                effects: Vec::new(),
                send_levels: BTreeMap::new(),
                ducking: None,
            },
            AudioBusDef {
                parent: "master".into(),
                voice_limit: None,
                name: "sfx".into(),
                volume: 0.9,
                effects: Vec::new(),
                send_levels: BTreeMap::from([("room".into(), 0.2)]),
                ducking: Some(BusDuckingDef {
                    trigger: "voice".into(),
                    threshold: 0.05,
                    duck_gain: 0.25,
                    attack_ms: 30.0,
                    release_ms: 100.0,
                }),
            },
        ],
        snapshots: BTreeMap::from([(
            "interior".into(),
            AudioMixSnapshot {
                master_limiter_enabled: Some(false),
                buses: BTreeMap::from([(
                    "master".into(),
                    AudioBusSnapshot {
                        volume: Some(0.75),
                        muted: Some(false),
                        effects: BTreeMap::from([(
                            3,
                            BusEffectSnapshot {
                                cutoff_hz: None,
                                mix: Some(0.1),
                                bypassed: Some(false),
                            },
                        )]),
                        send_levels: BTreeMap::new(),
                    },
                )]),
            },
        )]),
        ..Default::default()
    }
}

#[test]
fn namx_round_trips_every_descriptor_and_sorts_named_records() {
    let mut reordered = source();
    reordered.reverb_sends.reverse();
    reordered.buses.reverse();
    let mix = AudioMixAsset::try_from(source()).unwrap();
    let encoded = mix.encode_cooked().unwrap();
    assert_eq!(&encoded[..6], b"NAMX\x01\0");
    assert_eq!(
        encoded,
        AudioMixAsset::try_from(reordered)
            .unwrap()
            .encode_cooked()
            .unwrap()
    );
    let decoded = AudioMixAsset::from_cooked(&encoded).unwrap();
    assert_eq!(mix, decoded);
    assert_eq!(decoded.source().reverb_sends[0].name, "room");
    assert_eq!(decoded.source().buses[0].name, "sfx");
    assert_eq!(
        decoded.snapshot("interior").unwrap().master_limiter_enabled,
        Some(false)
    );
    assert_eq!(encoded, decoded.encode_cooked().unwrap());
}

#[test]
fn namx_rejects_bad_versions_counts_names_flags_and_references() {
    let encoded = AudioMixAsset::try_from(source())
        .unwrap()
        .encode_cooked()
        .unwrap();
    for len in 0..encoded.len() {
        assert!(
            AudioMixAsset::from_cooked(&encoded[..len]).is_err(),
            "truncated to {len} bytes"
        );
    }
    let mut trailing = encoded.clone();
    trailing.push(0);
    assert!(matches!(
        AudioMixAsset::from_cooked(&trailing),
        Err(AudioMixError::InvalidCooked("trailing bytes"))
    ));
    let mut wrong_version = encoded.clone();
    wrong_version[4..6].copy_from_slice(&200_u16.to_le_bytes());
    assert!(matches!(
        AudioMixAsset::from_cooked(&wrong_version),
        Err(AudioMixError::UnsupportedVersion(200))
    ));
    let mut flags = encoded.clone();
    flags[10] = 2;
    assert!(matches!(
        AudioMixAsset::from_cooked(&flags),
        Err(AudioMixError::InvalidCooked("invalid boolean"))
    ));
    let mut count = AudioMixAsset::try_from(AudioMixSource::default())
        .unwrap()
        .encode_cooked()
        .unwrap();
    count[11..13].copy_from_slice(&u16::MAX.to_le_bytes());
    assert!(matches!(
        AudioMixAsset::from_cooked(&count),
        Err(AudioMixError::Capacity {
            limit: MAX_EFFECTS_PER_BUS,
            ..
        })
    ));

    let mut dangling = encoded.clone();
    let route = dangling
        .windows(4)
        .rposition(|window| window == b"room")
        .unwrap();
    dangling[route..route + 4].copy_from_slice(b"void");
    assert!(
        matches!(AudioMixAsset::from_cooked(&dangling), Err(AudioMixError::UnknownSend(name)) if name == "void")
    );
    let mut unordered = encoded.clone();
    let second_send = unordered
        .windows(6)
        .position(|window| window == b"tunnel")
        .unwrap();
    unordered[second_send..second_send + 6].copy_from_slice(b"attics");
    assert!(matches!(
        AudioMixAsset::from_cooked(&unordered),
        Err(AudioMixError::InvalidCooked(
            "bus or send names are out of order"
        ))
    ));
    let mut invalid_float = encoded.clone();
    invalid_float[6..10].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        AudioMixAsset::from_cooked(&invalid_float),
        Err(AudioMixError::InvalidDspEffect(_))
    ));
    assert!(matches!(
        AudioMixAsset::from_cooked(&vec![0; MAX_AUDIO_MIX_COOKED_BYTES + 1]),
        Err(AudioMixError::TooLarge { .. })
    ));
}

#[test]
fn audio_plugin_registers_and_loads_cooked_mixes_in_both_plugin_orders() {
    let mix = AudioMixAsset::try_from(source()).unwrap();
    let bytes = mix.encode_cooked().unwrap();
    let id: AssetId = MIX_ID.parse().unwrap();
    for asset_first in [true, false] {
        let mut app = App::new();
        if asset_first {
            app.add_plugin(AssetPlugin).unwrap();
            app.add_plugin(AudioPlugin::mock()).unwrap();
        } else {
            app.add_plugin(AudioPlugin::mock()).unwrap();
            app.add_plugin(AssetPlugin).unwrap();
            app.step_fixed(Duration::from_millis(16)).unwrap();
        }
        let mut memory = MemoryAssetSource::new();
        memory.insert(&asset_id_path(id), bytes.as_slice()).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            memory,
            [(id, NpakEntryKind::AudioMix)],
        ))
        .unwrap();
        let handle = load_asset_sync::<AudioMixAsset>(app.world_mut().unwrap(), id).unwrap();
        assert_eq!(
            app.world().resource::<Assets<AudioMixAsset>>().get(handle),
            Some(&mix)
        );
    }
}

#[cfg(feature = "authoring")]
mod authoring {
    use nara_asset::{
        AUDIO_MIX_IMPORTER, AssetMeta, AssetSourcePath, ImportContext, ImporterRegistry,
    };
    use nara_audio::{MAX_AUDIO_MIX_SOURCE_BYTES, register_audio_mix_importer};

    use super::*;

    const RON: &str = r#"AudioMixSource(
        version: 1,
        master: (profile: Some(Custom((ceiling_db: -1.0)))),
        reverb_sends: [(name: "cave", config: (pre_filter_hz: Some(5000.0)))],
        buses: [(
            name: "sfx",
            effects: [Filter(mode: LowPass, cutoff_hz: 1500.0, resonance: 0.0, mix: 0.8)],
            send_levels: {"cave": 0.3},
            ducking: Some((trigger: "voice", threshold: 0.05, duck_gain: 0.5, attack_ms: 30.0, release_ms: 100.0)),
        )],
        snapshots: {"deep": (buses: {"sfx": (
            volume: Some(0.75),
            muted: Some(false),
            effects: {0: (mix: Some(1.0))},
            send_levels: {"cave": 0.6},
        )})},
    )"#;

    #[test]
    fn authored_mix_cooks_to_canonical_namx_and_emits_a_bundle() {
        let mix = AudioMixAsset::from_ron(RON).unwrap();
        assert_eq!(mix.source().master.volume, 1.0);
        assert_eq!(mix.source().buses[0].volume, 1.0);
        let bytes = mix.encode_cooked().unwrap();
        let decoded = AudioMixAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, mix);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);

        let path = AssetSourcePath::new("sound/design.AUDIOMIX.RON").unwrap();
        let mut registry = ImporterRegistry::new();
        register_audio_mix_importer(&mut registry).unwrap();
        assert_eq!(
            registry.registered_importer_for_path(&path),
            Some(("audiomix.ron", AUDIO_MIX_IMPORTER))
        );
        let meta = AssetMeta::from_ron(format!(
            r#"(id: "{MIX_ID}", importer: "{AUDIO_MIX_IMPORTER}", settings: ())"#
        ))
        .unwrap();
        assert_eq!(
            registry.resolve(&meta).unwrap().version(),
            "nara.audio-mix.graph.namx.v1"
        );
        let bundle = registry
            .import(RON.as_bytes(), &ImportContext::new(&meta, "test"))
            .unwrap();
        assert_eq!(bundle.source_id(), MIX_ID.parse().unwrap());
        assert_eq!(bundle.primary().kind, NpakEntryKind::AudioMix);
        assert_eq!(bundle.primary().bytes, bytes);
        assert!(bundle.primary().dependencies.is_empty());
        assert!(bundle.subproducts().is_empty());
    }

    #[test]
    fn ron_rejects_unknown_fields_duplicate_keys_and_invalid_mix_graphs() {
        for invalid in [
            "(version: 1, extra: 42)",
            "(version: 1, master_limiter: Some((unknown: 0)))",
            "(version: 1, snapshots: {\"a\": (), \"a\": ()})",
            "(version: 1, buses: [(name: \"sfx\", effects: [Reverb(feedback: 0.5, damping: 0.2, stereo_width: 1.0, mix: 1.0, extra: 2)])])",
        ] {
            assert!(
                matches!(
                    AudioMixAsset::from_ron(invalid),
                    Err(AudioMixError::InvalidSource(_))
                ),
                "{invalid}"
            );
        }
        assert!(matches!(
            AudioMixAsset::from_ron("(version: 2)"),
            Err(AudioMixError::UnsupportedVersion(2))
        ));
        assert!(matches!(
            AudioMixAsset::from_ron("(version: 1, master: (volume: NaN))"),
            Err(AudioMixError::InvalidDspEffect(_))
        ));
        for (kind, invalid) in [
            (
                "bus",
                r#"(version: 1, buses: [(name: "sfx"), (name: "sfx")])"#,
            ),
            (
                "send",
                r#"(version: 1, reverb_sends: [(name: "room"), (name: "room")])"#,
            ),
        ] {
            assert!(
                matches!(AudioMixAsset::from_ron(invalid), Err(AudioMixError::DuplicateName { kind: found, .. }) if found == kind)
            );
        }
        let unknown = RON.replace("\"cave\": 0.3", "\"room\": 0.3");
        assert!(
            matches!(AudioMixAsset::from_ron(&unknown), Err(AudioMixError::UnknownSend(name)) if name == "room")
        );
        let unknown = RON.replace("trigger: \"voice\"", "trigger: \"dialogue\"");
        assert!(
            matches!(AudioMixAsset::from_ron(&unknown), Err(AudioMixError::UnknownBus(name)) if name == "dialogue")
        );
        assert!(
            matches!(AudioMixAsset::from_ron(r#"(version: 1, snapshots: {"a": (buses: {"missing": ()})})"#), Err(AudioMixError::UnknownBus(name)) if name == "missing")
        );
        assert!(matches!(
            AudioMixAsset::from_ron(&" ".repeat(MAX_AUDIO_MIX_SOURCE_BYTES + 1)),
            Err(AudioMixError::TooLarge { .. })
        ));
    }
}
