use std::str;

use nara_animation::graph::{AnimationGraphSource, MAX_ANIMATION_GRAPH_SOURCE_BYTES};
use nara_animation::{MAX_PROPERTY_ANIMATION_SOURCE_BYTES, PropertyAnimationClip};
use nara_asset::{
    ANIMATION_GRAPH_EXTENSIONS, ANIMATION_GRAPH_IMPORTER, BAKED_SCENE_EXTENSIONS,
    BAKED_SCENE_IMPORTER, cooked::MAX_NPAK_ENTRY_BYTES,
};
use nara_asset::{
    AssetProductRef, FONT_EXTENSIONS, FONT_IMPORTER, ImportContext, ImportError, ImportedBundle,
    ImporterRegistry, MATERIAL_2D_EXTENSIONS, MATERIAL_2D_IMPORTER, PROPERTY_ANIMATION_EXTENSIONS,
    PROPERTY_ANIMATION_IMPORTER, SPRITE_ANIMATION_EXTENSIONS, SPRITE_ANIMATION_IMPORTER,
    TILESET_EXTENSIONS, TILESET_IMPORTER,
    cook::{register_hdr_image_importer, register_image_importer},
    register_raw_importer,
    tilemap::{MAX_TILESET_SOURCE_BYTES, TileSetAsset},
};
use nara_audio::{register_audio_importer, register_audio_mix_importer};
use nara_sprite_anim::MAX_SPRITE_ANIMATION_SOURCE_BYTES;

use nara_asset::cooked::NpakEntryKind;
use nara_render_data::Material2dData;
use nara_scene::cooked::CookedScene;
use nara_sprite_anim::SpriteAnimationSet;

#[path = "font_coverage.rs"]
mod font_coverage;
#[cfg(feature = "3d")]
mod material3d;
mod tabular;
mod video;

/// Capture provenance while the actual adapter is available. An ID alone cannot
/// distinguish a host override from a stock adapter in another feature profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::delivery) enum ImportOrigin {
    Builtin,
    External,
    Host,
}

pub(in crate::delivery) fn is_stock(
    adapter: &dyn nara_asset::AssetImporter,
) -> Result<bool, ImportError> {
    Ok(crate::delivery::stock_importers()?
        .get(adapter.id())
        .is_some_and(|stock| {
            stock.type_id() == adapter.type_id() && stock.version() == adapter.version()
        }))
}

