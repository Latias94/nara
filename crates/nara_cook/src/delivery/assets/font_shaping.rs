//! Shared original and subset shaping path. Stack indices always refer to the source stack.
use super::*;
use harfrust::{
    Buffer, Direction, Feature, Font, Language, Script, ShapeOptions, ShaperFont,
    font::{Blob, Variation},
    unicode,
};
use nara_asset_formats::font::{FontInstance, FontInstanceError};
use skrifa::MetadataProvider;
use std::{collections::btree_map::Entry, ops::Range, time::Instant};

#[path = "font_marks.rs"]
mod marks;

struct RunFace {
    index: usize,
    instance: FontInstanceId,
    font: Font,
}

struct Segment {
    slot: usize,
    script: Option<Script>,
    bytes: Range<usize>,
}

fn segments(text: &str, stack: &[RunFace], script: Option<Script>) -> Vec<Segment> {
    let maps: Vec<_> = stack.iter().map(|face| face.font.charmap()).collect();
    let mut result: Vec<Segment> = Vec::new();
    let mut active = script;
    for (offset, ch) in text.char_indices() {
        // Marks and joining controls participate in the base's shaping operation,
        // even when another face has a nominal mapping for the mark.
        if !result.is_empty() && (marks::is_mark(ch) || matches!(ch, '\u{200c}' | '\u{200d}')) {
            continue;
        }
        if script.is_none() {
            match unicode::script(ch as u32) {
                Script::COMMON | Script::INHERITED | Script::UNKNOWN => {}
                strong => {
                    if active.is_none() {
                        for segment in &mut result {
                            segment.script = Some(strong);
                        }
                    }
                    active = Some(strong);
                }
            }
        }
        let slot = maps
            .iter()
            .position(|map| map.map_unicode(ch).is_some_and(|id| id.to_u32() != 0))
            .unwrap_or(0);
        if let Some(last) = result.last_mut() {
            if (last.slot, last.script) == (slot, active) {
                continue;
            }
            last.bytes.end = offset;
        }
        result.push(Segment {
            slot,
            script: active,
            bytes: offset..text.len(),
        });
    }
    result
}

fn load(face: &FontFace) -> Option<Font> {
    Font::new(Blob::Shared(face.shared_bytes()), face.face_index())
}

type InstanceFonts = BTreeMap<(usize, FontInstanceId), Font>;
type CorpusUsage = BTreeMap<(usize, FontInstanceId), Usage>;

fn candidate_font(
    artifact: &FontSubsetArtifact,
    instance: &FontInstance,
    index: usize,
    run_index: usize,
) -> Result<Font, FontSubsetError> {
    let face = instance.face();
    let bad = || FontSubsetError::InvalidSubsetOutput { face_index: index };
    if artifact.source_face_id != face.id() || artifact.instance_id != instance.id() {
        return Err(bad());
    }
    // skera emits a standalone SFNT even for a collection input.
    let subset = FontFace::from_bytes(artifact.subset_bytes.clone(), 0).map_err(|_| bad())?;
    let font = load(&subset).ok_or_else(bad)?;
    // A static fallback can legitimately lack the axes of a variable primary.
    // Compare each candidate to its own source, including for default values.
    if !instance.variation_coords().is_empty() {
        let source = FontRef::from_index(&face.bytes, face.face_index()).map_err(|_| bad())?;
        for &(tag, _) in instance.variation_coords() {
            let tag = Tag::new(&tag);
            if source.axes().get_by_tag(tag).is_some() && font.axes().get_by_tag(tag).is_none() {
                return Err(FontSubsetError::ParityMismatch {
                    run_index,
                    glyph_index: 0,
                    detail: format!("face {index} lost variation axis {tag:?}"),
                });
            }
        }
    }
    Ok(font)
}

