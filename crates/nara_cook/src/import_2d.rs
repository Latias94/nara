//! Bounded import of embedded 2D authoring data. The standalone parsers never open paths.
//! Project Cook resolves image references through the scoped project catalogue.
//!
//! Project Cook discovers Aseprite and, with 2d enabled, maps without explicit
//! delivery roots. Aseprite publishes a sprite animation and a named `atlas`
//! product (NUIA). Native sheets add embedded image products for albedo, normal,
//! emissive and mask channels. Maps publish the first tileset as primary, additional
//! tilesets by Tiled index or LDtk UID and a named `tilemap` scene (NSCN).
//! Use `AssetProductRef::named` with the source UUID to select either auxiliary product.
//! Map scenes derive entity identities from stable Tiled layer/object IDs and LDtk
//! layer/entity `iid`s, apply Y-up layer offsets and visibility policies, and optionally
//! lower configured spawns, triggers, blockers, and LDtk IntGrid collision spans via
//! [`MapImportSemanticConfig`]. Default `.meta` `settings: ()` keeps visual-only output
//! while reporting unmapped gameplay items.
//!
//! Maps admit 8 MiB and 524,288 values. Aseprite admits four times these limits. Each grid admits at most
//! 262,144 cells and dimensions up to 16,384. No allocation is sized from declared
//! dimensions or tile counts until their geometry has been validated.

use nara_asset::{
    image::SamplerDescriptor,
    tilemap::{MAX_TILESET_TILES, TileAtlasLayout, TileDefinition, TileSetAsset, TileSetMaps},
};
use nara_core::{AssetId, Vec2};
use nara_sprite_anim::{ClipError, MAX_CLIPS, MAX_TOTAL_FRAMES};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use std::fmt;

mod aseprite;
#[cfg(feature = "2d")]
mod aseprite_binary;
#[cfg(feature = "delivery")]
pub(crate) mod cook;
mod ids;
mod ldtk;
mod ldtk_external;
mod semantic;
#[cfg(feature = "2d")]
mod tile_scene;
mod tiled;
#[cfg(feature = "2d")]
mod tmx;
#[cfg(feature = "2d")]
mod zlib;
pub use aseprite::*;
#[cfg(feature = "2d")]
pub use aseprite_binary::*;
pub use ldtk::*;
pub use ldtk_external::*;
pub use semantic::*;
#[cfg(feature = "2d")]
pub use tile_scene::{LoweredMapScene, lower_ldtk_scene, lower_tiled_scene};
pub use tiled::*;
#[cfg(feature = "2d")]
pub use tmx::*;

// Keep the same portable path budget for TSX, external LDtk levels and image references.
const MAX_REFERENCE_BYTES: usize = 4096;

/// Resolve an atlas reference relative to its source without leaving the asset root.
pub fn resolve_image_path(entry: &str, image: &str) -> Result<nara_asset::AssetSourcePath, String> {
    use nara_asset::AssetSourcePath;
    use nara_core::vfs::VfsPath;
    if entry.len() > MAX_REFERENCE_BYTES || image.len() > MAX_REFERENCE_BYTES {
        return Err("2D dependency path exceeds byte limit".into());
    }
    let invalid = || format!("invalid or out-of-root image path '{image}'");
    if !entry.is_empty() {
        VfsPath::new(entry).map_err(|_| invalid())?;
    }
    if matches!(image.rsplit('/').next(), Some("" | "." | "..")) {
        return Err(invalid());
    }
    let parent = entry.rsplit_once('/').map_or("", |(parent, _)| parent);
    let mut parts: Vec<_> = parent.split_terminator('/').collect();
    for part in image.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop().ok_or_else(invalid)?;
            }
            _ => {
                VfsPath::new(part).map_err(|_| invalid())?;
                parts.push(part);
            }
        }
    }
    let resolved = parts.join("/");
    if resolved.len() > MAX_REFERENCE_BYTES {
        return Err(invalid());
    }
    AssetSourcePath::new(resolved).map_err(|_| invalid())
}

