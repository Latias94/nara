use super::*;

const PROJECT: &str = "[project]\nname = 'Fixture'\nversion = '0.1.0'\n";

#[test]
fn manifest_reader_enforces_one_byte_budget_and_locates_parse_errors() {
    let mut text = format!("{PROJECT}#");
    let limit = MANIFEST_BYTE_LIMIT as usize;
    text.extend(std::iter::repeat_n('x', limit - text.len()));
    let parsed: ProjectManifest = read_toml(text.as_bytes()).unwrap();
    assert_eq!(parsed.project.name, "Fixture");
    text.push('x');
    assert!(matches!(read_toml::<ProjectManifest>(text.as_bytes()),
        Err(ManifestReadError::Read(error)) if error.kind() == io::ErrorKind::FileTooLarge));
    let invalid = format!("{PROJECT}[paths]\nassets = 42\n");
    assert!(matches!(
        read_toml::<ProjectManifest>(invalid.as_bytes()),
        Err(ManifestReadError::Parse {
            line_column: Some((5, 10)),
            ..
        })
    ));
}

#[test]
fn named_bitmasks_validate_indices_and_have_independent_label_namespaces() {
    let source = format!(
        "{PROJECT}[bitmasks.render_layers]\n63 = 'Actors'\n0 = 'Default'\n[bitmasks.collision_layers]\n31 = 'Actors'\n"
    );
    let manifest = ProjectManifest::parse_toml(&source).unwrap();
    assert_eq!(
        manifest.bitmasks["render_layers"]
            .iter()
            .collect::<Vec<_>>(),
        [(0, "Default"), (63, "Actors")]
    );
    assert_eq!(
        manifest.bitmasks["collision_layers"]
            .iter()
            .collect::<Vec<_>>(),
        [(31, "Actors")]
    );
    assert!(
        ProjectManifest::parse_toml(PROJECT)
            .unwrap()
            .bitmasks
            .is_empty()
    );

    for (table, entries) in [
        ("render_layers", "64 = 'Overflow'"),
        ("render_layers", "-1 = 'Negative'"),
        ("render_layers", "0 = 'Default'\n00 = 'Leading zero'"),
        ("render_layers", "0 = 'Default'\n0 = 'Duplicate bit'"),
        ("render_layers", "0 = 'Default'\n1 = 'Default'"),
        ("render_layers", "0 = ' '"),
    ] {
        assert!(
            ProjectManifest::parse_toml(&format!("{PROJECT}[bitmasks.{table}]\n{entries}\n"))
                .is_err(),
            "{table}\n{entries}"
        );
    }
}

#[test]
fn bitmask_labels_use_the_width_of_nested_schema_fields() {
    use nara_reflect::{
        ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchemaCatalog,
        ComponentSchemaVersion, ComponentTypeId,
    };

    let registry = "Player flags";
    let source = format!("{PROJECT}[bitmasks.'{registry}']\n7 = 'Sprint'\n8 = 'Out of range'\n");
    let manifest = ProjectManifest::parse_toml(&source).unwrap();
    let flags = |bits| {
        ComponentSchemaCatalog::from_components([ComponentSchema::new(
            ComponentTypeId::new("game.Player"),
            "Player",
            ComponentSchemaVersion::ONE,
        )
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("input"),
            "Input",
            ComponentFieldPath::from_fields(["input"]),
            ComponentValueShape::record([(
                "flags".into(),
                ComponentValueShape::bitmask_with_registry(bits, registry),
            )]),
        )])])
        .unwrap()
    };
    manifest.validate_bitmasks(flags(16).components()).unwrap();
    let error = manifest
        .validate_bitmasks(flags(8).components())
        .unwrap_err();
    assert_eq!(
        error,
        BitmaskLabelError {
            registry: registry.into(),
            bit: 8,
            width: 8
        }
    );
    assert!(error.to_string().contains("Player flags"));
    assert!(error.to_string().contains("bit 8"));
    let too_long = "a".repeat(1024);
    assert!(
        ProjectManifest::parse_toml(&format!("{PROJECT}[bitmasks.'{too_long}']\n0 = 'Label'\n"))
            .is_err()
    );
}

