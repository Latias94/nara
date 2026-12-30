#![forbid(unsafe_code)]

use crate::delivery::DeliveryImporters;
use nara_asset_formats::font::FontFace;
use std::collections::BTreeSet;

/// Nominal scalar coverage across an ordered fallback stack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontCoverageReport {
    pub total_unique: usize,
    pub covered: usize,
    pub missing: Vec<char>,
}

impl DeliveryImporters {
    /// Audits visible scalars before cook. Contextual shaping still needs a run-level check.
    pub fn audit_font_corpus_coverage(faces: &[FontFace], corpus: &str) -> FontCoverageReport {
        let mut missing: BTreeSet<_> = corpus.chars().filter(|&ch| requires_glyph(ch)).collect();
        let total_unique = missing.len();
        for face in faces {
            if missing.is_empty() {
                break;
            }
            let map = face.charmap();
            missing.retain(|&ch| map.map(ch).is_none_or(|id| id.to_u32() == 0));
        }
        FontCoverageReport {
            total_unique,
            covered: total_unique - missing.len(),
            missing: missing.into_iter().collect(),
        }
    }
}

fn requires_glyph(ch: char) -> bool {
    // Format controls and variation selectors affect runs without needing standalone glyphs.
    !ch.is_control()
        && !ch.is_whitespace()
        && !matches!(ch as u32,
        0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2 |
        0x180b..=0x180f | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064 |
        0x2066..=0x206f | 0xfe00..=0xfe0f | 0xfeff | 0xfff9..=0xfffb |
        0x110bd | 0x110cd | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 |
        0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f | 0xe0100..=0xe01ef)
}

#[cfg(test)]
#[path = "../../../tests/unit/delivery/font_coverage.rs"]
mod tests;
