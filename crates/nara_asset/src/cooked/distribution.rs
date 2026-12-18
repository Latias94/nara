//! NDR1 is a separate distribution root. NMAN and its NPAK segments remain byte-exact.

use std::collections::{BTreeMap, BTreeSet};

use nara_core::{
    AssetId,
    wire::{BoundedByteWriter, ByteReader, WireError},
};

use super::{MAX_ASSET_BUILD_MANIFEST_BYTES, MAX_NPAK_ENTRIES};
use crate::AssetProductRef;

const HEADER: usize = 104;
const ROW: usize = 24;
const MAX_SECTIONS: usize = 256;
pub const SECTION_FLAG_REQUIRED: u32 = 1;

pub type TombstoneSet = BTreeSet<AssetProductRef>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum DistributionSectionKind {
    TargetProfile = 1,
    Signature = 2,
    KeyReference = 3,
    PatchPolicy = 4,
    Tombstones = 5,
    ProductGroups = 6,
    SegmentEncryption = 7,
    ContentRequirements = 8,
    /// Optional source UUID lists, independent of opaque product group metadata.
    AssetLabels = 9,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PatchMode {
    FullSnapshot = 0,
    Overlay = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchPolicy {
    pub priority: i32,
    pub mode: PatchMode,
}

/// Opaque metadata for an independent producer. Readers discard unsupported optional rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributionSection {
    pub kind: u32,
    pub flags: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DistributionRootV1 {
    pub required_features: u64,
    pub optional_features: u64,
    /// BLAKE3 of all NMAN bytes, including its embedded build ID.
    pub manifest_digest: [u8; 32],
    /// Zero for a standalone release, otherwise the base NMAN build ID.
    pub parent_build_id: [u8; 32],
    pub patch_policy: Option<PatchPolicy>,
    pub tombstones: TombstoneSet,
    pub asset_labels: AssetLabelIndex,
    pub additional_sections: Vec<DistributionSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DistributionError {
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error("invalid NDR1 {0}")]
    Invalid(&'static str),
    #[error("unsupported required distribution features {0:#x}")]
    UnsupportedRequiredFeature(u64),
    #[error("unsupported required distribution section {kind} with flags {flags:#x}")]
    UnsupportedRequiredSection { kind: u32, flags: u32 },
    #[error("distribution parent does not match the base build")]
    ParentMismatch,
}

use DistributionError::Invalid;
use DistributionSectionKind as Kind;

fn check_features(bits: u64) -> Result<(), DistributionError> {
    if bits != 0 {
        return Err(DistributionError::UnsupportedRequiredFeature(bits));
    }
    Ok(())
}

fn check_section(kind: u32, flags: u32) -> Result<(), DistributionError> {
    let supported = kind == Kind::PatchPolicy as u32 || kind == Kind::Tombstones as u32;
    if flags & SECTION_FLAG_REQUIRED != 0 && (!supported || flags != SECTION_FLAG_REQUIRED) {
        return Err(DistributionError::UnsupportedRequiredSection { kind, flags });
    }
    if supported && flags != SECTION_FLAG_REQUIRED {
        return Err(Invalid("patch semantics must be required"));
    }
    Ok(())
}

/// Canonical label order and duplicate-free source UUIDs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetLabelIndex(BTreeMap<String, Vec<AssetId>>);

const MAX_LABEL_BYTES: usize = 256;
fn check_label(label: &str) -> Result<(), DistributionError> {
    if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control) {
        return Err(Invalid("asset label"));
    }
    Ok(())
}

impl AssetLabelIndex {
    // u32 count, followed by (u16 UTF-8 byte length, text, u32 count, UUIDs).
    fn encode(&self, budget: usize) -> Result<Vec<u8>, DistributionError> {
        let mut data = BoundedByteWriter::new(budget);
        data.put_len_u32(self.0.len())?;
        for (label, ids) in &self.0 {
            data.put_str_u16(label, MAX_LABEL_BYTES)?;
            data.put_len_u32(ids.len())?;
            for id in ids {
                data.put_bytes(id.as_uuid().as_bytes())?;
            }
        }
        Ok(data.into_bytes())
    }

    fn decode(mut data: ByteReader<'_>) -> Result<Self, DistributionError> {
        let count = data.checked_count(MAX_NPAK_ENTRIES, 7)?;
        let mut table = Self::default();
        for _ in 0..count {
            let label = data.str_u16(MAX_LABEL_BYTES)?;
            check_label(label)?;
            if table
                .0
                .last_key_value()
                .is_some_and(|(last, _)| last.as_str() >= label)
            {
                return Err(Invalid("label order"));
            }
            let n = data.checked_count(MAX_NPAK_ENTRIES, 16)?;
            let mut ids = Vec::with_capacity(n);
            for _ in 0..n {
                let id = AssetId::try_from_uuid(uuid::Uuid::from_bytes(data.array()?))
                    .map_err(|_| Invalid("label UUID"))?;
                if ids.last().is_some_and(|last| *last >= id) {
                    return Err(Invalid("label UUID order"));
                }
                ids.push(id);
            }
            table.0.insert(label.to_owned(), ids);
        }
        data.finish()?;
        Ok(table)
    }
}

impl DistributionRootV1 {
    /// Replaces a group, sorting and deduplicating its members.
    pub fn set_label(
        &mut self,
        label: impl Into<String>,
        mut ids: Vec<AssetId>,
    ) -> Result<(), DistributionError> {
        let label = label.into();
        check_label(&label)?;
        if ids.len() > MAX_NPAK_ENTRIES
            || (self.asset_labels.0.len() == MAX_NPAK_ENTRIES
                && !self.asset_labels.0.contains_key(&label))
        {
            return Err(Invalid("label count"));
        }
        ids.sort_unstable();
        ids.dedup();
        self.asset_labels.0.insert(label, ids);
        Ok(())
    }

    #[must_use]
    pub fn assets_with_label(&self, label: &str) -> &[AssetId] {
        self.asset_labels.0.get(label).map_or(&[], Vec::as_slice)
    }

    pub fn labels(&self) -> impl ExactSizeIterator<Item = &str> {
        self.asset_labels.0.keys().map(String::as_str)
    }

    pub fn verify_parent(&self, base_build_id: [u8; 32]) -> Result<(), DistributionError> {
        if self.parent_build_id != base_build_id {
            return Err(DistributionError::ParentMismatch);
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), DistributionError> {
        check_features(self.required_features)?;
        if self.patch_policy.is_some() != (self.parent_build_id != [0; 32]) {
            return Err(Invalid("parent and patch policy must occur together"));
        }
        if self.tombstones.len() > MAX_NPAK_ENTRIES
            || (!self.tombstones.is_empty() && self.patch_policy.is_none())
        {
            return Err(Invalid("tombstone list"));
        }
        if self.additional_sections.len() > MAX_SECTIONS {
            return Err(Invalid("section count"));
        }
        let mut kinds = BTreeSet::from([
            Kind::PatchPolicy as u32,
            Kind::Tombstones as u32,
            Kind::AssetLabels as u32,
        ]);
        for section in &self.additional_sections {
            check_section(section.kind, section.flags)?;
            if !kinds.insert(section.kind) {
                return Err(Invalid("duplicate or reserved section"));
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, DistributionError> {
        self.validate()?;
        let count = self.additional_sections.len()
            + usize::from(self.patch_policy.is_some())
            + usize::from(!self.tombstones.is_empty())
            + usize::from(!self.asset_labels.0.is_empty());
        if count > MAX_SECTIONS {
            return Err(Invalid("section count"));
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"NDR1");
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&(HEADER as u32).to_le_bytes());
        bytes.extend_from_slice(&self.required_features.to_le_bytes());
        bytes.extend_from_slice(&self.optional_features.to_le_bytes());
        bytes.extend_from_slice(&self.manifest_digest);
        bytes.extend_from_slice(&self.parent_build_id);
        bytes.extend_from_slice(&(count as u32).to_le_bytes());
        bytes.extend_from_slice(&(HEADER as u64).to_le_bytes());
        bytes.resize(HEADER + count * ROW, 0);
        let mut cursor = HEADER;
        let mut row = |bytes: &mut [u8], kind: u32, flags: u32, len: usize| {
            if len > MAX_ASSET_BUILD_MANIFEST_BYTES - bytes.len() {
                return Err(Invalid("root length"));
            }
            let offset = bytes.len() as u64;
            let entry = &mut bytes[cursor..cursor + ROW];
            entry[..4].copy_from_slice(&kind.to_le_bytes());
            entry[4..8].copy_from_slice(&flags.to_le_bytes());
            entry[8..16].copy_from_slice(&offset.to_le_bytes());
            entry[16..].copy_from_slice(&(len as u64).to_le_bytes());
            cursor += ROW;
            Ok(())
        };
        if let Some(policy) = self.patch_policy {
            row(
                &mut bytes,
                Kind::PatchPolicy as u32,
                SECTION_FLAG_REQUIRED,
                5,
            )?;
            bytes.extend_from_slice(&policy.priority.to_le_bytes());
            bytes.push(policy.mode as u8);
        }
        if !self.tombstones.is_empty() {
            row(
                &mut bytes,
                Kind::Tombstones as u32,
                SECTION_FLAG_REQUIRED,
                self.tombstones.len() * 32,
            )?;
            for key in &self.tombstones {
                bytes.extend_from_slice(&key.to_bytes());
            }
        }
        if !self.asset_labels.0.is_empty() {
            let data = self
                .asset_labels
                .encode(MAX_ASSET_BUILD_MANIFEST_BYTES - bytes.len())?;
            row(&mut bytes, Kind::AssetLabels as u32, 0, data.len())?;
            bytes.extend_from_slice(&data);
        }
        for section in &self.additional_sections {
            row(&mut bytes, section.kind, section.flags, section.bytes.len())?;
            bytes.extend_from_slice(&section.bytes);
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DistributionError> {
        if !(HEADER..=MAX_ASSET_BUILD_MANIFEST_BYTES).contains(&bytes.len()) {
            return Err(Invalid("root length"));
        }
        let mut reader = ByteReader::new(bytes);
        reader.expect_header(b"NDR1", 1)?;
        let _minor = reader.u16()?;
        let header = reader.u32()? as usize;
        let required_features = reader.u64()?;
        check_features(required_features)?;
        let mut root = Self {
            required_features,
            optional_features: reader.u64()?,
            manifest_digest: reader.array()?,
            parent_build_id: reader.array()?,
            ..Self::default()
        };
        let count = reader.u32()? as usize;
        let table = usize::try_from(reader.u64()?).map_err(|_| Invalid("table offset"))?;
        if count > MAX_SECTIONS
            || !(HEADER..=table).contains(&header)
            || table > bytes.len()
            || count * ROW > bytes.len() - table
        {
            return Err(Invalid("section table"));
        }
        let end = table + count * ROW;
        let mut rows = ByteReader::new(&bytes[table..end]);
        let mut ranges = Vec::with_capacity(count);
        let mut seen = BTreeSet::new();
        for _ in 0..count {
            let kind = rows.u32()?;
            let flags = rows.u32()?;
            check_section(kind, flags)?;
            let offset = rows.u64()?;
            let length = rows.u64()?;
            let limit = offset
                .checked_add(length)
                .ok_or(Invalid("section overflow"))?;
            if offset < end as u64 || limit > bytes.len() as u64 {
                return Err(Invalid("section range"));
            }
            if !seen.insert(kind) {
                return Err(Invalid("duplicate section"));
            }
            ranges.push((offset as usize, limit as usize, kind, flags));
        }
        ranges.sort_unstable();
        let mut previous = end;
        for (start, limit, kind, flags) in ranges {
            if start < previous {
                return Err(Invalid("overlapping sections"));
            }
            previous = limit;
            let mut data = ByteReader::new(&bytes[start..limit]);
            if kind == Kind::AssetLabels as u32 && flags == 0 {
                root.asset_labels = AssetLabelIndex::decode(data)?;
            } else if kind == Kind::PatchPolicy as u32 {
                root.patch_policy = Some(PatchPolicy {
                    priority: data.i32()?,
                    mode: match data.u8()? {
                        0 => PatchMode::FullSnapshot,
                        1 => PatchMode::Overlay,
                        _ => return Err(Invalid("patch mode")),
                    },
                });
                data.finish()?;
            } else if kind == Kind::Tombstones as u32 {
                if data.remaining() > MAX_NPAK_ENTRIES * 32 || !data.remaining().is_multiple_of(32)
                {
                    return Err(Invalid("tombstone length"));
                }
                while data.remaining() != 0 {
                    let key = AssetProductRef::from_bytes(data.array()?)
                        .map_err(|_| Invalid("tombstone key"))?;
                    if root.tombstones.last().is_some_and(|last| *last >= key) {
                        return Err(Invalid("tombstone order"));
                    }
                    root.tombstones.insert(key);
                }
            }
        }
        root.validate()?;
        Ok(root)
    }
}
