use super::*;

#[test]
fn namx_streaming_links_are_codec_checked_and_only_stream_exclusive_links_bypass_pcm_limit() {
    use nara_asset::AssetProductRef;
    use nara_audio::AudioMixAsset;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='music-fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Music'\nversion='0.1.0'\n[delivery]\nscenes=[]\nassets=['{ENTRY}']\n"
        ),
    )
    .unwrap();
    for (name, id, importer) in [
        ("mix.audiomix.ron", ENTRY, "nara.audio-mix"),
        ("long.ogg", PNG, "nara.audio"),
        ("short.wav", MATERIAL, "nara.audio"),
    ] {
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"(id:"{id}",importer:"{importer}",settings:())"#),
        )
        .unwrap();
    }
    fs::write(
        assets.join("long.ogg"),
        include_bytes!("../../fixtures/long-stream.ogg"),
    )
    .unwrap();
    fs::write(
        assets.join("short.wav"),
        include_bytes!("../../fixtures/cue.wav"),
    )
    .unwrap();
    let source = |id: &str, mode: &str| {
        let stingers = if mode == "Stem" {
            String::new()
        } else {
            format!(r#",stingers:[(name:"cue",clip:"{id}",mode:{mode})]"#)
        };
        format!(
            r#"(version:1,music:Some((initial_state:"a",stems:[(name:"bed",clip:"{id}",mode:Streaming)],
                segments:[(name:"loop",start_frame:0,end_frame:128)],
                states:[(name:"a",segment:"loop",weights:{{"bed":1.0}})]{stingers})))"#
        )
    };
    let cook = |id: &str, mode: &str| {
        fs::write(assets.join("mix.audiomix.ron"), source(id, mode)).unwrap();
        cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
    };
    assert!(
        cook(PNG, "Streaming")
            .unwrap_err()
            .to_string()
            .contains("stingers require resident")
    );
    for hits in [0, 2] {
        let report = cook(PNG, "Stem").unwrap();
        assert_eq!(report.cache_hits, hits);
        assert_eq!(report.assets, 2);
    }
    for (id, mode, message) in [
        (PNG, "Resident", "static PCM"),
        (MATERIAL, "Stem", "Ogg Vorbis"),
        (UNUSED, "Stem", UNUSED),
    ] {
        let err = cook(id, mode).err().unwrap().to_string();
        assert!(err.contains(message), "{err}");
        if id != UNUSED {
            let diagnostics = crate::check::check_project(root).unwrap();
            assert!(
                format!("{diagnostics:?}").contains(message),
                "{diagnostics:?}"
            );
        }
    }
    assert!(cook(ENTRY, "Stem").is_err());
    // Start the resident cue from the shipped archive with the runtime director.
    {
        use nara_asset::{AssetAppExt, AssetPlugin, Assets, RuntimeAssetSource, load_asset_sync};
        use nara_audio::{
            AudioClip, AudioMixer, AudioPlugin, MusicClock, MusicDeck, MusicDirector,
            MusicQuantization, MusicScore, MusicStateMix, MusicStemSpec, MusicStinger,
        };
        let score = format!(
            r#"(version:1,music:Some((initial_state:"a",stems:[(name:"bed",clip:"{MATERIAL}")],segments:[(name:"loop",start_frame:0,end_frame:128)],states:[(name:"a",segment:"loop",weights:{{"bed":0.0}})],transitions:[(from:"a",to:"a")],stingers:[(name:"cue",clip:"{MATERIAL}")])))"#
        );
        fs::write(assets.join("mix.audiomix.ron"), score).unwrap();
        let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        let archive = NpakArchive::open(&report.archive).unwrap();
        let mut app = nara_app::App::new();
        app.add_plugins((AssetPlugin, AudioPlugin::mock())).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
            .unwrap();
        let w = app.world_mut().unwrap();
        let mix = load_asset_sync::<AudioMixAsset>(w, ENTRY.parse().unwrap()).unwrap();
        let mix = w
            .resource::<Assets<AudioMixAsset>>()
            .get(mix)
            .unwrap()
            .clone();
        let def = mix.source().music.as_ref().unwrap();
        let clip = load_asset_sync::<AudioClip>(w, def.stingers[0].clip).unwrap();
        let mut score =
            MusicScore::from_definition(def, 48000, 48000, vec![MusicStinger { clip, gain: 1. }])
                .unwrap();
        score.transitions[0].quantize = MusicQuantization::Immediate;
        score.transitions[0].stinger = Some(0);
        let deck = MusicDeck::new(
            MusicClock::new(120., 4).unwrap(),
            vec![MusicStemSpec {
                name: "bed".into(),
                clip,
                initial_weight: 0.,
            }],
            vec![MusicStateMix::new("a", [0.])],
        )
        .unwrap();
        let mut director = MusicDirector::new(deck, score, 48000).unwrap();
        let mut mixer = AudioMixer::mock().unwrap();
        mixer.apply_mix(&mix).unwrap();
        director
            .start(&mut mixer, w.resource::<Assets<AudioClip>>())
            .unwrap();
        director.request(0).unwrap();
        let mut pcm = [0.; 2048];
        mixer.render_mock_pcm(&mut pcm);
        assert_eq!(director.stinger_starts(), 1);
        assert!(pcm.iter().any(|v| v.abs() > 1e-6));
    }
    let owner = AssetProductRef::primary(ENTRY.parse().unwrap());
    for id in [PNG, ENTRY] {
        let mix = AudioMixAsset::from_ron(&source(id, "Stem")).unwrap();
        let bytes = mix.encode_cooked().unwrap();
        let deps = mix.audio_dependencies();
        assert_eq!(deps.len(), 1);
        let validate = |deps: &[_]| {
            crate::external_importer::response::admit_payload(
                owner,
                NpakEntryKind::AudioMix,
                &bytes,
                deps,
            )
        };
        assert!(validate(&[]).is_err());
        assert_eq!(validate(&deps).is_ok(), id != ENTRY);
    }
}

