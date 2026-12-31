//! Keep presentation sequences intact while trial shaping with the final run settings.
use super::*;
use std::collections::BTreeSet;

fn selector(ch: char) -> bool {
    matches!(ch as u32, 0xfe00..=0xfe0f | 0xe0100..=0xe01ef)
}
fn modifier(ch: char) -> bool {
    matches!(ch as u32, 0x1f3fb..=0x1f3ff)
}
fn strong(ch: char) -> Option<Script> {
    match unicode::script(ch as u32) {
        Script::COMMON | Script::INHERITED | Script::UNKNOWN => None,
        s => Some(s),
    }
}

fn clusters(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (start, first) = chars.next()?;
        let mut join = first == '\u{200d}';
        while let Some(&(_, ch)) = chars.peek() {
            if ch == '\u{200c}' {
                chars.next();
                break;
            }
            if !join && !marks::is_mark(ch) && !modifier(ch) && ch != '\u{200d}' {
                break;
            }
            join = ch == '\u{200d}';
            chars.next();
        }
        Some(start..chars.peek().map_or(text.len(), |&(offset, _)| offset))
    })
}

pub(super) struct RunShaper<'a> {
    run_index: usize,
    text: &'a str,
    script: Option<Script>,
    explicit_script: bool,
    pub(super) direction: Direction,
    features: Vec<Feature>,
    language: Option<Language>,
    buffer: Buffer,
}

impl<'a> RunShaper<'a> {
    pub(super) fn new(run: &'a FontRunSpec, run_index: usize) -> Result<Self, FontSubsetError> {
        let invalid = || FontSubsetError::InvalidInstance { run_index };
        let script = match run.script {
            Some(tag) => Some(Script::from_iso15924_tag(Tag::new(&tag)).ok_or_else(invalid)?),
            None => run.text.chars().find_map(strong),
        };
        let mut buffer = Buffer::new();
        let direction = match run.direction {
            FontRunDirection::Auto => {
                buffer.set_script(script);
                buffer.guess_segment_properties();
                buffer.direction()
            }
            FontRunDirection::Ltr => Direction::LeftToRight,
            FontRunDirection::Rtl => Direction::RightToLeft,
        };
        let language = run
            .language
            .as_ref()
            .map(|s| Language::new(s).ok_or_else(invalid))
            .transpose()?;
        let features = run
            .features
            .iter()
            .map(|f| Feature::new(Tag::new(&f.tag), f.value, ..))
            .collect();
        Ok(Self {
            run_index,
            text: &run.text,
            script,
            explicit_script: run.script.is_some(),
            direction,
            features,
            language,
            buffer,
        })
    }

    pub(super) fn shape(
        &mut self,
        face: &RunFace,
        bytes: Range<usize>,
        script: Option<Script>,
    ) -> Result<&Buffer, FontSubsetError> {
        let failed = || FontSubsetError::BufferFailure {
            run_index: self.run_index,
            start: bytes.start,
            face_index: face.index,
        };
        let buffer = &mut self.buffer;
        buffer.clear();
        buffer.set_script(script);
        buffer.set_direction(self.direction);
        buffer.set_language(self.language.clone());
        buffer.set_flags(harfrust::BufferFlags::REMOVE_DEFAULT_IGNORABLES);
        let mut count = 0;
        for (offset, ch) in self.text[bytes.clone()].char_indices() {
            buffer.push(
                ch as u32,
                u32::try_from(bytes.start + offset).map_err(|_| failed())?,
            );
            count += 1;
        }
        check_buffer(buffer, Some(count), failed)?;
        buffer.set_pre_context(&self.text[..bytes.start]);
        buffer.set_post_context(&self.text[bytes.end..]);
        harfrust::shape(
            &ShaperFont::new(&face.font),
            buffer,
            ShapeOptions::new().features(&self.features),
        )
        .map_err(|_| failed())?;
        check_buffer(buffer, None, failed)?;
        if buffer.glyph_infos().iter().any(|g| {
            !bytes.contains(&(g.cluster as usize))
                || !self.text.is_char_boundary(g.cluster as usize)
        }) {
            return Err(failed());
        }
        Ok(buffer)
    }

    fn select(
        &mut self,
        stack: &[RunFace],
        bytes: Range<usize>,
        script: Option<Script>,
    ) -> Result<(usize, bool), FontSubsetError> {
        let text = &self.text[bytes.clone()];
        let base = text.chars().next().expect("nonempty cluster");
        let mut partial = None;
        let mut rendered = None;
        let emoji = text.chars().any(modifier)
            || (text.contains('\u{200d}')
                && text
                    .chars()
                    .filter(|&ch| marks::extended_pictographic(ch))
                    .nth(1)
                    .is_some());
        for (slot, face) in stack.iter().enumerate() {
            let map = face.font.charmap();
            let nominal = |ch| map.map_unicode(ch).is_some_and(|id| id.to_u32() != 0);
            if nominal(base) {
                partial.get_or_insert(slot);
                // A single mapped scalar will be shaped in context with its neighbours.
                if text.len() == base.len_utf8() {
                    return Ok((slot, true));
                }
            } else if text.len() == base.len_utf8() {
                continue;
            }
            let mut last = base;
            let mut variants = true;
            let mut covered = true;
            for ch in text.chars() {
                if selector(ch) {
                    variants &= map.map_unicode_variant(last, ch).is_some();
                } else if DeliveryImporters::requires_glyph(ch) {
                    covered &= nominal(ch);
                }
                last = ch;
            }
            // Composition can render a cluster even when a decomposed mark has no cmap entry.
            let trial = self.shape(face, bytes.clone(), script)?;
            let infos = trial.glyph_infos();
            if infos.is_empty() || infos.iter().any(|g| g.glyph_id == 0) {
                continue;
            }
            if variants
                && (!emoji || infos.len() == 1)
                && (covered || infos.len() < text.chars().count())
            {
                return Ok((slot, true));
            }
            rendered.get_or_insert(slot);
        }
        Ok((rendered.or(partial).unwrap_or(0), false))
    }

    pub(super) fn segments(
        &mut self,
        stack: &[RunFace],
    ) -> Result<(Vec<Segment>, BTreeSet<u32>), FontSubsetError> {
        let mut result: Vec<Segment> = Vec::new();
        let mut missing = BTreeSet::new();
        let mut script = self.script;
        for bytes in clusters(self.text) {
            let text = &self.text[bytes.clone()];
            if !self.explicit_script {
                script = text.chars().find_map(strong).or(script);
            }
            let (slot, complete) = self.select(stack, bytes.clone(), script)?;
            if !complete && text.chars().any(DeliveryImporters::requires_glyph) {
                missing.insert(bytes.start as u32);
            }
            if let Some(last) = result.last_mut()
                && (last.slot, last.script) == (slot, script)
            {
                last.bytes.end = bytes.end;
            } else {
                result.push(Segment {
                    slot,
                    script,
                    bytes,
                });
            }
        }
        Ok((result, missing))
    }
}

fn check_buffer(
    buffer: &Buffer,
    input: Option<usize>,
    failed: impl FnOnce() -> FontSubsetError,
) -> Result<(), FontSubsetError> {
    let expected = input.unwrap_or_else(|| buffer.glyph_positions().len());
    if !buffer.allocation_successful() || buffer.glyph_infos().len() != expected {
        return Err(failed());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/delivery/font_clusters.rs"]
mod tests;
