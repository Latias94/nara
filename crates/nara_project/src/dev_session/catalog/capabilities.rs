use nara_asset_core::AssetSourcePath;
use nara_asset_core::classification::*;
use serde_json::{Value, json};

// The classifier exports importer extension sets. Its ambiguous and explicit-only
// lists are private. The workspace test compares the complete table in both directions.
const SUFFIXES: &[&[&str]] = &[
    IMAGE_EXTENSIONS,
    HDR_IMAGE_EXTENSIONS,
    AUDIO_EXTENSIONS,
    AUDIO_MIX_EXTENSIONS,
    FONT_EXTENSIONS,
    SCENE_EXTENSIONS,
    BAKED_SCENE_EXTENSIONS,
    PREFAB_EXTENSIONS,
    MODEL_EXTENSIONS,
    MATERIAL_2D_EXTENSIONS,
    MATERIAL_3D_EXTENSIONS,
    TILESET_EXTENSIONS,
    ASEPRITE_EXTENSIONS,
    SPINE_EXTENSIONS,
    SPINE_ATLAS_EXTENSIONS,
    TILED_EXTENSIONS,
    TILED_TILESET_EXTENSIONS,
    LDTK_LEVEL_EXTENSIONS,
    LDTK_EXTENSIONS,
    MESH_2D_EXTENSIONS,
    SPRITE_ANIMATION_EXTENSIONS,
    PROPERTY_ANIMATION_EXTENSIONS,
    ANIMATION_GRAPH_EXTENSIONS,
    GAMEPLAY_EXTENSIONS,
    AI_EXTENSIONS,
    TIMELINE_EXTENSIONS,
    LOCALIZATION_EXTENSIONS,
    DATA_TABLE_EXTENSIONS,
    DIALOGUE_EXTENSIONS,
    VIDEO_EXTENSIONS,
    QUEST_EXTENSIONS,
    NAV_MESH_2D_EXTENSIONS,
    NAV_MESH_3D_EXTENSIONS,
    HEIGHTFIELD_EXTENSIONS,
    SHADER_2D_EXTENSIONS,
    SHADER_3D_EXTENSIONS,
    SHADER_GRAPH_EXTENSIONS,
    VFX_GRAPH_EXTENSIONS,
    POST_PROCESS_SHADER_EXTENSIONS,
    COMPUTE_SHADER_EXTENSIONS,
    SHADER_LIB_EXTENSIONS,
    FRET_DOCUMENT_EXTENSIONS,
    FRET_ATLAS_EXTENSIONS,
    FRET_SHADER_EXTENSIONS,
    RAW_EXTENSIONS,
    &[
        "po", "csv", "ron", "meta", "ktx2", "mp3", "flac", "fbx", "blend", "psd",
    ],
];

fn describe(ext: &str) -> Option<Value> {
    let path = AssetSourcePath::new(format!("sample.{ext}")).ok()?;
    let rule = classify_authoring_filename(path.as_str())?;
    let mut item = json!({"suffix":format!(".{}",rule.suffix()),"supported":false,
        "requires_meta":false,"requires_cooked_importer":requires_cooked_importer(&path)});
    match rule {
        SuffixClassification::Importer { importer, .. } => {
            let direct = direct_source_kind(importer, &path);
            let product = authoring_importer_primary_kind(importer);
            item["supported"] = json!(true);
            item["importer"] = json!(importer);
            item["primary_kind"] = json!(product.map(|k| format!("{k:?}")));
            item["direct_source_kind"] = json!(direct.map(|k| format!("{k:?}")));
            item["delivery"] = json!(if product.is_none() {
                "library"
            } else if direct.is_some() {
                "direct-and-cooked"
            } else {
                "import-only"
            });
            match importer {
                MODEL_IMPORTER => item["requires_feature"] = json!("nara_cook/baozi-importer"),
                GAMEPLAY_IMPORTER => item["requires_feature"] = json!("nara_cook/gameplay"),
                AI_IMPORTER => item["requires_feature"] = json!("nara_cook/ai"),
                SHADER_GRAPH_IMPORTER | VFX_GRAPH_IMPORTER => {
                    item["requires_feature"] = json!("nara_cook/3d")
                }
                SHADER_LIB_IMPORTER => {
                    item["note"] = json!(
                        "Import from a role-qualified entry module. No standalone shader product."
                    )
                }
                _ => (),
            }
        }
        SuffixClassification::RequiresExplicitMeta { reason, .. } => {
            item["requires_meta"] = json!(true);
            item["delivery"] = json!("explicit-meta");
            item["note"] = json!(format!("{reason}. Choose an importer in a .meta sidecar."));
        }
        SuffixClassification::UnsupportedDiscovery { suffix } => {
            item["delivery"] = json!("unsupported");
            if suffix == "ktx2" {
                item["builtin_decoder"] = json!(false);
                item["note"] = json!(
                    "Editor preview only. Supply a custom KTX2 importer and explicit .meta sidecar for Cook. The built-in image importer decodes PNG, JPEG, and WebP."
                );
            }
        }
    }
    Some(item)
}

#[test]
fn gameplay_authoring_is_import_only() {
    let item = describe("gameplay.ron").unwrap();
    assert_eq!(item["importer"], GAMEPLAY_IMPORTER);
    assert_eq!(item["primary_kind"], "Gameplay");
    assert_eq!(item["delivery"], "import-only");
    assert_eq!(item["requires_cooked_importer"], true);
    assert_eq!(item["requires_feature"], "nara_cook/gameplay");
}

#[test]
fn ai_authoring_requires_the_cook_feature() {
    let item = items()
        .into_iter()
        .find(|item| item["suffix"] == ".ai.ron")
        .unwrap();
    assert_eq!(item["importer"], AI_IMPORTER);
    assert_eq!(item["requires_feature"].as_str(), Some("nara_cook/ai"));
}

pub(super) fn items() -> Vec<Value> {
    SUFFIXES
        .iter()
        .flat_map(|group| group.iter())
        .filter_map(|ext| describe(ext))
        .collect()
}
