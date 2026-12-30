use super::*;

#[test]
fn default_product_limits_apply_only_to_ai_and_gameplay() {
    use NpakEntryKind::*;
    for kind in [AiBundle, Gameplay] {
        assert_eq!(kind.default_max_product_bytes(), Some(16 * 1024 * 1024));
    }
    for kind in (1..=41)
        .filter_map(NpakEntryKind::from_wire)
        .chain([Custom(CUSTOM_TAG_BIT)])
    {
        if !matches!(kind, AiBundle | Gameplay) {
            assert_eq!(kind.default_max_product_bytes(), None, "{kind}");
        }
    }
}

#[test]
fn built_in_wire_tags_remain_stable() {
    use NpakEntryKind::*;
    let builtin = [
        Scene,
        Image,
        Shader2d,
        Material2d,
        Raw,
        Audio,
        Font,
        TileSet,
        SpriteAnimation,
        PropertyAnimation,
        Mesh,
        Skeleton,
        NpakEntryKind::Material3d,
        Model,
        PostProcessShader,
        FretBundle,
        FretAtlas,
        FretShader,
        NavMesh3d,
        Prefab,
        AnimationGraph,
        Shader3d,
        LocalizationCatalog,
        DataTable,
        Timeline,
        Mesh2d,
        AudioMix,
        Heightfield,
        NavMesh2d,
        SkeletalClip,
        PoseDatabase,
        CharacterRig,
        Dialogue,
        Quest,
        VfxEffect3d,
        AiBundle,
        Video,
        Gameplay,
    ];
    let builtin: Vec<(u64, NpakEntryKind)> = (1..=38)
        .zip(builtin)
        .chain([(40, ComputeShader), (41, Spine2d)])
        .collect();
    assert_eq!(builtin.len(), 40);
    let mut names = std::collections::BTreeSet::new();
    for (tag, kind) in builtin {
        assert_eq!(kind.to_wire(), tag);
        assert_eq!(kind.checked_to_wire(), Some(tag));
        assert_eq!(NpakEntryKind::from_wire(tag), Some(kind));
        assert_eq!(NpakEntryKind::custom_raw(tag), None);
        let name = kind.builtin_name().expect("built-in kind name");
        assert!(names.insert(name));
        assert_eq!(NpakEntryKind::from_builtin_name(name), Some(kind));
        assert_eq!(kind.to_string(), name);
    }
    for invalid in [
        "",
        "unknown",
        "Scene",
        "vendor.dialogue.v1",
        "custom:0x8000000000000001",
    ] {
        assert_eq!(NpakEntryKind::from_builtin_name(invalid), None);
    }
    for tag in [0, 39, 100, CUSTOM_TAG_BIT - 1] {
        assert_eq!(NpakEntryKind::from_wire(tag), None);
        assert_eq!(NpakEntryKind::custom_raw(tag), None);
    }
    for (kind, name) in [
        (Shader2d, "shader2d"),
        (Material2d, "material2d"),
        (Shader3d, "shader3d"),
        (LocalizationCatalog, "localization_catalog"),
        (DataTable, "data_table"),
        (Timeline, "timeline"),
        (Mesh2d, "mesh2d"),
        (AudioMix, "audio_mix"),
        (Heightfield, "heightfield"),
        (NavMesh2d, "nav_mesh2d"),
        (NavMesh3d, "nav_mesh3d"),
        (SkeletalClip, "skeletal_clip"),
        (PoseDatabase, "pose_database"),
        (CharacterRig, "character_rig"),
        (Dialogue, "dialogue"),
        (Quest, "quest"),
        (VfxEffect3d, "vfx_effect3d"),
        (AiBundle, "ai_bundle"),
        (Video, "video"),
        (Gameplay, "gameplay"),
        (ComputeShader, "compute_shader"),
        (Spine2d, "spine2d"),
    ] {
        assert_eq!(kind.builtin_name(), Some(name));
        assert_eq!(kind.to_string(), name);
    }
    for kind in [
        Shader2d,
        Shader3d,
        PostProcessShader,
        FretShader,
        ComputeShader,
    ] {
        assert!(kind.is_shader(), "{kind}");
    }
    assert!(!Image.is_shader());
    assert!(!Gameplay.is_shader());
}