impl ImportedTiledMap {
    /// A primary TileSet product can refer to exactly one embedded atlas.
    pub fn atlas(&self) -> Result<(&TiledTilesetDef, &str), Import2dError> {
        let [set] = self.tilesets.as_slice() else {
            return Err(Invalid("Tiled Cook requires one embedded atlas tileset"));
        };
        Ok((
            set,
            set.image
                .as_deref()
                .ok_or(Invalid("missing Tiled tileset image"))?,
        ))
    }
}

impl ImportedLdtkProject {
    pub fn atlas(&self) -> Result<(&LdtkTilesetDef, &str), Import2dError> {
        let [set] = self.tilesets.as_slice() else {
            return Err(Invalid("LDtk Cook requires one atlas tileset"));
        };
        Ok((
            set,
            set.rel_path
                .as_deref()
                .ok_or(Invalid("missing LDtk tileset relPath"))?,
        ))
    }
}

pub const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ELEMENTS: usize = 524_288;
pub const MAX_CELLS: usize = 262_144;
pub const MAX_SIDE: u32 = nara_asset::image::MAX_IMPORT_DIMENSION;

#[derive(Debug, thiserror::Error)]
pub enum Import2dError {
    #[error("cannot read 2D dependency '{path}': {source}")]
    Dependency {
        path: String,
        source: std::io::Error,
    },
    #[cfg(feature = "2d")]
    #[error("invalid Tiled XML: {0}")]
    Xml(#[from] quick_xml::Error),
    #[cfg(feature = "2d")]
    #[error("invalid base64 tile data: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("JSON source exceeds the format byte limit")]
    SourceTooLarge,
    #[error("invalid authoring JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid 2D data: {0}")]
    Invalid(&'static str),
    #[error("invalid {format} layer id on '{layer}': {reason}")]
    InvalidLayerId {
        format: &'static str,
        layer: String,
        reason: &'static str,
    },
    #[error("missing stable {format} layer id on '{layer}'")]
    MissingLayerId { format: &'static str, layer: String },
    #[error("duplicate {format} layer id '{id}' on '{layer}'")]
    DuplicateLayerId {
        format: &'static str,
        id: String,
        layer: String,
    },
    #[error("invalid {format} object id in layer '{layer}': {reason}")]
    InvalidObjectId {
        format: &'static str,
        layer: String,
        reason: &'static str,
    },
    #[error("missing stable {format} object id for '{item}' in layer '{layer}'")]
    MissingObjectId {
        format: &'static str,
        layer: String,
        item: String,
    },
    #[error("duplicate {format} object id '{id}' in layer '{layer}'")]
    DuplicateObjectId {
        format: &'static str,
        id: String,
        layer: String,
    },
    #[error(
        "strict map import rejected {} unmapped semantic item(s): {report}",
        report.unmapped.len()
    )]
    UnmappedSemantics {
        report: Box<MapImportSemanticReport>,
    },
    #[error(transparent)]
    Animation(#[from] ClipError),
}

use Import2dError::Invalid;

// One budget covers the root and every external level, including ignored fields.
struct JsonBudget {
    bytes: usize,
    elements: usize,
}

impl JsonBudget {
    fn map() -> Self {
        Self {
            bytes: MAX_SOURCE_BYTES,
            elements: MAX_ELEMENTS,
        }
    }

    fn parse<'de, T: Deserialize<'de>>(&mut self, bytes: &'de [u8]) -> Result<T, Import2dError> {
        self.check(bytes)?;
        Ok(serde_json::from_slice(bytes)?)
    }

    fn check(&mut self, bytes: &[u8]) -> Result<(), Import2dError> {
        self.bytes = self
            .bytes
            .checked_sub(bytes.len())
            .ok_or(Import2dError::SourceTooLarge)?;
        let mut parser = serde_json::Deserializer::from_slice(bytes);
        Budget {
            remaining: &mut self.elements,
            limit: MAX_CELLS,
            depth: 0,
        }
        .deserialize(&mut parser)?;
        parser.end()?;
        Ok(())
    }
}

// Count the complete tree (including ignored fields and arbitrary entity values) before
// allocating collections. This also bounds many individually small nested arrays.
struct Budget<'a> {
    remaining: &'a mut usize,
    limit: usize,
    depth: u8,
}

impl<'de> DeserializeSeed<'de> for Budget<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        if self.depth > 48 {
            return Err(de::Error::custom("JSON nesting limit exceeded"));
        }
        *self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| de::Error::custom("JSON element budget exceeded"))?;
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Budget<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("bounded JSON")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut count = 0;
        while seq
            .next_element_seed(Budget {
                remaining: self.remaining,
                limit: MAX_CELLS,
                depth: self.depth + 1,
            })?
            .is_some()
        {
            count += 1;
            if count > self.limit {
                return Err(de::Error::custom("array length limit exceeded"));
            }
        }
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut count = 0;
        while let Some(key) = map.next_key::<String>()? {
            count += 1;
            if count > self.limit || key.len() > 4096 {
                return Err(de::Error::custom("object limit exceeded"));
            }
            let limit = match key.as_str() {
                "frames" => MAX_TOTAL_FRAMES,
                "frameTags" => MAX_CLIPS,
                "layers" | "layerInstances" | "tilesets" | "levels" | "properties"
                | "fieldInstances" => 1024,
                "slices" | "keys" => 4096,
                "objects" | "entityInstances" => 16_384,
                _ => MAX_CELLS,
            };
            map.next_value_seed(Budget {
                remaining: self.remaining,
                limit,
                depth: self.depth + 1,
            })?;
        }
        Ok(())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
}

