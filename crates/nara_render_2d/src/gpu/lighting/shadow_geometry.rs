use nara_core::Vec2;

use crate::lighting::{ExtractedLightOccluder2d, owner_words};

const HEADER_WORDS: usize = 1;
const NODE_WORDS: usize = 2;
const CONTOUR_WORDS: usize = 3;
const EXCLUDE_OWNER: u32 = 1;
const FINITE_TOP: u32 = 2;

type Word = [u32; 4];

/// Packed arena shared by the storage-buffer and unsigned-texture shadow variants.
/// The header stores the end of the node array. Nodes link to contour records, and each
/// contour points to XY vertices packed two per word. All addresses count four-u32 words.
#[derive(Debug, Default)]
pub(super) struct ShadowGeometry {
    words: Vec<Word>,
    bounds: Vec<Leaf>,
}

impl ShadowGeometry {
    fn contour_base(occluders: &[ExtractedLightOccluder2d]) -> usize {
        let node_count = (2 * occluders.len()).saturating_sub(1);
        HEADER_WORDS + node_count * NODE_WORDS
    }

    fn word_count(occluders: &[ExtractedLightOccluder2d]) -> usize {
        let vertex_words: usize = occluders
            .iter()
            .map(|caster| caster.vertex_count().div_ceil(2))
            .sum();
        Self::contour_base(occluders) + occluders.len() * CONTOUR_WORDS + vertex_words
    }

    pub(super) fn byte_count(occluders: &[ExtractedLightOccluder2d]) -> u64 {
        (Self::word_count(occluders) * size_of::<Word>()) as u64
    }

    #[cfg(test)]
    pub(super) fn build(occluders: &[ExtractedLightOccluder2d]) -> Self {
        let mut geometry = Self::default();
        geometry.build_into(occluders);
        geometry
    }

    pub(super) fn build_into(&mut self, occluders: &[ExtractedLightOccluder2d]) {
        let contour_base = Self::contour_base(occluders);
        let vertex_base = contour_base + occluders.len() * CONTOUR_WORDS;
        let total_words = Self::word_count(occluders);
        self.words.clear();
        self.words.reserve(total_words);
        self.words.resize(vertex_base, [0; 4]);
        self.words[0][0] = contour_base as u32;

        self.bounds.clear();
        self.bounds.reserve(occluders.len());
        for (index, caster) in occluders.iter().enumerate() {
            let metadata = caster.metadata;
            let options = metadata.options;
            let flags = (u32::from(metadata.requires_owner()) * EXCLUDE_OWNER)
                | (u32::from(options.top.is_some()) * FINITE_TOP);
            let contour = contour_base + index * CONTOUR_WORDS;
            let [owner_lo, owner_hi] = owner_words(metadata.owner);
            self.words[contour] = [
                self.words.len() as u32,
                caster.vertex_count() as u32,
                options.occluder_mask,
                flags,
            ];
            self.words[contour + 1] = [
                owner_lo,
                owner_hi,
                options.top.unwrap_or(0.0).to_bits(),
                metadata.transmittance.reference_thickness.to_bits(),
            ];
            let [r, g, b] = metadata.transmission().to_array().map(f32::to_bits);
            self.words[contour + 2] = [r, g, b, 0];
            let mut vertices = caster.vertices();
            while let Some(first) = vertices.next() {
                let second = vertices.next().unwrap_or(Vec2::ZERO);
                self.words
                    .push([first.x, first.y, second.x, second.y].map(f32::to_bits));
            }
            self.bounds.push(Leaf {
                min: caster.min,
                max: caster.max,
                mask: options.occluder_mask,
                contour: contour as u32,
            });
        }

        if !self.bounds.is_empty() {
            write_subtree(&mut self.words, HEADER_WORDS, &mut self.bounds);
        }
    }

    pub(super) fn words(&self) -> &[[u32; 4]] {
        &self.words
    }

    #[cfg(test)]
    pub(super) fn capacities(&self) -> (usize, usize) {
        (self.words.capacity(), self.bounds.capacity())
    }
}

#[derive(Debug, Clone, Copy)]
struct Leaf {
    min: Vec2,
    max: Vec2,
    mask: u32,
    contour: u32,
}

/// Emits depth-first nodes with an absolute escape index so traversal needs no per-ray stack.
fn write_subtree(words: &mut [Word], node: usize, leaves: &mut [Leaf]) -> usize {
    let (min, max, mask) = leaves.iter().fold(
        (
            Vec2::splat(f32::INFINITY),
            Vec2::splat(f32::NEG_INFINITY),
            0,
        ),
        |(min, max, mask), leaf| (min.min(leaf.min), max.max(leaf.max), mask | leaf.mask),
    );
    let mut next = node + NODE_WORDS;
    let mut contour = 0;
    if let [leaf] = leaves {
        contour = leaf.contour;
    } else {
        let extent = max.as_dvec2() - min.as_dvec2();
        let axis = usize::from(extent.y > extent.x);
        let middle = leaves.len() / 2;
        let center = |leaf: &Leaf| f64::from(leaf.min[axis]) + f64::from(leaf.max[axis]);
        leaves.select_nth_unstable_by(middle, |a, b| {
            center(a)
                .total_cmp(&center(b))
                .then_with(|| a.contour.cmp(&b.contour))
        });
        let (left, right) = leaves.split_at_mut(middle);
        next = write_subtree(words, next, left);
        next = write_subtree(words, next, right);
    }

    words[node] = [min.x, min.y, max.x, max.y].map(f32::to_bits);
    words[node + 1] = [next as u32, contour, mask, 0];
    next
}

#[cfg(test)]
#[path = "../../../tests/unit/lighting/geometry.rs"]
mod tests;
