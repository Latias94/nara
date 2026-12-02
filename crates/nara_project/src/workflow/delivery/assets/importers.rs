use std::str;

use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    cook::{IMAGE_IMPORTER_VERSION, cook_png},
    cooked::MAX_NPAK_ENTRY_BYTES,
    tilemap::{MAX_TILESET_SOURCE_BYTES, TileSetAsset},
};
use nara_audio::{NAUD_HEADER_BYTES, cook_audio};
use nara_core::Vec4;
use nara_render_2d::animation::MAX_SPRITE_ANIMATION_SOURCE_BYTES;
use nara_scene::animation::{MAX_PROPERTY_ANIMATION_SOURCE_BYTES, PropertyAnimationClip};

use super::*;

pub(in crate::workflow::delivery) fn registry() -> Result<ImporterRegistry, ImportError> {
    let mut importers = ImporterRegistry::new();
    register(
        &mut importers,
        IMAGE,
        IMAGE_IMPORTER_VERSION,
        16 * 1024 * 1024,
        NpakEntryKind::Image,
        |bytes, ctx| {
            Ok((
                cook_png(bytes, ctx.meta()).map_err(ImportError::adapter)?,
                Vec::new(),
            ))
        },
    )?;
    register(
        &mut importers,
        MATERIAL,
        "nara.material.nsmt.v1",
        64 * 1024,
        NpakEntryKind::Material,
        |bytes, _| {
            let material =
                SpriteMaterialAsset::from_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            Ok((
                material.to_cooked().to_vec(),
                vec![AssetProductRef::primary(material.shader())],
            ))
        },
    )?;
    register(
        &mut importers,
        SHADER,
        "nara.shader.sprite-wgsl.v1",
        1024 * 1024,
        NpakEntryKind::Shader,
        |bytes, ctx| {
            let shader = utf8(bytes)?;
            SpriteMaterialAsset::new(ctx.source_id(), Vec4::ONE)
                .and_then(|material| material.bind(shader))
                .map_err(ImportError::adapter)?;
            Ok((bytes.to_vec(), Vec::new()))
        },
    )?;
    nara_render_2d::material::register_wesl_importers(&mut importers)?;
    nara_ui::authoring::register_fret_importers(&mut importers)?;
    nara_nav::bake::register_nav_importers(&mut importers)?;
    register(
        &mut importers,
        AUDIO,
        "nara.audio.naud.v1",
        MAX_NPAK_ENTRY_BYTES - NAUD_HEADER_BYTES,
        NpakEntryKind::Audio,
        |bytes, _| Ok((cook_audio(bytes).map_err(ImportError::adapter)?, Vec::new())),
    )?;
    register(
        &mut importers,
        FONT,
        "nara.font.sfnt.v1",
        nara_ui::MAX_FONT_CONTAINER_BYTES,
        NpakEntryKind::Font,
        |bytes, _| {
            nara_ui::FontFace::validate_bytes(bytes, 0).map_err(ImportError::adapter)?;
            Ok((bytes.to_vec(), Vec::new()))
        },
    )?;
    register(
        &mut importers,
        TILESET,
        "nara.tileset.ntls.v1",
        MAX_TILESET_SOURCE_BYTES,
        NpakEntryKind::TileSet,
        |bytes, _| {
            let tileset = TileSetAsset::from_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            Ok((
                tileset.encode_cooked().map_err(ImportError::adapter)?,
                vec![AssetProductRef::primary(tileset.image)],
            ))
        },
    )?;
    register(
        &mut importers,
        SPRITE_ANIMATION,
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
        PROPERTY_ANIMATION,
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
        RAW,
        "nara.raw.v1",
        MAX_NPAK_ENTRY_BYTES,
        NpakEntryKind::Raw,
        |bytes, _| Ok((bytes.to_vec(), Vec::new())),
    )?;
    #[cfg(feature = "baozi-importer")]
    nara_import_baozi::register(&mut importers)?;
    Ok(importers)
}

fn register(
    registry: &mut ImporterRegistry,
    id: &'static str,
    version: &'static str,
    limit: usize,
    kind: NpakEntryKind,
    convert: impl Fn(&[u8], &ImportContext<'_>) -> Result<(Vec<u8>, Vec<AssetProductRef>), ImportError>
    + Send
    + Sync
    + 'static,
) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter(id, version, limit, move |bytes, ctx| {
        let (bytes, dependencies) = convert(bytes, ctx)?;
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            kind,
            bytes,
            dependencies,
        ))
    })
}

fn utf8(bytes: &[u8]) -> Result<&str, ImportError> {
    str::from_utf8(bytes).map_err(ImportError::adapter)
}
