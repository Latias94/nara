use std::{fmt, marker::PhantomData};

use nara_core::Vec2;
use serde::{
    Deserialize, Deserializer,
    de::{Error, SeqAccess, Visitor},
};

use crate::image::SamplerDescriptor;

use super::{
    MAX_TILE_AUTO_LAYERS, MAX_TILE_RULE_CANDIDATES, MAX_TILESET_RULES, MAX_TILESET_SOURCE_BYTES,
    MAX_TILESET_TERRAINS, MAX_TILESET_TILES, TileAtlasLayout, TileAutotileRule, TileDefinition,
    TileRuleCandidate, TileSetAsset, TileSetAssetError, TileSetMaps, TileTerrain,
    validate_layout_and_count,
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TileSetMapsSource {
    normal_map: Option<String>,
    specular_roughness_map: Option<String>,
    mask_map: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename = "TileSet", deny_unknown_fields)]
struct TileSetSource {
    image: String,
    #[serde(default)]
    maps: TileSetMapsSource,
    #[serde(with = "TileAtlasSource")]
    layout: TileAtlasLayout,
    #[serde(default)]
    sampler: SamplerDescriptor,
    #[serde(deserialize_with = "read_tiles")]
    tiles: Vec<TileDefinition>,
    #[serde(
        default,
        deserialize_with = "bounded_list::<_, _, MAX_TILESET_TERRAINS>"
    )]
    terrains: Vec<TileTerrain>,
    #[serde(
        default,
        deserialize_with = "bounded_list::<_, _, MAX_TILE_AUTO_LAYERS>"
    )]
    auto_layers: Vec<super::TileAutoLayerDef>,
    #[serde(default, deserialize_with = "bounded_list::<_, _, MAX_TILESET_RULES>")]
    rules: Vec<TileAutotileRule>,
    #[serde(default, deserialize_with = "bounded_list::<_, _, MAX_TILESET_TILES>")]
    animations: Vec<super::TileAnimationSequence>,
}

#[derive(Deserialize)]
#[serde(
    remote = "TileAtlasLayout",
    rename = "TileAtlasLayout",
    deny_unknown_fields
)]
struct TileAtlasSource {
    tile_size: Vec2,
    columns: u32,
    rows: u32,
    #[serde(default)]
    margin: Vec2,
    #[serde(default)]
    spacing: Vec2,
}

impl TileSetAsset {
    /// Parses a bounded `.tileset.ron` document with a quoted image UUID.
    /// The atlas margin and spacing default to zero and the sampler defaults to linear clamp.
    pub fn from_ron(source: &str) -> Result<Self, TileSetAssetError> {
        validate_source_len(source.len())?;
        let source: TileSetSource = ron::from_str(source)?;
        validate_layout_and_count(&source.layout, source.tiles.len())?;
        let maps = TileSetMaps {
            normal_map: source
                .maps
                .normal_map
                .as_deref()
                .map(str::parse)
                .transpose()?,
            specular_roughness_map: source
                .maps
                .specular_roughness_map
                .as_deref()
                .map(str::parse)
                .transpose()?,
            mask_map: source
                .maps
                .mask_map
                .as_deref()
                .map(str::parse)
                .transpose()?,
        };
        let mut asset = Self {
            image: source.image.parse()?,
            maps,
            layout: source.layout,
            animations: source.animations,
            sampler: source.sampler,
            tiles: source.tiles,
            terrains: source.terrains,
            auto_layers: source.auto_layers,
            rules: source.rules,
        };
        super::validate_tile_animations(&asset.animations, asset.tiles.len())?;

        asset.validate_rule_data()?;
        if asset.canonical_rule_order() {
            asset.rules.sort_by_key(TileAutotileRule::order);
        }
        Ok(asset)
    }
}

pub fn validate_source_len(len: usize) -> Result<(), TileSetAssetError> {
    if len > MAX_TILESET_SOURCE_BYTES {
        return Err(TileSetAssetError::SourceTooLarge);
    }
    Ok(())
}

fn read_tiles<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<TileDefinition>, D::Error> {
    struct Tiles;

    impl<'de> Visitor<'de> for Tiles {
        type Value = Vec<TileDefinition>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "a list of at most {MAX_TILESET_TILES} tile definitions"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let mut tiles = Vec::new();
            while let Some(tile) = sequence.next_element()? {
                if tiles.len() == MAX_TILESET_TILES {
                    return Err(A::Error::custom(TileSetAssetError::TooManyTiles {
                        count: MAX_TILESET_TILES + 1,
                    }));
                }
                tiles.try_reserve(1).map_err(A::Error::custom)?;
                tiles.push(tile);
            }
            Ok(tiles)
        }
    }

    deserializer.deserialize_seq(Tiles)
}

pub(super) fn read_candidates<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TileRuleCandidate>, D::Error> {
    bounded_list::<_, _, MAX_TILE_RULE_CANDIDATES>(deserializer)
}

pub(super) fn bounded_list<'de, D: Deserializer<'de>, T: Deserialize<'de>, const LIMIT: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    struct List<T, const LIMIT: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const LIMIT: usize> Visitor<'de> for List<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a list of at most {LIMIT} entries")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Vec<T>, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = sequence.next_element()? {
                if values.len() == LIMIT {
                    return Err(A::Error::invalid_length(LIMIT + 1, &self));
                }
                values.try_reserve(1).map_err(A::Error::custom)?;
                values.push(value);
            }
            Ok(values)
        }
    }

    deserializer.deserialize_seq(List::<T, LIMIT>(PhantomData))
}
