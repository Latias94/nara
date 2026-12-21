//! Canonical NMAN v1 build manifest. Integers are little-endian.
//!
//! `NMAN`, version u32, build BLAKE3 (32 bytes), pack count u32, product count u32,
//! then descriptors in segment ID order (boot is zero). Each descriptor contains
//! the pack length u64, digest (32 bytes), product count u32, dependency count u32,
//! and sorted dependency IDs u32. Sorted 32-byte product keys followed by their
//! segment IDs u32 and exact kind tags u64 form the index. The build digest covers the whole file except
//! its own field. Each URL is derived as `packs/<lowercase digest>.npak`.

use nara_core::wire::ByteReader;
use std::collections::BTreeMap;

use crate::{AssetProductRef, NpakEntryKind};

use super::{HEADER_BYTES, MAX_NPAK_ENTRIES, TOC_ROW_BYTES, paths};

pub const ASSET_BUILD_MANIFEST: &str = "assets.manifest";
pub const ASSET_BUILD_SCHEMA_VERSION: u32 = 1;
pub const MAX_ASSET_BUILD_MANIFEST_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SegmentId(pub u32);

impl SegmentId {
    pub const BOOT: Self = Self(0);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetSegmentDescriptor {
    pub byte_len: u64,
    pub digest: blake3::Hash,
    pub product_count: u32,
    pub dependencies: Vec<SegmentId>,
}

impl AssetSegmentDescriptor {
    #[must_use]
    pub fn relative_url(&self) -> String {
        format!("packs/{}.npak", self.digest.to_hex())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetBuildManifest {
    build_id: blake3::Hash,
    boot: AssetSegmentDescriptor,
    segments: Vec<AssetSegmentDescriptor>,
    index: BTreeMap<AssetProductRef, AssetSegmentProduct>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetSegmentProduct {
    pub segment: SegmentId,
    pub kind: NpakEntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AssetBuildManifestError {
    #[error("invalid asset build manifest: {0}")]
    Invalid(&'static str),
    #[error("unsupported asset build manifest schema {0}")]
    Version(u32),
    #[error("asset build ID does not match the manifest content")]
    BuildId,
}

impl AssetBuildManifest {
    pub fn new(
        boot: AssetSegmentDescriptor,
        segments: Vec<AssetSegmentDescriptor>,
        index: BTreeMap<AssetProductRef, AssetSegmentProduct>,
    ) -> Result<Self, AssetBuildManifestError> {
        let mut manifest = Self {
            build_id: blake3::Hash::from_bytes([0; 32]),
            boot,
            segments,
            index,
        };
        manifest.validate()?;
        manifest.build_id = build_digest(&manifest.encode());
        Ok(manifest)
    }

    pub const fn schema_version(&self) -> u32 {
        ASSET_BUILD_SCHEMA_VERSION
    }

    pub const fn build_id(&self) -> blake3::Hash {
        self.build_id
    }

    pub const fn boot(&self) -> &AssetSegmentDescriptor {
        &self.boot
    }

    pub fn segments(&self) -> &[AssetSegmentDescriptor] {
        &self.segments
    }

    pub fn index(&self) -> &BTreeMap<AssetProductRef, AssetSegmentProduct> {
        &self.index
    }

    pub fn descriptor(&self, segment: SegmentId) -> Option<&AssetSegmentDescriptor> {
        match segment {
            SegmentId::BOOT => Some(&self.boot),
            SegmentId(id) => self.segments.get(id as usize - 1),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"NMAN");
        bytes.extend_from_slice(&self.schema_version().to_le_bytes());
        bytes.extend_from_slice(self.build_id.as_bytes());
        bytes.extend_from_slice(&((self.segments.len() + 1) as u32).to_le_bytes());
        bytes.extend_from_slice(&(self.index.len() as u32).to_le_bytes());
        for descriptor in std::iter::once(&self.boot).chain(&self.segments) {
            bytes.extend_from_slice(&descriptor.byte_len.to_le_bytes());
            bytes.extend_from_slice(descriptor.digest.as_bytes());
            bytes.extend_from_slice(&descriptor.product_count.to_le_bytes());
            bytes.extend_from_slice(&(descriptor.dependencies.len() as u32).to_le_bytes());
            for id in &descriptor.dependencies {
                bytes.extend_from_slice(&id.0.to_le_bytes());
            }
        }
        for (reference, product) in &self.index {
            bytes.extend_from_slice(&reference.to_bytes());
            bytes.extend_from_slice(&product.segment.0.to_le_bytes());
            bytes.extend_from_slice(&product.kind.to_wire().to_le_bytes());
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, AssetBuildManifestError> {
        let invalid = AssetBuildManifestError::Invalid;
        if !(48..=MAX_ASSET_BUILD_MANIFEST_BYTES).contains(&bytes.len()) {
            return Err(invalid("manifest length"));
        }
        let expected_build = build_digest(bytes);
        let mut reader = ByteReader::new(bytes);
        let truncated = |_| invalid("truncated field");
        if !reader.matches_magic(b"NMAN").map_err(truncated)? {
            return Err(invalid("magic"));
        }
        let version = reader.u32().map_err(truncated)?;
        if version != ASSET_BUILD_SCHEMA_VERSION {
            return Err(AssetBuildManifestError::Version(version));
        }
        let build_id = blake3::Hash::from_bytes(reader.array().map_err(truncated)?);
        if build_id != expected_build {
            return Err(AssetBuildManifestError::BuildId);
        }
        let counts = |_| invalid("descriptor or product count");
        let packs = reader
            .checked_count(MAX_NPAK_ENTRIES + 1, 48)
            .map_err(counts)?;
        let products = reader.checked_count(MAX_NPAK_ENTRIES, 44).map_err(counts)?;
        if packs == 0 || packs > products + 1 {
            return Err(invalid("descriptor or product count"));
        }
        let mut descriptors = (0..packs).map(|_| {
            let byte_len = reader.u64().map_err(truncated)?;
            let digest = blake3::Hash::from_bytes(reader.array().map_err(truncated)?);
            let product_count = reader.u32().map_err(truncated)?;
            let dependency_count = reader
                .checked_count(packs - 1, 4)
                .map_err(|_| invalid("segment dependency count"))?;
            let mut dependencies = reader
                .reserve_vec(dependency_count, packs - 1, 4)
                .map_err(|_| invalid("segment dependency allocation"))?;
            for _ in 0..dependency_count {
                dependencies.push(SegmentId(reader.u32().map_err(truncated)?));
            }
            Ok(AssetSegmentDescriptor {
                byte_len,
                digest,
                product_count,
                dependencies,
            })
        });
        let boot = descriptors
            .next()
            .transpose()?
            .ok_or_else(|| invalid("missing boot"))?;
        let segments = descriptors.collect::<Result<_, _>>()?;
        if reader.remaining() != products * 44 {
            return Err(invalid("index length"));
        }
        let mut index = BTreeMap::new();
        let mut last = None;
        for _ in 0..products {
            let key = reader.array().map_err(truncated)?;
            if last.is_some_and(|last| last >= key) {
                return Err(invalid("index keys must be strictly ordered"));
            }
            last = Some(key);
            let reference = AssetProductRef::from_bytes(key).map_err(|_| invalid("product key"))?;
            let segment = SegmentId(reader.u32().map_err(truncated)?);
            let kind = NpakEntryKind::from_wire(reader.u64().map_err(truncated)?)
                .ok_or_else(|| invalid("product kind"))?;
            index.insert(reference, AssetSegmentProduct { segment, kind });
        }
        let manifest = Self {
            build_id,
            boot,
            segments,
            index,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<(), AssetBuildManifestError> {
        let invalid = AssetBuildManifestError::Invalid;
        let packs = self.segments.len() + 1;
        if self.index.len() > MAX_NPAK_ENTRIES || packs > self.index.len() + 1 {
            return Err(invalid("descriptor or product count"));
        }
        let mut counts = vec![0; packs];
        for product in self.index.values() {
            if product.kind.checked_to_wire().is_none() {
                return Err(invalid("product kind"));
            }
            *counts
                .get_mut(product.segment.0 as usize)
                .ok_or_else(|| invalid("unknown segment ID"))? += 1;
        }
        let mut size = 48 + self.index.len() * 44 + packs * 48;
        for (id, descriptor) in std::iter::once(&self.boot)
            .chain(&self.segments)
            .enumerate()
        {
            if descriptor.product_count != counts[id]
                || (id != 0 && descriptor.product_count == 0)
                || descriptor.byte_len
                    < (HEADER_BYTES + counts[id] as usize * TOC_ROW_BYTES) as u64
                        + paths::COUNT_BYTES
            {
                return Err(invalid("segment length or product count"));
            }
            let deps = &descriptor.dependencies;
            if (id == 0 && !deps.is_empty())
                || deps.windows(2).any(|pair| pair[0] >= pair[1])
                || deps
                    .iter()
                    .any(|dep| dep.0 as usize >= packs || dep.0 as usize == id)
            {
                return Err(invalid("segment dependencies"));
            }
            size = size.saturating_add(deps.len().saturating_mul(4));
        }
        if size > MAX_ASSET_BUILD_MANIFEST_BYTES {
            return Err(invalid("manifest length"));
        }
        // Reject multi-segment dependency cycles via iterative 3-color DFS (0=unvisited, 1=visiting, 2=done).
        let mut color = vec![0u8; packs];
        let mut stack = Vec::new();
        for start in 1..packs {
            if color[start] != 0 {
                continue;
            }
            color[start] = 1;
            stack.push((start, 0usize));
            while let Some((node, next_index)) = stack.last_mut() {
                let deps = &self.segments[*node - 1].dependencies;
                if *next_index < deps.len() {
                    let dep = deps[*next_index].0 as usize;
                    *next_index += 1;
                    if dep == 0 {
                        continue;
                    }
                    match color[dep] {
                        1 => return Err(invalid("segment dependency cycle")),
                        0 => {
                            color[dep] = 1;
                            stack.push((dep, 0));
                        }
                        _ => {}
                    }
                } else {
                    color[*node] = 2;
                    stack.pop();
                }
            }
        }
        Ok(())
    }
}

fn build_digest(bytes: &[u8]) -> blake3::Hash {
    let mut digest = blake3::Hasher::new();
    digest.update(&bytes[..8]);
    digest.update(&bytes[40..]);
    digest.finalize()
}