#[test]
fn namx_malformed_external_and_cached_products_use_the_authoring_compiler() {
    use nara_asset::{AssetProductRef, ImportedBundle, ImporterRegistry};
    use nara_audio::AudioMixAsset;
    let owner = AssetProductRef::primary(ENTRY.parse().unwrap());
    for oversized in [false, true] {
        let src = r#"(version:1,buses:[(name:"aa",parent:"bb"),(name:"bb",parent:"master")])"#;
        let mut bytes = AudioMixAsset::from_ron(src)
            .unwrap()
            .encode_cooked()
            .unwrap();
        let bad = if oversized {
            bytes[15..17].copy_from_slice(&129u16.to_le_bytes());
            format!(
                "(version:1,buses:[{}])",
                (0..129)
                    .map(|i| format!(r#"(name:"b{i}"),"#))
                    .collect::<String>()
            )
        } else {
            let pos = bytes.windows(2).position(|w| w == b"bb").unwrap();
            bytes[pos..pos + 2].copy_from_slice(b"aa");
            src.replace("parent:\"bb\"", "parent:\"aa\"")
        };
        let error = AudioMixAsset::from_ron(&bad).unwrap_err().to_string();
        assert_eq!(
            AudioMixAsset::from_cooked(&bytes).unwrap_err().to_string(),
            error
        );
        assert!(
            crate::external_importer::response::admit_payload(
                owner,
                NpakEntryKind::AudioMix,
                &bytes,
                &[]
            )
            .unwrap_err()
            .to_string()
            .contains(&error)
        );
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(root.join("nara.toml"),format!("[project]\nname='Graph'\nversion='0.1.0'\n[delivery]\nscenes=[]\nassets=['{ENTRY}']\n")).unwrap();
        fs::write(assets.join("mix.audiomix.ron"), bad).unwrap();
        fs::write(
            assets.join("mix.audiomix.ron.meta"),
            format!(r#"(id:"{ENTRY}",importer:"nara.audio-mix",settings:())"#),
        )
        .unwrap();
        let mut injected = ImporterRegistry::new();
        injected
            .register_limited_path_independent_adapter_with_extensions(
                nara_asset::AUDIO_MIX_IMPORTER,
                "nara.audio-mix.graph.namx.v1",
                nara_audio::MAX_AUDIO_MIX_SOURCE_BYTES,
                nara_asset::AUDIO_MIX_EXTENSIONS,
                move |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::AudioMix,
                        bytes.clone(),
                        vec![],
                    ))
                },
            )
            .unwrap();
        for reg in [injected, default_importers().unwrap()] {
            let err =
                cook_project_with_importers(root, ProjectTrust::Untrusted, reg, || false, |_| {})
                    .err()
                    .unwrap()
                    .to_string();
            assert!(err.contains(&error), "{err}");
        }
    }
}
