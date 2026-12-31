//! Shared original and subset shaping path. Stack indices always refer to the source stack.
use super::*;
use harfrust::{
    Buffer, Direction, Feature, Font, Language, Script, ShapeOptions, ShaperFont,
    font::{Blob, Variation},
    unicode,
};
use nara_asset_formats::font::{FontInstance, FontInstanceError};

use std::{collections::btree_map::Entry, ops::Range, time::Instant};

#[path = "font_clusters.rs"]
mod clusters;
#[path = "font_marks.rs"]
mod marks;
use clusters::RunShaper;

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

fn load(face: &FontFace) -> Option<Font> {
    Font::new(Blob::Shared(face.shared_bytes()), face.face_index())
}

type InstanceFonts = BTreeMap<(usize, FontInstanceId), Font>;
type CorpusUsage = BTreeMap<(usize, FontInstanceId), Usage>;

fn run_stack(
    faces: &[FontFace],
    run_index: usize,
    run: &FontRunSpec,
    candidates: Option<&FontSubsets>,
    fonts: &mut InstanceFonts,
    max_instances: usize,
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
        let at_limit = fonts.len() >= max_instances;
        let font = match fonts.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let base = if let Some(subsets) = candidates {
                    let Some(artifact) = subsets.get(&key) else {
                        continue;
                    };
                    validation::candidate(artifact, &instance, index, run_index)?
                } else {
                    if at_limit {
                        return Err(FontSubsetError::LimitExceeded {
                            resource: "instances",
                            limit: max_instances,
                        });
                    }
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
    for &(tag, _) in &run.variations {
        if !stack
            .iter()
            .any(|face| face.font.axes().get_by_tag(Tag::new(&tag)).is_some())
        {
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
    let mut shaper = RunShaper::new(run, run_index)?;
    let (mut segments, mut missing) = shaper.segments(stack)?;
    if shaper.direction == Direction::RightToLeft {
        segments.reverse();
    }
    let mut glyphs = Vec::new();
    for segment in segments {
        let start = Instant::now();
        let face = &stack[segment.slot];
        for &(tag, value) in &run.variations {
            if let Some(axis) = face.font.axes().get_by_tag(Tag::new(&tag))
                && !(axis.min_value()..=axis.max_value()).contains(&value)
            {
                return Err(FontSubsetError::InvalidVariation { run_index, tag });
            }
        }
        let text = &run.text[segment.bytes.clone()];
        let buffer = shaper.shape(face, segment.bytes.clone(), segment.script)?;
        for info in buffer.glyph_infos() {
            if info.glyph_id == 0
                && let Some(ch) = run.text[info.cluster as usize..].chars().next()
                && DeliveryImporters::requires_glyph(ch)
            {
                missing.insert(info.cluster);
            }
        }
        if let Some(usage) = usage.as_deref_mut() {
            let used = usage.entry((face.index, face.instance)).or_default();
            used.latency += start.elapsed();
            used.selections += 1;
            used.scalars.extend_unsorted(text.chars().map(u32::from));
            used.features
                .extend_unsorted(run.features.iter().map(|f| Tag::new(&f.tag)));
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
    Ok(ShapedRunRecord {
        run_index,
        glyphs,
        unrendered_clusters: missing.into_iter().collect(),
    })
}

pub(super) fn shape(
    faces: &[FontFace],
    runs: &[FontRunSpec],
    mut usage: Option<&mut CorpusUsage>,
    limits: FontSubsetLimits,
) -> Result<Vec<ShapedRunRecord>, FontSubsetError> {
    if faces.is_empty() {
        return Err(FontSubsetError::EmptyFaceStack);
    }

    let mut fonts = BTreeMap::new();
    runs.iter()
        .enumerate()
        .map(|(run_index, run)| {
            let stack = run_stack(
                faces,
                run_index,
                run,
                None,
                &mut fonts,
                limits.max_instances,
            )?;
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
        let stack = run_stack(
            faces,
            run_index,
            run,
            Some(candidates),
            &mut fonts,
            candidates.len(),
        )?;
        let after = shape_run(&stack, run_index, run, None)?;
        let mismatch = |glyph_index, detail| FontSubsetError::ParityMismatch {
            run_index: after.run_index,
            glyph_index,
            detail,
        };
        if before.unrendered_clusters != after.unrendered_clusters {
            return Err(mismatch(0, "unrendered clusters changed".into()));
        }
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
