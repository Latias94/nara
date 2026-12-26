use nara_core::wire::{ByteReader, WireError};
use nara_core::{AssetId, Vec2};
use uuid::Uuid;

use crate::image::{AddressMode, AnisotropyClamp, FilterMode, MipmapFilterMode, SamplerDescriptor};

use super::{
    TileAtlasLayout, TileDefinition, TileSetAsset, TileSetAssetError, TileSetMaps,
    validate_layout_and_count,
};

mod rules;

const MAGIC: &[u8; 4] = b"NTLS";
const VERSION: u16 = 1;
const HEADER_BYTES: usize = 68;
const TILE_BYTES: usize = 5;
const ANIMATIONS: u8 = 0x80;
const SURFACE_MAPS_FLAG: u8 = 0x80;
const MAP_NORMAL: u8 = 1 << 0;
const MAP_SPECULAR_ROUGHNESS: u8 = 1 << 1;
const MAP_MASK: u8 = 1 << 2;
const MAP_MASK_ALL: u8 = MAP_NORMAL | MAP_SPECULAR_ROUGHNESS | MAP_MASK;
const SOLID: u8 = 1;
const ONE_WAY: u8 = 2;

impl TileSetAsset {
    /// Encodes the deterministic NTLS v1 format. Numeric fields are little-endian.
    ///
    /// The 68-byte header holds `NTLS`, version `u16`, five sampler tags (min, mag, mipmap,
    /// U, V), an anisotropy clamp byte (1–16), 16 UUID bytes, columns and rows as `u32`,
    /// and `tile_size`, `margin`, and `spacing` as pairs of `f32`. The final header fields are the tile
    /// count `u32`, terrain count `u16`, and rule count `u16`.
    /// Filters use 0 for nearest and 1 for linear, and mip 2 samples only the base level.
    /// Addresses use 0 for clamp, 1 for repeat,
    /// and 2 for mirror repeat. Each tile record is a flags byte (bit 0 solid, bit 1 one-way)
    /// followed by its `u32` collision group.
    ///
    /// Bit 7 of header byte 11 (`anisotropy_clamp`) announces an optional surface maps section
    /// after the optional animation section and before terrain records: a non-zero 3-bit presence
    /// mask (`bit 0 = normal`, `bit 1 = specular_roughness`, `bit 2 = mask`) followed by 16-byte
    /// UUIDs for each set bit in bit order. Mapless tile sets leave byte 11 bit 7 cleared and
    /// remain byte-identical to earlier NTLS v1 outputs.
    ///
    /// Bit 7 of the first tile announces an animation section after the tile records.
    /// A u16 sequence count precedes each base ID and frame count (both u16), then
    /// each frame's local tile ID (u16) and nonzero duration in milliseconds (u32).
    /// Terrain records follow this optional section in ID order. Each has a `u16` default tile,
    /// `u8` name length, and UTF-8 name. Rules store terrain ID `u16`, priority `i16`,
    /// eight neighbor records (tag `u8`, terrain ID `u16`, zero for tags 0 through 3),
    /// candidate count `u16`, and pairs of `u16` tile indices and weights. Rules group
    /// by terrain ID and descending priority. Priority ties and candidates retain their
    /// declaration order.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, TileSetAssetError> {
        let count = self.tiles.len();
        validate_layout_and_count(&self.layout, count)?;
        super::validate_tile_animations(&self.animations, count)?;
        self.validate_rule_data()?;
        let maps_mask = (u8::from(self.maps.normal_map.is_some()) * MAP_NORMAL)
            | (u8::from(self.maps.specular_roughness_map.is_some()) * MAP_SPECULAR_ROUGHNESS)
            | (u8::from(self.maps.mask_map.is_some()) * MAP_MASK);
        let maps_len = if maps_mask == 0 {
            0
        } else {
            1 + 16 * (maps_mask.count_ones() as usize)
        };
        let anim_len = if self.animations.is_empty() {
            0
        } else {
            2 + self
                .animations
                .iter()
                .map(|clip| 4 + clip.frames.len() * 6)
                .sum::<usize>()
        };
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(
            HEADER_BYTES + count * TILE_BYTES + anim_len + maps_len + rules::wire_len(self),
        )?;
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        let anisotropy_byte = self.sampler.anisotropy_clamp.get()
            | if maps_mask != 0 { SURFACE_MAPS_FLAG } else { 0 };
        bytes.extend_from_slice(&[
            filter_tag(self.sampler.min_filter),
            filter_tag(self.sampler.mag_filter),
            self.sampler.mipmap_filter.tag(),
            address_tag(self.sampler.address_mode_u),
            address_tag(self.sampler.address_mode_v),
            anisotropy_byte,
        ]);
        bytes.extend_from_slice(self.image.as_uuid().as_bytes());
        bytes.extend_from_slice(&self.layout.columns.to_le_bytes());
        bytes.extend_from_slice(&self.layout.rows.to_le_bytes());
        for vector in [
            self.layout.tile_size,
            self.layout.margin,
            self.layout.spacing,
        ] {
            bytes.extend_from_slice(&vector.x.to_le_bytes());
            bytes.extend_from_slice(&vector.y.to_le_bytes());
        }
        bytes.extend_from_slice(&(count as u32).to_le_bytes());
        bytes.extend_from_slice(&(self.terrains.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(self.rules.len() as u16).to_le_bytes());
        for tile in &self.tiles {
            bytes.push((u8::from(tile.solid) * SOLID) | (u8::from(tile.one_way) * ONE_WAY));
            bytes.extend_from_slice(&tile.collision_group.to_le_bytes());
        }
        // Bit 7 on the first record announces a counted extension before terrain data.
        // Static sets retain byte-for-byte NTLS v1 encoding.
        if !self.animations.is_empty() {
            bytes[HEADER_BYTES] |= ANIMATIONS;
            bytes.extend_from_slice(&(self.animations.len() as u16).to_le_bytes());
            for clip in &self.animations {
                bytes.extend_from_slice(&clip.tile_id.to_le_bytes());
                bytes.extend_from_slice(&(clip.frames.len() as u16).to_le_bytes());
                for frame in &clip.frames {
                    bytes.extend_from_slice(&frame.tile_id.to_le_bytes());
                    bytes.extend_from_slice(&frame.duration_ms.to_le_bytes());
                }
            }
        }
        if maps_mask != 0 {
            bytes.push(maps_mask);
            for id in [
                self.maps.normal_map,
                self.maps.specular_roughness_map,
                self.maps.mask_map,
            ]
            .into_iter()
            .flatten()
            {
                bytes.extend_from_slice(id.as_uuid().as_bytes());
            }
        }
        rules::write(self, &mut bytes)?;
        Ok(bytes)
    }

