//! Offline SFNT subsetting with mandatory shaping parity before publication.
#![forbid(unsafe_code)]

use std::{collections::BTreeMap, sync::Arc};

use nara_asset_formats::font::{FontFace, FontFaceId, FontInstanceId};
use skera::{Plan, SubsetFlags};
use skrifa::{FontRef, GlyphId, Tag, raw::collections::IntSet};

use crate::DeliveryImporters;

#[path = "font_shaping.rs"]
mod shaping;
#[path = "font_validation.rs"]
mod validation;
pub use shaping::verify_subset_shaping_parity;

pub const FONT_SUBSET_SETTINGS_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontRunDirection {
    #[default]
    Auto,
    Ltr,
    Rtl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontFeatureSetting {
    pub tag: [u8; 4],
    pub value: u32,
}

/// One directional run, with optional ISO 15924 script and BCP 47 language.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FontRunSpec {
    pub text: String,
    pub language: Option<String>,
    pub script: Option<[u8; 4]>,
    pub direction: FontRunDirection,
    pub features: Vec<FontFeatureSetting>,
    pub variations: Vec<([u8; 4], f32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontSubsetLimits {
    pub max_corpus_bytes: usize,
    pub max_runs: usize,
    pub max_instances: usize,
    pub max_output_bytes: usize,
    /// Offline audits may inspect incomplete runs. Published shards require zero.
    pub max_unrendered_clusters: usize,
}

impl FontSubsetLimits {
    fn check_corpus(self, runs: &[FontRunSpec]) -> Result<(), FontSubsetError> {
        if runs.len() > self.max_runs {
            return Err(FontSubsetError::LimitExceeded {
                resource: "runs",
                limit: self.max_runs,
            });
        }
        let bytes = runs
            .iter()
            .fold(0usize, |sum, run| sum.saturating_add(run.text.len()));
        if bytes > self.max_corpus_bytes {
            return Err(FontSubsetError::LimitExceeded {
                resource: "corpus bytes",
                limit: self.max_corpus_bytes,
            });
        }
        Ok(())
    }
}

impl Default for FontSubsetLimits {
    fn default() -> Self {
        Self {
            max_corpus_bytes: 16 << 20,
            max_runs: 65536,
            max_instances: 256,
            max_output_bytes: 256 << 20,
            max_unrendered_clusters: usize::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontSubsetSettings {
    /// Resource admission only. Does not change the bytes of an admitted subset.
    pub limits: FontSubsetLimits,
    pub retain_glyph_ids: bool,
    pub drop_hints: bool,
    pub keep_layout_closure: bool,
}

impl Default for FontSubsetSettings {
    fn default() -> Self {
        Self {
            limits: FontSubsetLimits::default(),
            retain_glyph_ids: false,
            drop_hints: false,
            keep_layout_closure: true,
        }
    }
}

impl FontSubsetSettings {
    pub fn settings_digest(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.font.subset.settings");
        hash.update(&FONT_SUBSET_SETTINGS_VERSION.to_le_bytes());
        hash.update(&[
            self.retain_glyph_ids as u8,
            self.drop_hints as u8,
            self.keep_layout_closure as u8,
        ]);
        *hash.finalize().as_bytes()
    }

    fn flags(self) -> SubsetFlags {
        let mut flags = SubsetFlags::default();
        if self.retain_glyph_ids {
            flags |= SubsetFlags::SUBSET_FLAGS_RETAIN_GIDS;
        }
        if self.drop_hints {
            flags |= SubsetFlags::SUBSET_FLAGS_NO_HINTING;
        }
        if !self.keep_layout_closure {
            flags |= SubsetFlags::SUBSET_FLAGS_NO_LAYOUT_CLOSURE;
        }
        flags
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapedGlyphPlacement {
    pub face_index: usize,
    pub glyph_id: u32,
    /// UTF-8 byte offset in the complete input run.
    pub cluster: u32,
    pub x_advance: i32,
    pub y_advance: i32,
    pub x_offset: i32,
    pub y_offset: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShapedRunRecord {
    pub run_index: usize,
    pub glyphs: Vec<ShapedGlyphPlacement>,
    /// UTF-8 starts of visible clusters missing glyphs or the requested presentation.
    pub unrendered_clusters: Vec<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontSubsetTelemetry {
    pub corpus_runs: usize,
    pub missing_scalars: Arc<[char]>,
    /// Number of segments selected from this non-primary face instance.
    pub fallback_selections: usize,
    pub unique_glyphs: usize,
    pub original_bytes: usize,
    pub subset_bytes: usize,
    pub shaping_latency_us: u64,
}

#[derive(Debug)]
pub struct FontSubsetArtifact {
    pub source_face_id: FontFaceId,
    pub instance_id: FontInstanceId,
    pub subset_bytes: Arc<[u8]>,
    pub subset_digest: [u8; 32],
    pub glyph_remap: BTreeMap<u32, u32>,
    pub settings_digest: [u8; 32],
    pub telemetry: FontSubsetTelemetry,
}

/// Sparse stack positions are retained even when an earlier face was never used.
/// A variable face can contribute more than one independently bakeable instance.
pub type FontSubsets = BTreeMap<(usize, FontInstanceId), FontSubsetArtifact>;

#[derive(Debug)]
pub struct FontSubsetCook {
    pub runs: Vec<ShapedRunRecord>,
    pub artifacts: FontSubsets,
}

#[derive(Debug, thiserror::Error)]
pub enum FontSubsetError {
    #[error("font fallback stack is empty")]
    EmptyFaceStack,
    #[error("unrendered visible cluster in run {run_index} at byte {cluster}")]
    UnrenderedCluster { run_index: usize, cluster: u32 },
    #[error("font cook {resource} exceeds {limit}")]
    LimitExceeded {
        resource: &'static str,
        limit: usize,
    },
    #[error("incomplete shaping of run {run_index}, segment at byte {start}, face {face_index}")]
    BufferFailure {
        run_index: usize,
        start: usize,
        face_index: usize,
    },
    #[error("invalid source font at stack position {face_index}: {detail}")]
    InvalidSource {
        face_index: usize,
        detail: &'static str,
    },
    #[error("invalid font or shaping parameters for run {run_index}")]
    InvalidInstance { run_index: usize },
    #[error("invalid variation in run {run_index} for axis {tag:?}")]
    InvalidVariation { run_index: usize, tag: [u8; 4] },
    #[error("cannot subset face {face_index}: {detail}")]
    SubsetFailed { face_index: usize, detail: String },
    #[error("invalid subset SFNT at stack position {face_index}")]
    InvalidSubsetOutput { face_index: usize },
    #[error("shaping mismatch in run {run_index} at glyph {glyph_index}: {detail}")]
    ParityMismatch {
        run_index: usize,
        glyph_index: usize,
        detail: String,
    },
}

#[derive(Default)]
struct Usage {
    glyphs: IntSet<GlyphId>,
    scalars: IntSet<u32>,
    features: IntSet<Tag>,
    selections: usize,
    latency: std::time::Duration,
}

/// Shape without subsetting, for example to qualify a separately cooked shard.
pub fn shape_font_corpus(
    faces: &[FontFace],
    runs: &[FontRunSpec],
) -> Result<Vec<ShapedRunRecord>, FontSubsetError> {
    let limits = FontSubsetLimits::default();
    limits.check_corpus(runs)?;
    shaping::shape(faces, runs, None, limits)
}

/// Collect exact original placements and return artifacts only after a second shaping pass.
pub fn cook_font_subsets(
    faces: &[FontFace],
    runs: &[FontRunSpec],
    settings: FontSubsetSettings,
) -> Result<FontSubsetCook, FontSubsetError> {
    settings.limits.check_corpus(runs)?;
    let audit =
        DeliveryImporters::audit_font_scalars(faces, runs.iter().flat_map(|run| run.text.chars()));
    let missing_scalars: Arc<[char]> = audit.missing.into();
    let mut total_bytes = 0usize;
    let settings_digest = settings.settings_digest();
    let mut usage = BTreeMap::new();
    let records = shaping::shape(faces, runs, Some(&mut usage), settings.limits)?;
    let mut remaining = settings.limits.max_unrendered_clusters;
    for record in &records {
        if let Some(&cluster) = record.unrendered_clusters.get(remaining) {
            return Err(FontSubsetError::UnrenderedCluster {
                run_index: record.run_index,
                cluster,
            });
        }
        remaining -= record.unrendered_clusters.len();
    }
    let mut artifacts = FontSubsets::new();
    for ((face_index, instance_id), mut used) in usage {
        let face = &faces[face_index];
        let failure = |detail| FontSubsetError::SubsetFailed { face_index, detail };
        let font = FontRef::from_index(&face.bytes, face.face_index())
            .map_err(|e| failure(e.to_string()))?;
        validation::check_plan(&font, face_index, &used)?;
        used.features
            .extend_unsorted(skera::DEFAULT_LAYOUT_FEATURES.iter().copied());
        // Keep all script systems and variable tables. The instance is applied by
        // the shaper on both passes, never pinned to a static outline here.
        let plan = Plan::new(
            &used.glyphs,
            &used.scalars,
            &font,
            settings.flags(),
            &skera::DEFAULT_DROP_TABLES.iter().copied().collect(),
            &IntSet::all(),
            &used.features,
            &IntSet::all(),
            &IntSet::all(),
        );
        let subset_bytes = skera::subset_font(&font, &plan).map_err(|e| failure(e.to_string()))?;
        total_bytes = total_bytes.saturating_add(subset_bytes.len());
        if total_bytes > settings.limits.max_output_bytes {
            return Err(FontSubsetError::LimitExceeded {
                resource: "output bytes",
                limit: settings.limits.max_output_bytes,
            });
        }
        let glyph_remap = plan
            .old_to_new_glyph_mapping()
            .map(|(old, new)| (old.to_u32(), new.to_u32()))
            .collect();
        let telemetry = FontSubsetTelemetry {
            corpus_runs: runs.len(),
            missing_scalars: missing_scalars.clone(),
            fallback_selections: if face_index == 0 { 0 } else { used.selections },
            unique_glyphs: used.glyphs.len() as usize,
            original_bytes: face.byte_len(),
            subset_bytes: subset_bytes.len(),
            shaping_latency_us: used.latency.as_micros().min(u64::MAX as u128) as u64,
        };
        artifacts.insert(
            (face_index, instance_id),
            FontSubsetArtifact {
                source_face_id: face.id(),
                instance_id,
                subset_digest: *blake3::hash(&subset_bytes).as_bytes(),
                subset_bytes: subset_bytes.into(),
                glyph_remap,
                settings_digest,
                telemetry,
            },
        );
    }
    verify_subset_shaping_parity(faces, runs, &records, &artifacts)?;
    Ok(FontSubsetCook {
        runs: records,
        artifacts,
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/delivery/font_subset.rs"]
mod tests;
