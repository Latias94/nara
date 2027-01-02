//! Layer visibility masks, mobility filtering and shadow LOD selection.

use super::*;

pub(super) const STATIC_SPAN_BIT: u8 = 0x80;
pub(super) const REPLACEMENT_HOLD_BIT: u8 = 0x40;

#[cfg(test)]
#[inline]
pub(super) fn pack_span_lod(base_lod: u8, mask: StaticCascadeMask) -> u8 {
    pack_span_lod_with_hold(base_lod, mask, false)
}

#[inline]
pub(super) fn pack_span_lod_with_hold(
    base_lod: u8,
    mask: StaticCascadeMask,
    hold_replacement: bool,
) -> u8 {
    (base_lod & 0x3f)
        | if mask == StaticCascadeMask::ALL {
            STATIC_SPAN_BIT
        } else {
            0
        }
        | if hold_replacement {
            REPLACEMENT_HOLD_BIT
        } else {
            0
        }
}

#[inline]
pub(super) fn span_is_static(base_lod: u8) -> bool {
    (base_lod & STATIC_SPAN_BIT) != 0
}

#[inline]
pub(super) fn span_holds_replacement(base_lod: u8) -> bool {
    (base_lod & REPLACEMENT_HOLD_BIT) != 0
}

#[inline]
pub(super) fn unpack_span_lod(base_lod: u8) -> u8 {
    base_lod & 0x3f
}

#[cfg(test)]
pub(super) fn layer_spans(
    spans: &[ShadowCommand],
    layer: usize,
    bias: bool,
    effective: impl Fn(u32, usize) -> usize,
) -> impl Iterator<Item = (u32, usize, Range<u32>)> {
    layer_spans_filtered(spans, layer, bias, None, move |id, lod, _| {
        effective(id, lod)
    })
}

pub(super) fn layer_spans_filtered(
    spans: &[ShadowCommand],
    layer: usize,
    bias: bool,
    pass_static: Option<bool>,
    effective: impl Fn(u32, usize, bool) -> usize,
) -> impl Iterator<Item = (u32, usize, Range<u32>)> {
    let mut visible = spans
        .iter()
        .filter(move |span| {
            span.visible_in & (1 << layer) != 0
                && pass_static.is_none_or(|want| span_is_static(span.base_lod) == want)
        })
        .map(move |span| {
            (
                span.command,
                effective(
                    span.command,
                    cascade_lod(unpack_span_lod(span.base_lod), layer, bias),
                    span_holds_replacement(span.base_lod),
                ),
                span.slots.clone(),
            )
        })
        .peekable();
    std::iter::from_fn(move || {
        let (command, lod, mut slots) = visible.next()?;
        while let Some((_, _, next)) = visible.next_if(|(id, level, range)| {
            *id == command && *level == lod && range.start == slots.end
        }) {
            slots.end = next.end;
        }
        Some((command, lod, slots))
    })
}

pub(super) fn shadow_mask(
    cameras: &[ShadowCamera],
    dirty: u64,
    bounds: Option<Aabb3d>,
    proxy_padding: f32,
    resolution_for: &impl Fn(usize) -> [f32; 2],
    min_texels: f32,
) -> u64 {
    const _: () = assert!(local_shadows::MAX_TILES <= u64::BITS);
    cameras.iter().enumerate().fold(0, |mask, (index, camera)| {
        if dirty & (1 << index) == 0 {
            return mask;
        }
        let bounds = if index == 2 && proxy_padding > 0.0 {
            bounds.and_then(|b| crate::gpu::instances::pad_vertex_bounds(b, proxy_padding))
        } else {
            bounds
        };
        let visible = bounds.is_none_or(|bounds| {
            if !camera.intersects(bounds) {
                return false;
            }
            if min_texels > 0.0
                && let Some(relative) =
                    bounds.transformed(Affine3A::from_translation(-camera.origin))
                && too_small_projected(
                    relative,
                    camera.relative_clip,
                    resolution_for(index),
                    min_texels,
                )
            {
                return false;
            }
            true
        });
        if visible { mask | (1 << index) } else { mask }
    })
}

/// Partitions set cascade bits in `visible_in` by each layer's computed `base_lod` (`0..=3`),
/// coalescing only layers whose base LOD matches.
pub(super) fn split_static_lod_masks(
    visible_in: u64,
    mut lod_for_layer: impl FnMut(usize) -> u8,
) -> ([(u64, u8); 4], usize) {
    let mut masks = [0u64; 4];
    let mut bits = visible_in;
    while bits != 0 {
        let layer = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let lod = lod_for_layer(layer).min(3);
        masks[lod as usize] |= 1u64 << layer;
    }
    let mut out = [(0u64, 0u8); 4];
    let mut len = 0;
    for (lod, &mask) in masks.iter().enumerate() {
        if mask != 0 {
            out[len] = (mask, lod as u8);
            len += 1;
        }
    }
    (out, len)
}

pub(in crate::gpu) fn distance_lod(
    bounds: Option<Aabb3d>,
    eye: nara_core::Vec3,
    scale: f32,
    thresholds: impl Iterator<Item = f32>,
) -> u8 {
    let Some(bounds) = bounds.filter(|_| scale > 0.0) else {
        return 0;
    };
    let distance =
        (eye.distance(bounds.center()) - bounds.half_extents().length()).max(0.0) * scale;
    thresholds
        .take(3)
        .take_while(|min| distance >= *min)
        .count() as u8
}
pub(super) fn cascade_lod(base: u8, layer: usize, bias: bool) -> usize {
    usize::from(base).max(if bias { layer.min(2) } else { 0 })
}
