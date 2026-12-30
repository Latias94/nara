//! NSPN v1 stores a skeleton and its atlas in page order, without a runtime parser.
#![forbid(unsafe_code)]

use nara_core::{
    AssetId,
    wire::{BoundedByteWriter, ByteReader, WireError},
};
use uuid::Uuid;

const MAGIC: &[u8; 4] = b"NSPN";
const VERSION: u16 = 1;
const MAX_SKEL: usize = 32 << 20;
const MAX_ATLAS: usize = 4 << 20;
const MAX_PAGES: usize = 4096;
const MIN_PAGE_BYTES: usize = 16 + 1 + 8 + 1;
const MAX_BYTES: usize = 18 + MAX_SKEL + MAX_ATLAS + MAX_PAGES * (MIN_PAGE_BYTES + 16);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookedSpinePage {
    pub texture: AssetId,
    pub normal_map: Option<AssetId>,
    pub width: u32,
    pub height: u32,
    pub pma: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookedSpine2d {
    pub skel_bytes: Vec<u8>,
    pub atlas_text: String,
    pub pages: Vec<CookedSpinePage>,
}

#[derive(Debug, thiserror::Error)]
pub enum CookedSpineError {
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error("invalid NSPN {0}")]
    Invalid(&'static str),
}

fn check_header(skel: &[u8], atlas: &str, count: usize) -> Result<(), CookedSpineError> {
    if skel.is_empty() || atlas.trim().is_empty() || !(1..=MAX_PAGES).contains(&count) {
        return Err(CookedSpineError::Invalid("skeleton, atlas or page count"));
    }
    Ok(())
}

impl CookedSpinePage {
    fn validate(&self) -> Result<(), CookedSpineError> {
        if self.width == 0 || self.height == 0 {
            return Err(CookedSpineError::Invalid("page dimensions"));
        }
        Ok(())
    }

    pub fn images(&self) -> impl Iterator<Item = AssetId> {
        std::iter::once(self.texture).chain(self.normal_map)
    }
}

impl CookedSpine2d {
    /// Little-endian u16 version, u32-prefixed skeleton, UTF-8 atlas and page list.
    /// Each page carries a UUID, a bool and optional normal UUID, two u32s and a PMA bool.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedSpineError> {
        check_header(&self.skel_bytes, &self.atlas_text, self.pages.len())?;
        let mut out = BoundedByteWriter::new(MAX_BYTES);
        out.put_bytes(MAGIC)?;
        out.put_u16(VERSION)?;
        out.put_bytes_u32(&self.skel_bytes, MAX_SKEL)?;
        out.put_str_u32(&self.atlas_text, MAX_ATLAS)?;
        out.put_len_u32(self.pages.len())?;
        for page in &self.pages {
            page.validate()?;
            out.put_bytes(page.texture.as_uuid().as_bytes())?;
            out.put_bool(page.normal_map.is_some())?;
            if let Some(id) = page.normal_map {
                out.put_bytes(id.as_uuid().as_bytes())?;
            }
            out.put_u32(page.width)?;
            out.put_u32(page.height)?;
            out.put_bool(page.pma)?;
        }
        Ok(out.into_bytes())
    }

    pub fn decode_cooked(bytes: &[u8]) -> Result<Self, CookedSpineError> {
        fn image(input: &mut ByteReader<'_>) -> Result<AssetId, CookedSpineError> {
            AssetId::try_from_uuid(Uuid::from_bytes(input.array()?))
                .map_err(|_| CookedSpineError::Invalid("image UUID"))
        }
        let mut input = ByteReader::bounded(bytes, MAX_BYTES)?;
        input.expect_header(MAGIC, VERSION)?;
        let skel = input.bytes_u32(MAX_SKEL)?;
        let atlas = input.str_u32(MAX_ATLAS)?;
        let count = input.checked_count(MAX_PAGES, MIN_PAGE_BYTES)?;
        check_header(skel, atlas, count)?;
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            let page = CookedSpinePage {
                texture: image(&mut input)?,
                normal_map: input.bool()?.then(|| image(&mut input)).transpose()?,
                width: input.u32()?,
                height: input.u32()?,
                pma: input.bool()?,
            };
            page.validate()?;
            pages.push(page);
        }
        input.finish()?;
        Ok(Self {
            skel_bytes: skel.to_vec(),
            atlas_text: atlas.to_owned(),
            pages,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CookedSpine2d {
        let a = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let b = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
        CookedSpine2d {
            skel_bytes: vec![0xff],
            atlas_text: "a".into(),
            pages: vec![
                CookedSpinePage {
                    texture: a,
                    normal_map: Some(b),
                    width: 7,
                    height: 9,
                    pma: true,
                },
                CookedSpinePage {
                    texture: b,
                    normal_map: None,
                    width: 1,
                    height: 2,
                    pma: false,
                },
            ],
        }
    }

    #[test]
    fn deterministic_order_and_strict_framing() {
        let asset = sample();
        let mut bytes = asset.encode_cooked().unwrap();
        assert_eq!(&bytes[..6], b"NSPN\x01\x00");
        assert_eq!(CookedSpine2d::decode_cooked(&bytes).unwrap(), asset);
        assert_eq!(asset.encode_cooked().unwrap(), bytes);
        for end in 0..bytes.len() {
            assert!(CookedSpine2d::decode_cooked(&bytes[..end]).is_err());
        }
        bytes.push(0);
        assert!(CookedSpine2d::decode_cooked(&bytes).is_err());
    }

    #[test]
    fn rejects_corrupt_headers_text_ids_dimensions_and_flags() {
        let bytes = sample().encode_cooked().unwrap();
        for offset in [0, 4, 6, 11, 15, 16, 36, 61] {
            let mut bad = bytes.clone();
            bad[offset] = 0xff;
            assert!(
                CookedSpine2d::decode_cooked(&bad).is_err(),
                "offset {offset}"
            );
        }
        for range in [20..36, 37..53, 53..57, 57..61] {
            let mut bad = bytes.clone();
            bad[range].fill(0);
            assert!(CookedSpine2d::decode_cooked(&bad).is_err());
        }
    }

    #[test]
    fn bounds_apply_in_both_directions() {
        let mut asset = sample();
        for offset in [6, 11, 16] {
            let mut bad = asset.encode_cooked().unwrap();
            bad[offset..offset + 4].fill(0xff);
            assert!(CookedSpine2d::decode_cooked(&bad).is_err());
        }
        asset.pages.resize(MAX_PAGES, asset.pages[0].clone());
        let bytes = asset.encode_cooked().unwrap();
        assert_eq!(CookedSpine2d::decode_cooked(&bytes).unwrap(), asset);
        asset.pages.push(asset.pages[0].clone());
        assert!(asset.encode_cooked().is_err());
        asset.pages.clear();
        assert!(asset.encode_cooked().is_err());
        for invalid in [
            CookedSpine2d {
                skel_bytes: vec![],
                ..sample()
            },
            CookedSpine2d {
                atlas_text: " ".into(),
                ..sample()
            },
            CookedSpine2d {
                atlas_text: "x".repeat(MAX_ATLAS + 1),
                ..sample()
            },
        ] {
            assert!(invalid.encode_cooked().is_err());
        }
    }
}
