use std::collections::BTreeMap;

use crate::{AssetProductRef, NpakEntryKind, image::ImageExtent};

use super::{
    FretAssetError, MAX_FRET_PATH_BYTES, MAX_FRET_PRODUCT_BYTES, check_limit,
    cooked::{HEADER_BYTES, LINK_BYTES, Reader, map_wire_err, output, put_string, string_bytes},
};

const ATLAS_MAGIC: &[u8; 4] = b"NUIA";
const MAX_PAGES: usize = 256;
const MAX_SPRITES: usize = 65_536;

/// A cooked image and the extent used to normalize this atlas page's sprite regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FretAtlasPage {
    pub image: AssetProductRef,
    pub size: ImageExtent,
}

/// One named region on an atlas page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FretAtlasSprite {
    pub page: u16,
    /// Normalized UV coordinates, in left, top, right, bottom order.
    pub uv: [f32; 4],
    /// Source-pixel insets, in left, right, top, bottom order.
    pub nine_slice: Option<[f32; 4]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FretAtlasAsset {
    pages: Vec<FretAtlasPage>,
    sprites: BTreeMap<String, FretAtlasSprite>,
}

impl FretAtlasAsset {
    pub fn new(
        pages: Vec<FretAtlasPage>,
        sprites: BTreeMap<String, FretAtlasSprite>,
    ) -> Result<Self, FretAssetError> {
        check_limit(pages.len(), MAX_PAGES, "atlas page count")?;
        check_limit(sprites.len(), MAX_SPRITES, "atlas sprite count")?;
        if pages.is_empty()
            || pages
                .iter()
                .any(|page| page.size.width == 0 || page.size.height == 0)
        {
            return Err(FretAssetError::Invalid("empty atlas page"));
        }
        for (name, sprite) in &sprites {
            check_limit(name.len(), MAX_FRET_PATH_BYTES, "sprite name bytes")?;
            if name.is_empty() || name.contains('\0') {
                return Err(FretAssetError::Invalid("invalid sprite name"));
            }
            let Some(page) = pages.get(usize::from(sprite.page)) else {
                return Err(FretAssetError::Invalid("invalid atlas sprite region"));
            };
            let [left, top, right, bottom] = sprite.uv;
            if !sprite.uv.iter().all(|uv| (0.0..=1.0).contains(uv))
                || left >= right
                || top >= bottom
            {
                return Err(FretAssetError::Invalid("invalid atlas sprite region"));
            }
            if let Some([slice_left, slice_right, slice_top, slice_bottom]) = sprite.nine_slice {
                let width = (f64::from(right) - f64::from(left)) * f64::from(page.size.width);
                let height = (f64::from(bottom) - f64::from(top)) * f64::from(page.size.height);
                if [slice_left, slice_right, slice_top, slice_bottom]
                    .into_iter()
                    .any(|inset| !inset.is_finite() || inset < 0.0)
                    || f64::from(slice_left) + f64::from(slice_right) >= width
                    || f64::from(slice_top) + f64::from(slice_bottom) >= height
                {
                    return Err(FretAssetError::Invalid("invalid atlas nine-slice insets"));
                }
            }
        }
        let atlas = Self { pages, sprites };
        check_limit(atlas.encoded_len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        Ok(atlas)
    }

    pub fn pages(&self) -> &[FretAtlasPage] {
        &self.pages
    }

    pub fn sprite(&self, name: &str) -> Option<FretAtlasSprite> {
        self.sprites.get(name).copied()
    }

    pub fn sprites(&self) -> impl Iterator<Item = (&str, FretAtlasSprite)> {
        self.sprites
            .iter()
            .map(|(name, &region)| (name.as_str(), region))
    }

    pub fn dependencies(&self) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind)> + '_ {
        self.pages
            .iter()
            .map(|page| (page.image, NpakEntryKind::Image))
    }

    fn encoded_len(&self) -> usize {
        const VEC_BYTES: usize = size_of::<[f32; 4]>();
        HEADER_BYTES
            + size_of::<u16>()
            + size_of::<u32>()
            + self.pages.len() * (LINK_BYTES + 2 * size_of::<u32>())
            + self
                .sprites
                .iter()
                .map(|(name, sprite)| {
                    string_bytes(name)
                        + size_of::<u16>()
                        + 1
                        + VEC_BYTES * (1 + usize::from(sprite.nine_slice.is_some()))
                })
                .sum::<usize>()
    }

    /// Encodes a cooked UI atlas (`NUIA`).
    pub fn encode_cooked(&self) -> Result<Vec<u8>, FretAssetError> {
        let mut writer = output(ATLAS_MAGIC, 1, self.encoded_len())?;
        writer.put_len_u16(self.pages.len()).map_err(map_wire_err)?;
        writer
            .put_len_u32(self.sprites.len())
            .map_err(map_wire_err)?;
        for page in &self.pages {
            writer
                .put_bytes(&page.image.to_bytes())
                .map_err(map_wire_err)?;
            writer.put_u32(page.size.width).map_err(map_wire_err)?;
            writer.put_u32(page.size.height).map_err(map_wire_err)?;
        }
        for (name, sprite) in &self.sprites {
            put_string(&mut writer, name)?;
            writer.put_u16(sprite.page).map_err(map_wire_err)?;
            writer
                .put_bool(sprite.nine_slice.is_some())
                .map_err(map_wire_err)?;
            writer.put_floats(sprite.uv).map_err(map_wire_err)?;
            if let Some(nine_slice) = sprite.nine_slice {
                writer.put_floats(nine_slice).map_err(map_wire_err)?;
            }
        }
        Ok(writer.into_bytes())
    }

    /// Decodes a cooked UI atlas (`NUIA`).
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, FretAssetError> {
        let mut reader = Reader::open(bytes, ATLAS_MAGIC, 1)?;
        let pages = reader.u16()? as usize;
        let sprites = reader.u32()? as usize;
        check_limit(pages, MAX_PAGES, "atlas page count")?;
        check_limit(sprites, MAX_SPRITES, "atlas sprite count")?;
        const PAGE_ROW_BYTES: usize = LINK_BYTES + 2 * size_of::<u32>();
        if pages > reader.remaining() / PAGE_ROW_BYTES {
            return Err(FretAssetError::Invalid("truncated atlas pages"));
        }
        let mut page_rows = Vec::new();
        page_rows.try_reserve_exact(pages)?;
        for _ in 0..pages {
            page_rows.push(FretAtlasPage {
                image: reader.product()?,
                size: ImageExtent::new(reader.u32()?, reader.u32()?),
            });
        }
        let mut sprite_rows = BTreeMap::new();
        for _ in 0..sprites {
            let name = reader.string()?.to_owned();
            let page = reader.u16()?;
            let sliced = reader.byte()?;
            let uv = reader.floats()?;
            let nine_slice = match sliced {
                0 => None,
                1 => Some(reader.floats()?),
                _ => return Err(FretAssetError::Invalid("invalid nine-slice tag")),
            };
            if sprite_rows
                .insert(
                    name,
                    FretAtlasSprite {
                        page,
                        uv,
                        nine_slice,
                    },
                )
                .is_some()
            {
                return Err(FretAssetError::Invalid("duplicate sprite name"));
            }
        }
        reader.finish()?;
        Self::new(page_rows, sprite_rows)
    }
}