fn parse<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T, Import2dError> {
    JsonBudget::map().parse(bytes)
}

const fn default_true() -> bool {
    true
}

const fn default_opacity() -> f32 {
    1.0
}

fn dimensions(w: u32, h: u32) -> Result<(), Import2dError> {
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
        return Err(Invalid("dimensions outside 1..=16384"));
    }
    Ok(())
}

fn cells(w: u32, h: u32) -> Result<usize, Import2dError> {
    dimensions(w, h)?;
    if (w * h) as usize > MAX_CELLS {
        return Err(Invalid("layer exceeds cell budget"));
    }
    Ok((w * h) as usize)
}

/// Optional relative image paths for a tileset's companion surface maps.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TilesetCompanionMapPaths {
    pub normal_map: Option<String>,
    pub specular_roughness_map: Option<String>,
    pub mask_map: Option<String>,
}

impl TilesetCompanionMapPaths {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.normal_map.is_none()
            && self.specular_roughness_map.is_none()
            && self.mask_map.is_none()
    }

    /// Merges per-slot overrides (`overrides` wins per slot when `Some`).
    #[must_use]
    pub fn with_overrides(&self, overrides: &Self) -> Self {
        Self {
            normal_map: overrides
                .normal_map
                .clone()
                .or_else(|| self.normal_map.clone()),
            specular_roughness_map: overrides
                .specular_roughness_map
                .clone()
                .or_else(|| self.specular_roughness_map.clone()),
            mask_map: overrides.mask_map.clone().or_else(|| self.mask_map.clone()),
        }
    }

    /// Validates that every configured relative path is non-empty.
    pub fn validate(&self) -> Result<(), Import2dError> {
        for path in self.iter() {
            if path.trim().is_empty() {
                return Err(Invalid("companion surface map path must be non-empty"));
            }
        }
        Ok(())
    }

    /// Iterates configured companion paths in deterministic slot order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        [
            self.normal_map.as_deref(),
            self.specular_roughness_map.as_deref(),
            self.mask_map.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    /// Resolves every configured companion path into a [`TileSetMaps`].
    pub fn resolve_maps<E>(
        &self,
        mut resolve: impl FnMut(&str) -> Result<AssetId, E>,
    ) -> Result<TileSetMaps, E> {
        Ok(TileSetMaps {
            normal_map: self.normal_map.as_deref().map(&mut resolve).transpose()?,
            specular_roughness_map: self
                .specular_roughness_map
                .as_deref()
                .map(&mut resolve)
                .transpose()?,
            mask_map: self.mask_map.as_deref().map(&mut resolve).transpose()?,
        })
    }
}