fn run_stack(
    faces: &[FontFace],
    run_index: usize,
    run: &FontRunSpec,
    candidates: Option<&FontSubsets>,
    fonts: &mut InstanceFonts,
) -> Result<Vec<RunFace>, FontSubsetError> {
    let invalid = || FontSubsetError::InvalidInstance { run_index };
    let mut stack = Vec::new();
    for (index, face) in faces.iter().enumerate() {
        let instance =
            FontInstance::new(face.clone(), run.variations.iter().copied()).map_err(|error| {
                let (FontInstanceError::DuplicateAxis(tag) | FontInstanceError::NonFinite(tag)) =
                    error;
                FontSubsetError::InvalidVariation { run_index, tag }
            })?;
        let key = (index, instance.id());
        let font = match fonts.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let base = if let Some(subsets) = candidates {
                    let Some(artifact) = subsets.get(&key) else {
                        continue;
                    };
                    candidate_font(artifact, &instance, index, run_index)?
                } else {
                    load(face).ok_or_else(invalid)?
                };
                let coords = instance
                    .variation_coords()
                    .iter()
                    .map(|&(tag, value)| Variation::new(Tag::new(&tag), value));
                entry.insert(base.instance_builder().variations(coords).build())
            }
        };
        stack.push(RunFace {
            index,
            instance: instance.id(),
            font: font.clone(),
        });
    }
    if stack.is_empty() && !run.text.is_empty() {
        return Err(FontSubsetError::ParityMismatch {
            run_index,
            glyph_index: 0,
            detail: "no candidate face for run".into(),
        });
    }
    if candidates.is_some() {
        return Ok(stack);
    }
    for &(tag, value) in &run.variations {
        if !stack.iter().any(|face| {
            face.font
                .axes()
                .get_by_tag(Tag::new(&tag))
                .is_some_and(|axis| (axis.min_value()..=axis.max_value()).contains(&value))
        }) {
            return Err(FontSubsetError::InvalidVariation { run_index, tag });
        }
    }
    Ok(stack)
}

fn shape_run(
    stack: &[RunFace],
    run_index: usize,
    run: &FontRunSpec,
    mut usage: Option<&mut CorpusUsage>,
) -> Result<ShapedRunRecord, FontSubsetError> {
    let invalid = || FontSubsetError::InvalidInstance { run_index };
    let script = run
        .script
        .map(|tag| Script::from_iso15924_tag(Tag::new(&tag)).ok_or_else(invalid))
        .transpose()?;
    let language = run
        .language
        .as_ref()
        .map(|s| Language::new(s).ok_or_else(invalid))
        .transpose()?;
    let features: Vec<_> = run
        .features
        .iter()
        .map(|f| Feature::new(Tag::new(&f.tag), f.value, ..))
        .collect();
    let mut segments = segments(&run.text, stack, script);
    let mut buffer = Buffer::new();
    let direction = match run.direction {
        FontRunDirection::Auto => {
            buffer.set_script(segments.first().and_then(|s| s.script));
            buffer.guess_segment_properties();
            buffer.direction()
        }
        FontRunDirection::Ltr => Direction::LeftToRight,
        FontRunDirection::Rtl => Direction::RightToLeft,
    };
    if direction == Direction::RightToLeft {
        segments.reverse();
    }
    let mut glyphs = Vec::new();
    for segment in segments {
        let start = Instant::now();
        let face = &stack[segment.slot];
        let text = &run.text[segment.bytes.clone()];
        buffer.clear();
        buffer.set_script(segment.script);
        buffer.set_direction(direction);
        buffer.set_language(language.clone());
        for (offset, ch) in text.char_indices() {
            let cluster = u32::try_from(segment.bytes.start + offset).map_err(|_| invalid())?;
            buffer.push(ch as u32, cluster);
        }
        buffer.set_pre_context(&run.text[..segment.bytes.start]);
        buffer.set_post_context(&run.text[segment.bytes.end..]);
        harfrust::shape(
            &ShaperFont::new(&face.font),
            &mut buffer,
            ShapeOptions::new().features(&features),
        )
        .map_err(|_| invalid())?;
        if let Some(usage) = usage.as_deref_mut() {
            let used = usage.entry((face.index, face.instance)).or_default();
            used.latency += start.elapsed();
            used.selections += 1;
            used.scalars.extend_unsorted(text.chars().map(u32::from));
            used.features
                .extend_unsorted(features.iter().map(|f| f.tag));
            used.glyphs.extend_unsorted(
                buffer
                    .glyph_infos()
                    .iter()
                    .map(|info| GlyphId::new(info.glyph_id)),
            );
        }
        glyphs.extend(
            buffer
                .glyph_infos()
                .iter()
                .zip(buffer.glyph_positions())
                .map(|(info, pos)| ShapedGlyphPlacement {
                    face_index: face.index,
                    glyph_id: info.glyph_id,
                    cluster: info.cluster,
                    x_advance: pos.x_advance,
                    y_advance: pos.y_advance,
                    x_offset: pos.x_offset,
                    y_offset: pos.y_offset,
                }),
        );
    }
    Ok(ShapedRunRecord { run_index, glyphs })
}

