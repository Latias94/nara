//! Validate Skera's infallible plan inputs and independently verify candidate identities.
use super::*;
use nara_asset_formats::font::FontInstance;
use skrifa::{
    MetadataProvider,
    charmap::MapVariant,
    instance::{Location, LocationRef, Size},
    outline::{DrawSettings, OutlinePen},
    raw::TableProvider,
};
use std::collections::BTreeSet;

fn glyph_count(font: &FontRef<'_>) -> Option<u32> {
    let count = font.selected_maxp().ok()?.num_glyphs();
    if count == 0 {
        return None;
    }
    font.head().ok()?;
    font.selected_hhea().ok()?;
    font.h_glyph_metric_records()
        .ok()?
        .advance(GlyphId::new(count - 1))?;
    font.cmap().ok()?;
    font.name().ok()?;
    // Skera uses max(loca.len(), selected_maxp.num_glyphs()). Reject
    // inconsistent directories instead of letting phantom IDs enter its map.
    if font.table_data(Tag::new(b"glyf")).is_some() || font.table_data(Tag::new(b"GLYF")).is_some()
    {
        if font.selected_glyf_loca(None).ok()?.1.len() != count as usize {
            return None;
        }
    } else if font.cff().is_err() && font.cff2().is_err() {
        return None;
    }
    Some(count)
}

pub(super) fn check_plan(
    font: &FontRef<'_>,
    face_index: usize,
    usage: &Usage,
) -> Result<(), FontSubsetError> {
    let invalid = |detail| FontSubsetError::InvalidSource { face_index, detail };
    let count = glyph_count(font).ok_or_else(|| invalid("missing or inconsistent SFNT tables"))?;
    let map = font.charmap();
    // Skera expands Unicode closure (including mirrored characters), then
    // iterates the entire cmap and indexes its glyph map without a Result.
    if usage.glyphs.iter().any(|id| id.to_u32() >= count)
        || usage
            .scalars
            .iter()
            .any(|cp| map.map(cp).is_some_and(|id| id.to_u32() >= count))
        || map.mappings().any(|(_, id)| id.to_u32() >= count)
        || map.variant_mappings().any(
            |(_, _, variant)| matches!(variant, MapVariant::Variant(id) if id.to_u32() >= count),
        )
    {
        return Err(invalid("glyph ID outside the selected glyph directory"));
    }
    Ok(())
}

pub(super) fn candidate(
    artifact: &FontSubsetArtifact,
    instance: &FontInstance,
    index: usize,
    run_index: usize,
) -> Result<harfrust::Font, FontSubsetError> {
    let face = instance.face();
    let invalid = || FontSubsetError::InvalidSubsetOutput { face_index: index };
    let mismatch = |detail: &str| FontSubsetError::ParityMismatch {
        run_index,
        glyph_index: 0,
        detail: format!("face {index}: {detail}"),
    };
    if artifact.source_face_id != face.id()
        || artifact.instance_id != instance.id()
        || artifact.subset_digest != *blake3::hash(&artifact.subset_bytes).as_bytes()
    {
        return Err(invalid());
    }
    let bytes = &artifact.subset_bytes;
    FontFace::validate_bytes(bytes, 0).map_err(|_| invalid())?;
    let source = FontRef::from_index(&face.bytes, face.face_index()).map_err(|_| invalid())?;
    let subset = FontRef::new(bytes).map_err(|_| invalid())?;
    let before = glyph_count(&source).ok_or_else(invalid)?;
    let after = glyph_count(&subset).ok_or_else(invalid)?;
    let mut targets = BTreeSet::new();
    if artifact.glyph_remap.get(&0) != Some(&0)
        || artifact.glyph_remap.iter().any(|(&old, &new)| {
            old >= before || new >= after || (old != 0 && new == 0) || !targets.insert(new)
        })
    {
        return Err(mismatch("invalid glyph remapping"));
    }
    let coords = instance
        .variation_coords()
        .iter()
        .map(|&(tag, value)| (Tag::new(&tag), value));
    let original = source.axes().location(coords.clone());
    let cooked = subset.axes().location(coords);
    let axis_definition = |axis: skrifa::Axis| {
        (
            axis.tag(),
            axis.min_value(),
            axis.default_value(),
            axis.max_value(),
        )
    };
    if original.coords() != cooked.coords()
        || source
            .axes()
            .iter()
            .map(axis_definition)
            .ne(subset.axes().iter().map(axis_definition))
    {
        return Err(mismatch("variation axes or normalized coordinates changed"));
    }
    if !LocationRef::from(&original).is_default() {
        if (source.selected_gvar().is_ok() && subset.selected_gvar().is_err())
            || (source.cff2().is_ok() && subset.cff2().is_err())
        {
            return Err(mismatch("missing variable outlines"));
        }
        for (&old, &new) in &artifact.glyph_remap {
            if old == 0 {
                continue;
            }
            let expected = outline(&source, &original, old)
                .ok_or_else(|| mismatch("unreadable original outline"))?;
            if Some(expected) != outline(&subset, &cooked, new) {
                return Err(mismatch("variable outline geometry changed"));
            }
        }
    }
    // Blob needs a sized AsRef<[u8]> owner. The inner Arc shares the immutable SFNT.
    harfrust::Font::new(harfrust::font::Blob::Shared(Arc::new(bytes.clone())), 0)
        .ok_or_else(invalid)
}

fn outline(font: &FontRef<'_>, location: &Location, gid: u32) -> Option<blake3::Hash> {
    let glyph = font.outline_glyphs().get(GlyphId::new(gid))?;
    let mut pen = Geometry(blake3::Hasher::new());
    glyph
        .draw(DrawSettings::unhinted(Size::unscaled(), location), &mut pen)
        .ok()?;
    Some(pen.0.finalize())
}

struct Geometry(blake3::Hasher);
impl Geometry {
    fn command(&mut self, verb: u8, coords: &[f32]) {
        self.0.update(&[verb]);
        for &v in coords {
            self.0.update(&if v == 0. { 0f32 } else { v }.to_le_bytes());
        }
    }
}
impl OutlinePen for Geometry {
    fn move_to(&mut self, x: f32, y: f32) {
        self.command(0, &[x, y]);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.command(1, &[x, y]);
    }
    fn quad_to(&mut self, x: f32, y: f32, a: f32, b: f32) {
        self.command(2, &[x, y, a, b]);
    }
    fn curve_to(&mut self, x: f32, y: f32, a: f32, b: f32, c: f32, d: f32) {
        self.command(3, &[x, y, a, b, c, d]);
    }
    fn close(&mut self) {
        self.command(4, &[]);
    }
}