/// Regular grid geometry shared by embedded Tiled and LDtk tilesets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilesetGrid {
    pub tile_size: [u32; 2],
    pub columns: u32,
    pub rows: u32,
    pub tile_count: u32,
    pub margin: u32,
    pub spacing: u32,
}

impl TilesetGrid {
    #[cfg(feature = "2d")]
    fn charge_definitions(&self, remaining: &mut usize) -> Result<(), nara_asset::ImportError> {
        *remaining = remaining
            .checked_sub(self.tile_count as usize)
            .ok_or_else(|| {
                nara_asset::ImportError::adapter("map exceeds tile definition budget")
            })?;
        Ok(())
    }

    fn layout(&self) -> Result<TileAtlasLayout, Import2dError> {
        let [w, h] = self.tile_size;
        dimensions(w, h)?;
        dimensions(self.columns, self.rows)?;
        if self.margin > MAX_SIDE
            || self.spacing > MAX_SIDE
            || self.tile_count == 0
            || self.tile_count as usize > MAX_TILESET_TILES
            || self.tile_count > self.columns * self.rows
        {
            return Err(Invalid("tileset geometry or tile count"));
        }
        let layout = TileAtlasLayout::new(Vec2::new(w as f32, h as f32), self.columns, self.rows)
            .and_then(|v| v.try_with_margin(Vec2::splat(self.margin as f32)))
            .and_then(|v| v.try_with_spacing(Vec2::splat(self.spacing as f32)))
            .filter(|v| v.atlas_size().max_element() <= MAX_SIDE as f32)
            .ok_or(Invalid("invalid or oversized tile atlas"))?;
        Ok(layout)
    }
    fn asset_with_maps(
        &self,
        image: AssetId,
        maps: TileSetMaps,
    ) -> Result<TileSetAsset, Import2dError> {
        let layout = self.layout()?;
        Ok(TileSetAsset {
            auto_layers: vec![],
            animations: Vec::new(),
            image,
            maps,
            layout,
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            tiles: vec![TileDefinition::default(); self.tile_count as usize],
            terrains: Vec::new(),
            rules: Vec::new(),
        })
    }
}

/// Source preview preserves the intrinsic names that UUIDv5 product keys cannot recover.
pub struct SourceProducts {
    pub bundle: nara_asset::ImportedBundle,
    pub names: std::collections::BTreeMap<nara_asset::AssetProductRef, String>,
}

/// Tile set preview can operate on an unfinished map without stable scene entity IDs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PreviewSelection {
    All,
    Tilesets,
}

/// Run the same bounded stock adapter as Cook, without publishing files or invoking tools.
pub fn preview_products(
    bytes: &[u8],
    ctx: &nara_asset::ImportContext<'_>,
    selection: PreviewSelection,
) -> Result<SourceProducts, nara_asset::ImportError> {
    #[cfg(feature = "delivery")]
    if let Some(format) = cook::Format::for_id(ctx.meta().importer()) {
        use nara_asset::AssetImporter;
        if bytes.len() > format.source_limit() {
            return Err(nara_asset::ImportError::SourceTooLarge {
                actual: bytes.len(),
                limit: format.source_limit(),
            });
        }
        return format.products(bytes, ctx, selection);
    }
    let _ = (bytes, selection);
    Err(nara_asset::ImportError::UnknownImporter(
        ctx.meta().importer().into(),
    ))
}

