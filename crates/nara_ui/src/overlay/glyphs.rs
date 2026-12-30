use std::{
    num::NonZeroU32,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::Waker,
};

use fret_render::{
    DrawCmd, DrawList, DrawListCacheKey, FontScope, GlyphRunSource, PositionedGlyph, SnapMode,
};
use fret_wgpu::{FrameStats, GlyphAtlasPressure, WgpuUiRenderer};
use nara_core::Mat4;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::{GammaParams, UiFrameWork, UiTextRenderSettings};

pub(super) fn apply_text_render_settings(
    renderer: &mut WgpuUiRenderer,
    settings: UiTextRenderSettings,
) {
    renderer.set_distance_field_mode(settings.distance_field);
    if super::atlas::drawable(settings) {
        renderer.set_glyph_atlas_budget(settings.atlas_budget);
    }
    renderer.set_max_new_glyphs_per_frame(settings.max_new_glyphs_per_prepare);
    renderer.set_gamma(
        settings
            .coverage
            .gamma
            .filter(|g| g.is_valid())
            .unwrap_or_else(GammaParams::platform_default),
    );
}

struct PendingWakeGuard(Weak<AtomicBool>);

impl Drop for PendingWakeGuard {
    fn drop(&mut self) {
        if let Some(pending) = self.0.upgrade() {
            pending.store(false, Ordering::Release);
        }
    }
}

struct PeerStall {
    key: DrawListCacheKey,
    peer_count: usize,
    deferred: u32,
    warned: bool,
}

#[derive(Default)]
pub(super) struct GlyphWakes {
    pending: Arc<AtomicBool>,
    // Settings changes invalidate all slots together in sync_renderer.
    stalls: Vec<Option<PeerStall>>,
}

impl GlyphWakes {
    pub(super) fn retain_slots(&mut self, count: usize) {
        self.stalls.truncate(count);
    }

    pub(super) fn reset_stalls(&mut self) {
        self.stalls.clear();
    }

    pub(super) fn retry(
        &mut self,
        slot: usize,
        peer_count: usize,
        key: DrawListCacheKey,
        pressure: GlyphAtlasPressure,
        stats: FrameStats,
    ) -> bool {
        if pressure != GlyphAtlasPressure::PinnedByPeer {
            if let Some(stall) = self.stalls.get_mut(slot) {
                *stall = None;
            }
            return pressure == GlyphAtlasPressure::WorkQuota;
        }
        if self.stalls.len() <= slot {
            self.stalls.resize_with(slot + 1, || None);
        }
        let deferred = stats.deferred_glyph_rasters;
        // Fret counts raster attempts even when allocation fails. Only actual releases
        // and a shrinking backlog justify another retry for the same draw list.
        if let Some(stall) = &mut self.stalls[slot]
            && stall.key == key
            && stall.peer_count == peer_count
            && deferred >= stall.deferred
            && stats.reclaimed_tiles == 0
            && stats.glyph_evictions == 0
        {
            stall.deferred = deferred;
            if !stall.warned {
                tracing::warn!(
                    slot,
                    "Glyph pages remain pinned by another UI pass, suspending automatic retries"
                );
                stall.warned = true;
            }
            return false;
        }
        self.stalls[slot] = Some(PeerStall {
            key,
            peer_count,
            deferred,
            warned: false,
        });
        true
    }

    pub(super) fn after_submit(&self, context: &RenderPassContext<'_>) {
        if let Some(waker) = context.gpu_context().callbacks().redraw_waker()
            && let Some(callback) = self.completion(waker)
        {
            context.encoder.on_submitted_work_done(callback);
        }
    }

    pub(super) fn completion(
        &self,
        waker: Waker,
    ) -> Option<impl FnOnce() + Send + 'static + use<>> {
        if self.pending.swap(true, Ordering::AcqRel) {
            return None;
        }
        let guard = PendingWakeGuard(Arc::downgrade(&self.pending));
        Some(move || {
            let live = guard.0.upgrade().is_some();
            drop(guard);
            if live {
                waker.wake();
            }
        })
    }
}