impl ImportOrigin {
    pub(in crate::delivery) fn capture(
        adapter: &dyn nara_asset::AssetImporter,
        tools: &crate::external_importer::ToolRun,
    ) -> Result<Self, ImportError> {
        Ok(if tools.ids.contains(adapter.id()) {
            Self::External
        } else if is_stock(adapter)? {
            Self::Builtin
        } else {
            Self::Host
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::delivery) enum ImportMismatch {
    #[error("built-in importer '{0}' is unavailable")]
    Disabled(String),
    #[error("{0:?} importer '{1}' version changed")]
    Changed(ImportOrigin, String),
    #[error("missing {0:?} importer '{1}'")]
    Missing(ImportOrigin, String),
    #[error("importer registry failed: {0}")]
    Registry(#[from] ImportError),
}

pub(in crate::delivery) fn verify_importer(
    origin: ImportOrigin,
    id: &str,
    version: &str,
    tool: Option<&crate::external_importer::ExternalImporterFingerprint>,
    inspection: Option<&crate::source::Inspection>,
) -> Result<(), ImportMismatch> {
    let missing = || ImportMismatch::Missing(origin, id.into());
    let registered = inspection.and_then(|index| index.importers.get(id));
    if let Some(adapter) = registered
        && origin != ImportOrigin::External
        && !is_stock(adapter)?
    {
        return if origin == ImportOrigin::Host && version == adapter.version() {
            Ok(())
        } else {
            Err(ImportMismatch::Changed(origin, id.into()))
        };
    }
    let current = match origin {
        ImportOrigin::Builtin => {
            let Some(adapter) = crate::delivery::stock_importers()?.get(id) else {
                return Err(
                    if nara_asset::authoring_importer_primary_kind(id).is_some() {
                        ImportMismatch::Disabled(id.into())
                    } else {
                        missing()
                    },
                );
            };
            adapter.version()
        }
        ImportOrigin::External => {
            let fingerprint = &tool.ok_or_else(missing)?.cache_fingerprint;
            match registered {
                Some(adapter) if adapter.version() != fingerprint => {
                    return Err(ImportMismatch::Changed(origin, id.into()));
                }
                None if inspection.is_some_and(|index| !index.metadata_only) => {
                    return Err(missing());
                }
                _ => {}
            }
            fingerprint
        }
        ImportOrigin::Host => {
            // Offline archive readers have no host registry. Only a supplied override
            // can attest a host version. Never substitute a same-ID stock adapter.
            return if version.is_empty() {
                Err(missing())
            } else {
                Ok(())
            };
        }
    };
    if version != current {
        return Err(ImportMismatch::Changed(origin, id.into()));
    }
    Ok(())
}

pub(in crate::delivery) fn registry() -> Result<ImporterRegistry, ImportError> {
    let mut importers = ImporterRegistry::new();
    #[cfg(all(not(target_family = "wasm"), feature = "ai"))]
    crate::ai::register(&mut importers, crate::ai::AiCookMode::Shipping)?;
    #[cfg(feature = "gameplay")]
    register(
        &mut importers,
        nara_asset::GAMEPLAY_IMPORTER,
        nara_asset::GAMEPLAY_EXTENSIONS,
        "nara.gameplay.ngly.v1",
        nara_gameplay::MAX_GAMEPLAY_SOURCE_BYTES,
        NpakEntryKind::Gameplay,
        |bytes, _| {
            let cooked =
                nara_gameplay::cook::compile_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            Ok((cooked, Vec::new()))
        },
    )?;
    register_image_importer(&mut importers)?;
    register_hdr_image_importer(&mut importers)?;
    crate::import_2d::cook::register(&mut importers)?;
    register(
        &mut importers,
        BAKED_SCENE_IMPORTER,
        BAKED_SCENE_EXTENSIONS,
        crate::baked_scene::BAKED_SCENE_IMPORT_VERSION,
        MAX_NPAK_ENTRY_BYTES,
        NpakEntryKind::Scene,
        |bytes, _| {
            CookedScene::parse(bytes).map_err(ImportError::adapter)?;
            Ok((bytes.to_vec(), Vec::new()))
        },
    )?;
    nara_asset::heightfield::register_heightfield_importer(&mut importers)?;
    register(
        &mut importers,
        MATERIAL_2D_IMPORTER,
        MATERIAL_2D_EXTENSIONS,
        "nara.material-2d.nsmt.v1",
        64 * 1024,
        NpakEntryKind::Material2d,
        |bytes, _| {
            let material = Material2dData::from_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            Ok((material.encode_descriptor(), Vec::new()))
        },
    )?;
    #[cfg(feature = "2d")]
    nara_render_2d::material::register_wesl_importers(&mut importers)?;
    #[cfg(not(feature = "2d"))]
    {
        nara_render_frame::shader::register_post_process_wesl_importer(&mut importers)?;
        nara_render_frame::shader::register_compute_wesl_importer(&mut importers)?;
    }
    #[cfg(feature = "3d")]
    nara_pbr_shader::register_material_3d_wesl_importer(&mut importers)?;
    #[cfg(feature = "3d")]
    material3d::register(&mut importers)?;
    #[cfg(feature = "3d")]
    crate::graphs::register(&mut importers)?;
    nara_ui::authoring::register_fret_importers(&mut importers)?;
    #[cfg(feature = "2d")]
    nara_nav_bake::register_nav_2d_importer(&mut importers)?;
    #[cfg(feature = "3d")]
    nara_nav_bake::register_nav_3d_importer(&mut importers)?;
    register_audio_importer(&mut importers)?;
    video::register(&mut importers)?;
    register_audio_mix_importer(&mut importers)?;
    nara_content::loc::register_localization_importer(&mut importers)?;
    nara_content::table::register_data_table_importer(&mut importers)?;
    nara_narrative::register_dialogue_importer(&mut importers)?;
    nara_narrative::register_quest_importer(&mut importers)?;
    tabular::register(&mut importers)?;
    nara_animation::timeline::register_timeline_importer(&mut importers)?;
    nara_render_data::mesh2d::register_mesh2d_importer(&mut importers)?;
    register(
        &mut importers,
        FONT_IMPORTER,
        FONT_EXTENSIONS,
        "nara.font.sfnt.v1",
        nara_asset_formats::font::MAX_FONT_CONTAINER_BYTES,
        NpakEntryKind::Font,
        |bytes, _| {
            nara_asset_formats::font::FontContainer::validate_bytes(bytes)
                .map_err(ImportError::adapter)?;
            Ok((bytes.to_vec(), Vec::new()))
        },
    )?;
    register(
        &mut importers,
        TILESET_IMPORTER,
        TILESET_EXTENSIONS,
        "nara.tileset.ntls.v1",
        MAX_TILESET_SOURCE_BYTES,
        NpakEntryKind::TileSet,
        |bytes, _| {
            let tileset = TileSetAsset::from_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            Ok((
                tileset.encode_cooked().map_err(ImportError::adapter)?,
                tileset
                    .image_dependencies()
                    .into_iter()
                    .map(AssetProductRef::primary)
                    .collect(),
            ))
        },
    )?;
    register(
        &mut importers,
        SPRITE_ANIMATION_IMPORTER,
        SPRITE_ANIMATION_EXTENSIONS,
        "nara.sprite-animation.nsan.v1",
        MAX_SPRITE_ANIMATION_SOURCE_BYTES,
        NpakEntryKind::SpriteAnimation,
        |bytes, _| {
            let bytes = SpriteAnimationSet::from_ron(utf8(bytes)?)
                .and_then(|asset| asset.encode_cooked())
                .map_err(ImportError::adapter)?;
            Ok((bytes, Vec::new()))
        },
    )?;
    register(
        &mut importers,
        PROPERTY_ANIMATION_IMPORTER,
        PROPERTY_ANIMATION_EXTENSIONS,
        "nara.property-animation.npan.v1",
        MAX_PROPERTY_ANIMATION_SOURCE_BYTES,
        NpakEntryKind::PropertyAnimation,
        |bytes, _| {
            let bytes = PropertyAnimationClip::from_ron(utf8(bytes)?)
                .and_then(|asset| asset.encode_cooked())
                .map_err(ImportError::adapter)?;
            Ok((bytes, Vec::new()))
        },
    )?;
    register(
        &mut importers,
        ANIMATION_GRAPH_IMPORTER,
        ANIMATION_GRAPH_EXTENSIONS,
        "nara.animation-graph.nagr.v1",
        MAX_ANIMATION_GRAPH_SOURCE_BYTES,
        NpakEntryKind::AnimationGraph,
        |bytes, _| {
            let graph = AnimationGraphSource::from_ron(utf8(bytes)?)
                .and_then(AnimationGraphSource::cook)
                .map_err(ImportError::adapter)?;
            Ok((
                graph.encode_cooked().map_err(ImportError::adapter)?,
                graph.clip_dependencies().to_vec(),
            ))
        },
    )?;
    register_raw_importer(&mut importers)?;
    #[cfg(feature = "baozi-importer")]
    nara_import_baozi::register(&mut importers)?;
    Ok(importers)
}

fn register(
    registry: &mut ImporterRegistry,
    id: &'static str,
    extensions: &'static [&'static str],
    version: &'static str,
    limit: usize,
    kind: NpakEntryKind,
    convert: impl Fn(&[u8], &ImportContext<'_>) -> Result<(Vec<u8>, Vec<AssetProductRef>), ImportError>
    + Send
    + Sync
    + 'static,
) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        id,
        version,
        limit,
        extensions,
        move |bytes, ctx| {
            let (bytes, dependencies) = convert(bytes, ctx)?;
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                kind,
                bytes,
                dependencies,
            ))
        },
    )
}