#[cfg(feature = "2d")]
fn tileset_key(
    id: AssetId,
    index: usize,
    uid: Option<u32>,
) -> (nara_asset::AssetProductRef, Option<String>) {
    use nara_asset::AssetProductRef;
    if index == 0 {
        return (AssetProductRef::primary(id), None);
    }
    let name = format!("tileset_{}", uid.map_or(index, |uid| uid as usize));
    (
        AssetProductRef::named(id, &name).expect("nonempty tileset key"),
        Some(name),
    )
}

/// The standalone schema-only host can still read JSON exports.
pub const HAS_SOURCE_IMPORTERS: bool = cfg!(feature = "2d");

pub fn preview_animation(
    path: &str,
    bytes: &[u8],
) -> Result<nara_sprite_anim::SpriteAnimationSet, nara_asset::ImportError> {
    use nara_asset::{ImportError, SuffixClassification};
    if matches!(
        nara_asset::classify_authoring_filename(path),
        Some(SuffixClassification::Importer {
            suffix: "ase" | "aseprite",
            ..
        })
    ) {
        #[cfg(feature = "2d")]
        return cook::pack_binary(bytes).map(|(_, _, set)| set);
        #[cfg(not(feature = "2d"))]
        return Err(ImportError::adapter(
            "binary Aseprite requires the 2d feature",
        ));
    }
    import_aseprite_json(bytes)
        .map(|sheet| sheet.animation)
        .map_err(ImportError::adapter)
}

impl SourceProducts {
    /// Expected kind for an intrinsic 2D selector. Availability is checked against the bundle.
    pub fn named_kind(&self, name: &str) -> Option<nara_asset::NpakEntryKind> {
        use nara_asset::NpakEntryKind as Kind;
        let key = nara_asset::AssetProductRef::named(self.bundle.source_id(), name)?;
        if self.names.get(&key)? != name {
            return None;
        }
        Some(match name {
            "sheet" | "sheet_normal" | "sheet_emissive" | "sheet_mask" => Kind::Image,
            "atlas" => Kind::FretAtlas,
            "tilemap" => Kind::Scene,
            name if name.starts_with("tileset_") => Kind::TileSet,
            _ => return None,
        })
    }
}
#[cfg(test)]
#[path = "../tests/unit/import_2d.rs"]
mod tests;

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    fn file_references_require_a_portable_entry_and_a_file_name() {
        let entry = "maps/sub/map.tmj";
        assert_eq!(
            resolve_image_path(entry, ".././art/sheet.png")
                .unwrap()
                .as_str(),
            "maps/art/sheet.png"
        );
        for path in [
            ".",
            "..",
            "tiles/.",
            "tiles/..",
            "../art/",
            "aux.png",
            "../../../x",
        ] {
            assert!(resolve_image_path(entry, path).is_err(), "{path}");
        }
        assert!(resolve_image_path("con/map.tmj", "a.png").is_err());
        let file = "x".repeat(MAX_REFERENCE_BYTES);
        assert!(resolve_image_path("", &file).is_ok());
        assert!(resolve_image_path(entry, &file).is_err());
        assert!(resolve_image_path("", &format!("{file}x")).is_err());
    }

    #[test]
    fn external_level_directory_does_not_reach_the_reader() {
        let input =
            br#"{"defs":{"tilesets":[]},"levels":[{"iid":"a","externalRelPath":"levels/."}]}"#;
        assert!(matches!(
            import_ldtk_project_with_externals(input, &mut |_| panic!(
                "unexpected dependency read"
            )),
            Err(Invalid("invalid LDtk external path"))
        ));
    }

    #[test]
    fn ignored_json_values_count_across_documents() {
        let mut budget = JsonBudget {
            bytes: 100,
            elements: 4,
        };
        budget
            .parse::<serde_json::Value>(br#"{"ignored":[1]}"#)
            .unwrap();
        assert_eq!(budget.elements, 1);
        assert!(matches!(
            budget.parse::<serde_json::Value>(b"[1]"),
            Err(Import2dError::Json(_))
        ));
    }
}
