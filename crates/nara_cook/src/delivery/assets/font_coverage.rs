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
        Self::audit_font_scalars(faces, corpus.chars())
    }

    pub(crate) fn audit_font_scalars(
        faces: &[FontFace],
        scalars: impl Iterator<Item = char>,
    ) -> FontCoverageReport {
        let mut missing: BTreeSet<_> = scalars.filter(|&ch| Self::requires_glyph(ch)).collect();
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

    pub(crate) fn requires_glyph(ch: char) -> bool {
        // Unicode 17.0 DerivedCoreProperties.txt, Default_Ignorable_Code_Point.
        // Some format characters (e.g. U+0600) have visible glyphs.
        !ch.is_control()
            && !ch.is_whitespace()
            && !matches!(ch as u32,
        0xad | 0x34f | 0x61c | 0x115f..=0x1160 | 0x17b4..=0x17b5 |
        0x180b..=0x180f | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f |
        0x3164 | 0xfe00..=0xfe0f | 0xfeff | 0xffa0 | 0xfff0..=0xfff8 |
        0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0000..=0xe0fff)
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/delivery/font_coverage.rs"]
mod tests;