fn utf8(bytes: &[u8]) -> Result<&str, ImportError> {
    str::from_utf8(bytes).map_err(ImportError::adapter)
}

#[test]
fn independent_registrations_match_by_implementation_and_version_only() {
    let independent = registry().unwrap();
    let tools = crate::external_importer::ToolRun::default();
    for id in [
        nara_asset::RAW_IMPORTER,
        #[cfg(feature = "ai")]
        nara_asset::AI_IMPORTER,
        #[cfg(feature = "baozi-importer")]
        nara_asset::MODEL_IMPORTER,
    ] {
        let adapter = independent.get(id).unwrap();
        assert_eq!(
            ImportOrigin::capture(adapter, &tools).unwrap(),
            ImportOrigin::Builtin
        );
        let mut host = ImporterRegistry::new();
        host.register_adapter(id, adapter.version(), |_, _| unreachable!())
            .unwrap();
        assert_eq!(
            ImportOrigin::capture(host.get(id).unwrap(), &tools).unwrap(),
            ImportOrigin::Host
        );
    }
}

#[cfg(all(test, feature = "2d", not(feature = "3d")))]
#[test]
fn flat_registry_excludes_graph_importers() {
    let registry = registry().unwrap();
    for id in [
        nara_asset::SHADER_GRAPH_IMPORTER,
        nara_asset::VFX_GRAPH_IMPORTER,
    ] {
        assert!(registry.get(id).is_none());
    }
}