#[test]
fn manifest_accepts_only_namespaced_plugin_configuration() {
    let source = format!(
        "{PROJECT}\n[plugins.'vendor.csharp']\nframework = 'net10.0'\nflags = ['debug']\n[plugins.'vendor.csharp'.runtime]\nthreads = true\n"
    );
    let manifest = ProjectManifest::parse_toml(&source).unwrap();
    let plugin = &manifest.plugins["vendor.csharp"];
    assert_eq!(plugin["framework"].as_str(), Some("net10.0"));
    assert_eq!(plugin["runtime"]["threads"].as_bool(), Some(true));
    assert!(
        ProjectManifest::parse_toml(PROJECT)
            .unwrap()
            .plugins
            .is_empty()
    );

    for invalid in [
        format!("typo = true\n{source}"),
        format!("{PROJECT}typo = true\n"),
        format!("{PROJECT}[paths]\nasssets = 'assets'\n"),
        format!("{PROJECT}[editor]\nplai = 'external'\n"),
        format!("{PROJECT}[delivery]\nweb_static_dirs = 'web'\n"),
        format!("{PROJECT}[window]\nwidht = 320\n"),
        format!("{PROJECT}[plugins]\n'vendor.tool' = true\n"),
        format!("{PROJECT}[plugins.'']\n"),
        format!("{PROJECT}[plugins.'vendor tool']\n"),
        format!("{PROJECT}[plugins.\"vendor\\n.tool\"]\n"),
    ] {
        assert!(ProjectManifest::parse_toml(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn plugin_entries_require_tables_but_can_contain_datetimes() {
    let source = format!("{PROJECT}[plugins]\n'vendor.tool' = 2026-12-03T08:00:00Z\n");
    let error = ProjectManifest::parse_toml(&source)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(r#"expected a table for plugin "vendor.tool", found datetime"#),
        "{error}"
    );

    let source = format!("{PROJECT}[plugins.'vendor.tool']\nreleased_at = 2026-12-03T08:00:00Z\n");
    let manifest = ProjectManifest::parse_toml(&source).unwrap();
    assert!(manifest.plugins["vendor.tool"]["released_at"].is_datetime());
}

#[test]
fn extra_files_require_non_overlapping_portable_paths() {
    for paths in [
        vec![""],
        vec!["../file"],
        vec!["deploy/../file"],
        vec!["deploy//file"],
        vec!["./file"],
        vec!["deploy/.private/file"],
        vec!["/deploy"],
        vec!["deploy/"],
        vec![r"deploy\file"],
        vec!["C:/file"],
        vec!["deploy/bad name"],
        vec!["deploy/bad\u{a0}name"],
        vec!["deploy/bad\u{7f}name"],
        vec!["deploy/NUL.bin"],
        vec!["asset.bin", "asset.bin"],
        vec!["asset.bin", "ASSET.bin"],
        vec!["deploy/lib/file", "DEPLOY", "deploy-extra"],
        vec!["Deploy/a.bin", "deploy/b.bin"],
    ] {
        let mut table = toml::Table::new();
        table.insert("extra_files".into(), toml::Value::try_from(&paths).unwrap());
        let error = toml::from_str::<ProjectDelivery>(&table.to_string()).unwrap_err();
        assert!(
            error.message().starts_with("extra_files "),
            "{paths:?}: {error}"
        );
    }
    let delivery: ProjectDelivery =
        toml::from_str("extra_files = ['deploy/lib', 'deploy/data.bin', 'deploy-extra']").unwrap();
    assert_eq!(
        delivery.extra_files,
        ["deploy/lib", "deploy/data.bin", "deploy-extra"]
    );
}

#[test]
fn window_title_can_round_trip_through_json_as_null() {
    let window = ProjectWindow {
        width: NonZeroU32::new(640),
        ..ProjectWindow::default()
    };
    let json = serde_json::to_value(&window).unwrap();
    assert_eq!(json["title"], serde_json::Value::Null);
    assert_eq!(
        serde_json::from_value::<ProjectWindow>(json).unwrap(),
        window
    );
    assert!(serde_json::from_str::<ProjectWindow>(r#"{"title":" "}"#).is_err());
}

#[test]
fn web_boot_module_rejects_url_delimiters() {
    for path in [
        "./scripts/boot.js?v=1",
        "./boot.js#main",
        "./boot%20file.js",
    ] {
        let error =
            toml::from_str::<ProjectDelivery>(&format!("web_boot_module = '{path}'")).unwrap_err();
        assert!(error.to_string().contains("portable relative module path"));
    }
}

fn delivery_profiles() -> [ProjectDelivery; 2] {
    [
        ProjectDelivery::default(),
        toml::from_str(
            "scenes = ['f2ccaa32-1010-7000-8000-000000000001']\n\
             pinned_baked_scenes = ['f2ccaa32-1010-7000-8000-000000000002']\n\
             web_features = ['web']\n\
             web_static_dir = 'public'\n\
             web_boot_module = 'scripts/start.js'\n\
             extra_files = ['deploy/guest.dll', 'deploy/runtime']\n",
        )
        .unwrap(),
    ]
}

#[test]
fn named_presets_preserve_host_and_web_delivery_and_round_trip() {
    let original = "features = ['desktop']\nweb_features = ['web']\n";
    let plain: ProjectDelivery = toml::from_str(original).unwrap();
    assert!(plain.default_preset.is_none() && plain.presets.is_empty());
    let text = toml::to_string(&plain).unwrap();
    assert!(!text.contains("preset"));
    assert_eq!(plain, toml::from_str::<ProjectDelivery>(&text).unwrap());
    let settings = r#"
default_preset = "desktop"
[delivery.presets.desktop]
target = "host"
features = ["desktop"]
[delivery.presets.web]
target = "wasm32-unknown-unknown"
max_segment_mib = 128
[delivery.presets.android_astc]
target = "aarch64-linux-android"
texture_profile = "astc"
audio_profile = "opus"
feature_tags = ["mobile", "gpu.astc"]
[delivery.presets.android_etc2]
target = "aarch64-linux-android"
texture_profile = "etc2"
"#;
    let source = format!("{PROJECT}[delivery]\n{original}{settings}");
    let manifest = ProjectManifest::parse_toml(&source).unwrap();
    let profile = manifest.delivery.unwrap();
    assert_eq!(profile.features.as_slice(), ["desktop"]);
    assert_eq!(profile.web_features, plain.web_features);
    assert_eq!(profile.default_preset.as_deref(), Some("desktop"));
    assert_eq!(profile.presets.len(), 4);
    assert_eq!(profile.presets["web"].max_segment_mib, Some(128));
    assert_eq!(
        profile.presets["web"].target.as_str(),
        "wasm32-unknown-unknown"
    );
    assert_eq!(
        profile.presets["android_astc"].feature_tags,
        ["mobile", "gpu.astc"]
    );
    assert_eq!(
        profile.presets["android_etc2"].texture_profile,
        Some(TextureProfile::Etc2)
    );
    let text = toml::to_string(&profile).unwrap();
    assert_eq!(toml::from_str::<ProjectDelivery>(&text).unwrap(), profile);
    let bytes = nara_reflect::runtime_wire::encode_postcard(&profile).unwrap();
    let (copy, tail) =
        nara_reflect::runtime_wire::decode_postcard_prefix::<ProjectDelivery>(&bytes).unwrap();
    assert_eq!(copy, profile);
    assert!(tail.is_empty());
}

#[test]
fn invalid_preset_configuration_is_rejected_at_parse_time() {
    for invalid in [
        "default_preset = 'missing'",
        "[delivery.presets.'bad name']\ntarget = 'host'",
        "[delivery.presets.a]\ntarget = ''",
        "[delivery.presets.a]\ntarget = 'bad/path'",
        "[delivery.presets.a]\ntarget = 'host'\nmax_segment_mib = 0",
        "[delivery.presets.a]\ntarget = 'host'\nfeature_tags = ['a', 'a']",
    ] {
        let source = format!("{PROJECT}[delivery]\n{invalid}\n");
        assert!(ProjectManifest::parse_toml(&source).is_err(), "{invalid}");
    }
}

#[test]
fn delivery_profiles_round_trip_through_json_and_toml() {
    for profile in delivery_profiles() {
        let json = serde_json::to_string(&profile).unwrap();
        assert_eq!(
            serde_json::from_str::<ProjectDelivery>(&json).unwrap(),
            profile
        );
        let toml = toml::to_string(&profile).unwrap();
        assert_eq!(toml::from_str::<ProjectDelivery>(&toml).unwrap(), profile);
    }
}

#[test]
fn delivery_profiles_round_trip_through_postcard() {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};

    for profile in delivery_profiles() {
        let bytes = encode_postcard(&profile).unwrap();
        let (decoded, remainder) = decode_postcard_prefix::<ProjectDelivery>(&bytes).unwrap();
        assert_eq!(decoded, profile);
        assert!(remainder.is_empty());
    }
}

#[test]
fn manifest_accepts_portable_paths_and_partial_window_metadata() {
    let manifest = ProjectManifest::parse_toml(
        r#"
[project]
name = "My Game"
version = "0.2.0-dev"
[paths]
assets = "data/art"
[window]
title = "A Window"
width = 960
"#,
    )
    .unwrap();
    assert_eq!(manifest.paths.assets, "data/art");
    let window = manifest.window.unwrap();
    assert_eq!(window.title.as_deref(), Some("A Window"));
    assert_eq!(window.width.unwrap().get(), 960);
    assert!(window.height.is_none());
}

#[test]
fn snapshot_play_requires_explicit_project_opt_in() {
    let project = "[project]\nname = 'My Game'\nversion = '0.1.0'\n";
    for (editor, mode) in [
        ("", EditorPlayMode::External),
        ("[editor]\n", EditorPlayMode::External),
        ("[editor]\nplay = 'external'\n", EditorPlayMode::External),
        ("[editor]\nplay = 'snapshot'\n", EditorPlayMode::Snapshot),
    ] {
        let manifest = ProjectManifest::parse_toml(&format!("{project}{editor}")).unwrap();
        assert_eq!(manifest.editor.play, mode);
    }
    assert!(ProjectManifest::parse_toml(&format!("{project}[editor]\nplay = 'auto'\n")).is_err());
}

#[test]
fn export_profiles_resolve_defaults_overrides_and_invalid_inputs() {
    use crate::{ManifestError as Error, TargetProfileId};
    let mut d: ProjectDelivery = toml::from_str(
        r#"
        features = ["base"]
        web_features = ["browser"]
        [presets.site]
        target = "wasm32-unknown-unknown"
        features = ["web", "fast", "fast"]
        feature_tags = ["mobile", "gpu.astc"]
        texture_profile = "astc"
        audio_profile = "opus"
        max_segment_mib = 8
        [presets.local]
        target = "host"
        [presets.phone]
        target = "android"
    "#,
    )
    .unwrap();
    let target = |s| Some(TargetProfileId::new(s).unwrap());
    assert_eq!(
        d.resolve_export_profile(None, None).unwrap().features,
        ["base"]
    );
    assert_eq!(
        d.resolve_export_profile(None, target("web"))
            .unwrap()
            .features,
        ["browser"]
    );
    d.default_preset = Some("site".into());
    let site = d.resolve_export_profile(None, None).unwrap();
    assert_eq!(
        site,
        d.resolve_export_profile(Some("site"), target("web"))
            .unwrap()
    );
    assert_eq!(site.features, ["fast", "web"]);
    assert_eq!(site.feature_tags, ["gpu.astc", "mobile"]);
    assert_eq!(site.max_segment_mib, Some(8));
    assert!(
        d.resolve_export_profile(Some("local"), None)
            .unwrap()
            .features
            .is_empty()
    );
    assert!(matches!(
        d.resolve_export_profile(None, target("host")),
        Err(Error::TargetConflict { .. })
    ));
    assert!(matches!(
        d.resolve_export_profile(Some("phone"), None),
        Err(Error::UnsupportedTarget(_))
    ));
    assert!(matches!(
        d.resolve_export_profile(Some("missing"), None),
        Err(Error::UnknownPreset(_))
    ));
    for limit in [0, 513, u32::MAX] {
        d.presets.get_mut("site").unwrap().max_segment_mib = Some(limit);
        assert_eq!(
            d.resolve_export_profile(None, None),
            Err(Error::InvalidSegmentLimit(limit))
        );
    }
    d.presets.get_mut("local").unwrap().audio_profile = Some("oops".into());
    assert!(matches!(
        d.resolve_export_profile(Some("site"), None),
        Err(Error::UnknownAudioProfile(_))
    ));
    assert!(matches!(
        d.resolve_export_profile(Some("local"), None),
        Err(Error::UnknownAudioProfile(_))
    ));
    let error =
        toml::from_str::<ExportPreset>("target='host'\ntexture_profile='oops'").unwrap_err();
    assert!(error.to_string().contains("unknown texture profile"));
    assert!(error.to_string().contains("oops"));
    assert!(error.to_string().contains("astc"));
}

#[test]
fn validation_is_shared_by_toml_and_programmatic_layers() {
    assert!(toml::from_str::<BudgetLimits>("min_gpu_coverage_bps=10001").is_err());
    assert!(toml::from_str::<ExportPreset>("target='web'\nmax_segment_mib=513").is_err());
    assert_eq!(GpuCoverageBps::try_from(10000).unwrap().get(), 10000);
    assert_eq!(
        SegmentLimitMib::try_from(513),
        Err(ManifestError::InvalidSegmentLimit(513))
    );
    let bad = BudgetLimits {
        min_gpu_coverage_bps: Some(10001),
        ..Default::default()
    };
    let good = BudgetLimits {
        min_gpu_coverage_bps: Some(0),
        ..Default::default()
    };
    for merged in [bad.try_override_with(&good), good.try_override_with(&bad)] {
        assert_eq!(merged, Err(ManifestError::InvalidGpuCoverage(10001)));
    }
    let mut delivery: ProjectDelivery = toml::from_str("[presets.web]\ntarget='web'").unwrap();
    for tags in [vec![" ".into()], vec!["a".into(), "a".into()]] {
        delivery.presets.get_mut("web").unwrap().feature_tags = tags;
        assert_eq!(
            delivery.resolve_export_profile(Some("web"), None),
            Err(ManifestError::InvalidTags)
        );
    }
}

#[test]
fn programmatic_budget_layers_preserve_invalid_inputs_for_workflow_diagnostics() {
    let defaults = BudgetLimits::default();
    let valid = BudgetLimits {
        max_vram_mb: Some(0.),
        max_frame_ms: Some(1.),
        max_frame_p95_ms: Some(2.),
        min_gpu_coverage_bps: Some(10000),
        ..Default::default()
    };
    for invalid in [
        BudgetLimits {
            min_gpu_coverage_bps: Some(10001),
            ..Default::default()
        },
        BudgetLimits {
            max_vram_mb: Some(f64::NAN),
            ..Default::default()
        },
        BudgetLimits {
            max_frame_p95_ms: Some(-1.),
            ..Default::default()
        },
        BudgetLimits {
            max_frame_ms: Some(f64::INFINITY),
            ..Default::default()
        },
    ] {
        let expected = invalid.validate().unwrap_err();
        assert_eq!(
            defaults
                .override_with(&valid)
                .override_with(&invalid)
                .validate(),
            Err(expected.clone())
        );
        assert_eq!(valid.try_override_with(&invalid), Err(expected.clone()));
        assert_eq!(invalid.try_override_with(&valid), Err(expected));
    }
}

#[test]
fn bitmask_serializer_does_not_shadow_storage_alias() {
    use nara_reflect::Schema;
    type S = u8;
    #[derive(nara_reflect::SchemaValue, Debug, PartialEq)]
    #[schema(bitmask(bits = 8))]
    struct Flags(S);
    #[derive(Schema)]
    #[schema(id = "nara.test.Flags", version = 1, alias = "Flags")]
    struct Record {
        flags: Flags,
    }
    let bytes = Record { flags: Flags(0xa5) }.encode_postcard().unwrap();
    assert_eq!(Record::decode_postcard(&bytes).unwrap().flags, Flags(0xa5));
    let mut trailing = bytes;
    trailing.push(0);
    assert!(Record::decode_postcard(&trailing).is_err());
}

#[test]
fn drs_scale_domain_is_checked_during_toml_parsing() {
    for n in [-1, 0, 1, 10000, 10001, 65536] {
        let text = format!("{PROJECT}[verify.budget.health]\nmin_drs_scale_bps = {n}");
        let result = ProjectManifest::parse_toml(&text);
        if (1..=10000).contains(&n) {
            result.unwrap();
        } else {
            assert!(result.unwrap_err().to_string().contains("1..=10000"));
        }
    }
}

#[test]
fn rejects_empty_features_and_invalid_unselected_presets() {
    for invalid in [
        "features = ['']",
        "web_features = ['   ']",
        "[delivery.presets.other]\ntarget = 'web'\nfeatures = ['ok',' ']",
        "[delivery.presets.other]\ntarget = 'web'\naudio_profile = 'bad'",
    ] {
        let text = format!("{PROJECT}[delivery]\n{invalid}");
        assert!(ProjectManifest::parse_toml(&text).is_err(), "{invalid}");
    }
}