    /// Decodes an NTLS v1 payload after checking its header and exact record extent.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, TileSetAssetError> {
        let mut reader = ByteReader::new(bytes);
        let truncated = |_| TileSetAssetError::InvalidCooked("truncated header");
        reader.expect_remaining(HEADER_BYTES).map_err(truncated)?;
        reader
            .expect_header(MAGIC, VERSION)
            .map_err(|error| match error {
                WireError::InvalidMagic => TileSetAssetError::InvalidCooked("incorrect magic"),
                WireError::UnsupportedVersion(version) => {
                    TileSetAssetError::UnsupportedVersion(version)
                }
                error => truncated(error),
            })?;
        let [min, mag, mip, u, v, anisotropy_flags] = reader.array().map_err(truncated)?;
        let has_surface_maps = anisotropy_flags & SURFACE_MAPS_FLAG != 0;
        let anisotropy = anisotropy_flags & !SURFACE_MAPS_FLAG;
        let sampler = SamplerDescriptor {
            min_filter: read_filter(min)?,
            mag_filter: read_filter(mag)?,
            mipmap_filter: MipmapFilterMode::from_tag(mip)
                .ok_or(TileSetAssetError::InvalidCooked("unknown mipmap filter"))?,
            address_mode_u: read_address(u)?,
            address_mode_v: read_address(v)?,
            anisotropy_clamp: AnisotropyClamp::new(anisotropy).map_err(|_| {
                TileSetAssetError::InvalidCooked("invalid sampler anisotropy clamp")
            })?,
        };
        let image = AssetId::try_from_uuid(Uuid::from_bytes(reader.array().map_err(truncated)?))?;
        let mut animations = Vec::new();
        let layout = TileAtlasLayout {
            columns: reader.u32().map_err(truncated)?,
            rows: reader.u32().map_err(truncated)?,
            tile_size: Vec2::from_array(reader.floats().map_err(truncated)?),
            margin: Vec2::from_array(reader.floats().map_err(truncated)?),
            spacing: Vec2::from_array(reader.floats().map_err(truncated)?),
        };
        let count = reader.u32().map_err(truncated)? as usize;
        validate_layout_and_count(&layout, count)?;
        let terrain_count = usize::from(reader.u16().map_err(truncated)?);
        let rule_count = usize::from(reader.u16().map_err(truncated)?);
        super::rules::validate_rule_counts(terrain_count, rule_count)?;
        let tiles = reader
            .take(count * TILE_BYTES)
            .map_err(|_| TileSetAssetError::InvalidCooked("truncated tile records"))?;
        if tiles.first().is_some_and(|flags| flags & ANIMATIONS != 0) {
            let short = |_| TileSetAssetError::InvalidCooked("truncated animation");
            let clips = usize::from(reader.u16().map_err(short)?);
            if clips == 0 || clips > count {
                return Err(TileSetAssetError::InvalidAnimation(
                    "invalid sequence count",
                ));
            }
            let mut budget = super::MAX_TILESET_TILES;
            for _ in 0..clips {
                let tile_id = reader.u16().map_err(short)?;
                let len = usize::from(reader.u16().map_err(short)?);
                budget = budget
                    .checked_sub(len)
                    .ok_or(TileSetAssetError::InvalidAnimation("too many frames"))?;
                reader.expect_remaining(len * 6).map_err(short)?;
                let mut frames = Vec::with_capacity(len);
                for _ in 0..len {
                    frames.push(super::TileAnimationFrame {
                        tile_id: reader.u16().map_err(short)?,
                        duration_ms: reader.u32().map_err(short)?,
                    });
                }
                animations.push(super::TileAnimationSequence { tile_id, frames });
            }
            super::validate_tile_animations(&animations, count)?;
        }
        let maps = if has_surface_maps {
            let short = |_| TileSetAssetError::InvalidCooked("truncated surface maps");
            let mask = reader.u8().map_err(short)?;
            if mask == 0 || (mask & !MAP_MASK_ALL) != 0 {
                return Err(TileSetAssetError::InvalidCooked(
                    "invalid surface maps presence mask",
                ));
            }
            let mut read_map = |bit: u8| -> Result<Option<AssetId>, TileSetAssetError> {
                if mask & bit == 0 {
                    return Ok(None);
                }
                let raw: [u8; 16] = reader.array().map_err(short)?;
                Ok(Some(AssetId::try_from_uuid(Uuid::from_bytes(raw))?))
            };
            TileSetMaps {
                normal_map: read_map(MAP_NORMAL)?,
                specular_roughness_map: read_map(MAP_SPECULAR_ROUGHNESS)?,
                mask_map: read_map(MAP_MASK)?,
            }
        } else {
            TileSetMaps::default()
        };
        let rules = rules::Records::validate(reader.as_slice(), count, terrain_count, rule_count)?;
        let tile_records = tiles.as_chunks::<TILE_BYTES>().0;
        if tile_records
            .iter()
            .enumerate()
            .any(|(i, row)| row[0] & !(SOLID | ONE_WAY | if i == 0 { ANIMATIONS } else { 0 }) != 0)
        {
            return Err(TileSetAssetError::InvalidCooked("unknown tile flags"));
        }