/// Own a public snapshot so unrelated animation cannot restart a partially warmed list.
pub(super) struct PrewarmCursor {
    scope: FontScope,
    runs: std::collections::VecDeque<(Mat4, Vec<PositionedGlyph>)>,
    next: usize,
}

impl PrewarmCursor {
    pub(super) fn new(list: &DrawList) -> Self {
        let mut cursor = Self {
            scope: list.font_scope(),
            runs: Default::default(),
            next: 0,
        };
        let mut stack = Vec::new();
        let mut active = (Mat4::IDENTITY, SnapMode::Pixel);
        for command in list.commands() {
            match *command {
                DrawCmd::PushTransform(id) => {
                    stack.push(active);
                    let (Some(local), Some(snap)) = (list.transform(id), list.transform_snap(id))
                    else {
                        break;
                    };
                    active = (
                        active.0 * Mat4::from_cols_array_2d(local),
                        active.1.inherit(snap),
                    );
                }
                DrawCmd::PopTransform => {
                    let Some(parent) = stack.pop() else { break };
                    active = parent;
                }
                DrawCmd::GlyphRun {
                    source: source @ GlyphRunSource::Text { start, count },
                    color,
                    offset,
                    stroke_width,
                    ..
                } if stroke_width == 0. && color.a > 0. && active.1 == SnapMode::Pixel => {
                    let Some(range) = list
                        .glyphs()
                        .get(start as usize..)
                        .and_then(|tail| tail.get(..count as usize))
                    else {
                        continue;
                    };
                    let modulation = list.glyph_modulations(source);
                    for (i, glyph) in range.iter().enumerate() {
                        if modulation.is_some_and(|m| m[i].apply(color, true).a <= 0.) {
                            continue;
                        }
                        if cursor.runs.back().is_none_or(|run| run.0 != active.0) {
                            cursor.runs.push_back((active.0, Vec::new()));
                        }
                        cursor.runs.back_mut().unwrap().1.push(PositionedGlyph {
                            x: glyph.x + offset[0],
                            y: glyph.y + offset[1],
                            ..*glyph
                        });
                    }
                }
                _ => {}
            }
        }
        cursor
    }

    pub(super) fn visit(
        &mut self,
        list: &DrawList,
        batch: NonZeroU32,
        mut warm: impl FnMut(Mat4, &[PositionedGlyph]) -> Result<(), WgpuRenderError>,
    ) -> Result<bool, WgpuRenderError> {
        if self.scope != list.font_scope() {
            *self = Self::new(list);
        }
        let mut remaining = batch.get() as usize;
        while remaining > 0
            && let Some((transform, glyphs)) = self.runs.front()
        {
            let take = remaining.min(glyphs.len() - self.next);
            warm(*transform, &glyphs[self.next..self.next + take])?;
            self.next += take;
            remaining -= take;
            if self.next == glyphs.len() {
                self.runs.pop_front();
                self.next = 0;
            }
        }
        Ok(!self.runs.is_empty())
    }
}

impl UiFrameWork {
    pub(super) fn accumulate(&mut self, view: Self) {
        self.new_buffers += view.new_buffers;
        self.new_textures += view.new_textures;
        self.instance_upload_bytes += view.instance_upload_bytes;
        self.atlas_upload_bytes += view.atlas_upload_bytes;
        self.draw_calls += view.draw_calls;
        self.atlas_rasterizations += view.atlas_rasterizations;
        self.glyph_evictions += view.glyph_evictions;
        self.reclaimed_tiles += view.reclaimed_tiles;
        self.deferred_glyph_rasters += view.deferred_glyph_rasters;
        self.atlas_pages = self.atlas_pages.max(view.atlas_pages);
        self.atlas_bytes = self.atlas_bytes.max(view.atlas_bytes);
        self.glyphs = self.glyphs.max(view.glyphs);
        self.glyph_atlas_pressure = self.glyph_atlas_pressure.max(view.glyph_atlas_pressure);
        self.has_deferred_glyphs |= view.has_deferred_glyphs;
    }
}