#[test]
fn custom_names_map_to_stable_high_bit_tags() {
    let id = "vendor.dialogue.v1";
    let kind = NpakEntryKind::custom(id).unwrap();
    let digest = blake3::hash(id.as_bytes());
    let tag = u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap()) | CUSTOM_TAG_BIT;
    assert_eq!(kind.to_wire(), tag);
    assert_eq!(kind.checked_to_wire(), Some(tag));
    assert_eq!(NpakEntryKind::custom_raw(tag), Some(kind));
    assert_eq!(NpakEntryKind::from_wire(tag), Some(kind));
    assert_eq!(
        NpakEntryKind::from_wire(u64::MAX),
        Some(NpakEntryKind::Custom(u64::MAX))
    );
    assert_ne!(NpakEntryKind::custom("vendor.dialogue.v2").unwrap(), kind);
    assert_eq!(kind.to_string(), format!("custom:0x{tag:016x}"));
    #[cfg(feature = "serde")]
    {
        assert_eq!(
            serde_json::to_value(kind).unwrap(),
            format!("custom:0x{tag:016x}")
        );
        assert_eq!(
            serde_json::to_value(NpakEntryKind::TileSet).unwrap(),
            "tile_set"
        );
    }
    for invalid in [
        "",
        ".vendor",
        "vendor.",
        "vendor..dialogue",
        "vendor dialogue",
        "vendor.\n",
        "vendor.台詞",
        "vendor/dialogue",
    ] {
        assert_eq!(NpakEntryKind::custom(invalid), Err(CustomEntryKindError));
    }
}

#[test]
fn checked_wire_encoding_requires_the_custom_bit() {
    assert_eq!(NpakEntryKind::Custom(1).checked_to_wire(), None);
    let tag = CUSTOM_TAG_BIT | 1;
    assert_eq!(NpakEntryKind::Custom(tag).checked_to_wire(), Some(tag));
}

#[test]
fn product_compression_has_feature_independent_cache_tags() {
    use crate::ProductCompression;

    assert_eq!(ProductCompression::default(), ProductCompression::Auto);
    assert_eq!(ProductCompression::Auto as u32, 0);
    assert_eq!(ProductCompression::None as u32, 1);
    assert_eq!(ProductCompression::Lz4 as u32, 2);
    assert_eq!(ProductCompression::Zstd as u32, 3);
}

#[test]
fn graphs_ai_and_video_require_import_before_delivery() {
    use crate::classification::*;
    for (suffix, importer, kind) in [
        ("ase", ASEPRITE_IMPORTER, NpakEntryKind::SpriteAnimation),
        (
            "aseprite",
            ASEPRITE_IMPORTER,
            NpakEntryKind::SpriteAnimation,
        ),
        (
            "aseprite.json",
            ASEPRITE_IMPORTER,
            NpakEntryKind::SpriteAnimation,
        ),
        ("spine.json", SPINE_IMPORTER, NpakEntryKind::Spine2d),
        ("skel", SPINE_IMPORTER, NpakEntryKind::Spine2d),
        ("tmx", TILED_IMPORTER, NpakEntryKind::TileSet),
        ("ai.ron", AI_IMPORTER, NpakEntryKind::AiBundle),
        ("gameplay.ron", GAMEPLAY_IMPORTER, NpakEntryKind::Gameplay),
        ("webm", VIDEO_IMPORTER, NpakEntryKind::Video),
        (
            "shadergraph.ron",
            SHADER_GRAPH_IMPORTER,
            NpakEntryKind::Shader3d,
        ),
        (
            "vfxgraph.ron",
            VFX_GRAPH_IMPORTER,
            NpakEntryKind::VfxEffect3d,
        ),
        (
            "compute.wesl",
            COMPUTE_SHADER_IMPORTER,
            NpakEntryKind::ComputeShader,
        ),
        (
            "compute.wgsl",
            COMPUTE_SHADER_IMPORTER,
            NpakEntryKind::ComputeShader,
        ),
    ] {
        let path = crate::AssetSourcePath::new(format!("fx/fire.{suffix}")).unwrap();
        assert_eq!(
            classify_authoring_suffix(&path),
            Some(SuffixClassification::Importer {
                suffix,
                importer,
                primary_kind: Some(kind)
            })
        );
        assert!(requires_cooked_importer(&path));
        assert_eq!(direct_source_kind(importer, &path), None);
    }
}

#[test]
fn map_companions_cannot_be_shipped_raw_or_selected_as_primary_products() {
    use crate::classification::*;
    for (suffix, importer) in [
        ("tsx", TILED_TILESET_IMPORTER),
        ("ldtkl", LDTK_LEVEL_IMPORTER),
    ] {
        let path = crate::AssetSourcePath::new(format!("maps/level.{suffix}")).unwrap();
        assert_eq!(
            classify_authoring_suffix(&path),
            Some(SuffixClassification::Importer {
                suffix,
                importer,
                primary_kind: None
            })
        );
        assert!(requires_cooked_importer(&path));
        assert_eq!(authoring_importer_primary_kind(importer), None);
    }
}

#[test]
fn spine_and_fret_atlases_have_distinct_roles() {
    use crate::classification::*;
    for (name, suffix, importer, primary_kind) in [
        ("hero.atlas", "atlas", "nara.spine2d-atlas", None),
        (
            "ui.atlas.json",
            "atlas.json",
            "nara.fret-atlas",
            Some(NpakEntryKind::FretAtlas),
        ),
    ] {
        let path = crate::AssetSourcePath::new(name).unwrap();
        assert_eq!(
            classify_authoring_suffix(&path),
            Some(SuffixClassification::Importer {
                suffix,
                importer,
                primary_kind
            })
        );
        assert!(requires_cooked_importer(&path));
    }
}