        let mut tiles = Vec::new();
        tiles.try_reserve_exact(count)?;
        for row in tile_records {
            let mut row = ByteReader::new(row);
            let flags = row.u8().map_err(truncated)?;
            tiles.push(TileDefinition {
                solid: flags & SOLID != 0,
                one_way: flags & ONE_WAY != 0,
                collision_group: row.u32().map_err(truncated)?,
            });
        }
        let (terrains, rules) = rules.decode()?;
        Ok(Self {
            image,
            maps,
            layout,
            animations,
            sampler,
            tiles,
            terrains,
            rules,
        })
    }
}

fn filter_tag(filter: FilterMode) -> u8 {
    match filter {
        FilterMode::Nearest => 0,
        FilterMode::Linear => 1,
    }
}

fn read_filter(tag: u8) -> Result<FilterMode, TileSetAssetError> {
    match tag {
        0 => Ok(FilterMode::Nearest),
        1 => Ok(FilterMode::Linear),
        _ => Err(TileSetAssetError::InvalidCooked("unknown sampler filter")),
    }
}

fn address_tag(address: AddressMode) -> u8 {
    match address {
        AddressMode::ClampToEdge => 0,
        AddressMode::Repeat => 1,
        AddressMode::MirrorRepeat => 2,
    }
}

fn read_address(tag: u8) -> Result<AddressMode, TileSetAssetError> {
    match tag {
        0 => Ok(AddressMode::ClampToEdge),
        1 => Ok(AddressMode::Repeat),
        2 => Ok(AddressMode::MirrorRepeat),
        _ => Err(TileSetAssetError::InvalidCooked(
            "unknown sampler address mode",
        )),
    }
}