pub(super) fn shape(
    faces: &[FontFace],
    runs: &[FontRunSpec],
    mut usage: Option<&mut CorpusUsage>,
) -> Result<Vec<ShapedRunRecord>, FontSubsetError> {
    if faces.is_empty() {
        return Err(FontSubsetError::EmptyFaceStack);
    }
    let mut fonts = BTreeMap::new();
    runs.iter()
        .enumerate()
        .map(|(run_index, run)| {
            let stack = run_stack(faces, run_index, run, None, &mut fonts)?;
            shape_run(&stack, run_index, run, usage.as_deref_mut())
        })
        .collect()
}

/// Recompute fallback and shaping from the candidate SFNTs. Never fill gaps
/// from the original fonts, even if a candidate is absent from the stack.
pub fn verify_subset_shaping_parity(
    faces: &[FontFace],
    runs: &[FontRunSpec],
    original: &[ShapedRunRecord],
    candidates: &FontSubsets,
) -> Result<(), FontSubsetError> {
    if faces.is_empty() {
        return Err(FontSubsetError::EmptyFaceStack);
    }
    if original.len() != runs.len() {
        return Err(FontSubsetError::ParityMismatch {
            run_index: original.len().min(runs.len()),
            glyph_index: 0,
            detail: "run count changed".into(),
        });
    }
    // Bound the second pass to one record at a time and fail at the first difference.
    let mut fonts = BTreeMap::new();
    for (run_index, (before, run)) in original.iter().zip(runs).enumerate() {
        let stack = run_stack(faces, run_index, run, Some(candidates), &mut fonts)?;
        let after = shape_run(&stack, run_index, run, None)?;
        let mismatch = |glyph_index, detail| FontSubsetError::ParityMismatch {
            run_index: after.run_index,
            glyph_index,
            detail,
        };
        if before.run_index != after.run_index {
            return Err(mismatch(0, "run index changed".into()));
        }
        let maps: BTreeMap<_, _> = stack
            .iter()
            .map(|face| {
                (
                    face.index,
                    &candidates[&(face.index, face.instance)].glyph_remap,
                )
            })
            .collect();
        for (glyph_index, (&source, candidate)) in
            before.glyphs.iter().zip(&after.glyphs).enumerate()
        {
            let glyph_id = maps
                .get(&source.face_index)
                .and_then(|map| map.get(&source.glyph_id))
                .copied()
                .ok_or_else(|| mismatch(glyph_index, format!("no remap for {source:?}")))?;
            let expected = ShapedGlyphPlacement { glyph_id, ..source };
            if expected != *candidate {
                return Err(mismatch(
                    glyph_index,
                    format!("expected {expected:?}, got {candidate:?}"),
                ));
            }
        }
        if before.glyphs.len() != after.glyphs.len() {
            return Err(mismatch(
                before.glyphs.len().min(after.glyphs.len()),
                format!(
                    "glyph count changed from {} to {}",
                    before.glyphs.len(),
                    after.glyphs.len()
                ),
            ));
        }
    }
    Ok(())
}
