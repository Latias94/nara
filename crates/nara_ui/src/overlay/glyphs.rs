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
use fret_wgpu::{
    FrameStats, GlyphAtlasBudget, GlyphAtlasPressure, RenderBudgetPreset, WgpuUiRenderer,
};
use nara_core::Mat4;
use nara_render_core::gpu::{
    RenderBudgetPreset as NaraPreset, RenderMemoryBudget, RenderPassContext, WgpuRenderError, wgpu,
};

use crate::{GammaParams, UiFrameWork, UiTextRenderSettings};

/// Live host policy wins over the installation snapshot. The shader contract
/// remains a property of the opened device, independent of residency policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FretBudget {
    pub preset: RenderBudgetPreset,
    atlas_bytes: Option<u64>,
    offscreen_bytes: Option<u64>,
}

impl FretBudget {
    pub fn from_world(world: &nara_ecs::World) -> Self {
        let memory = RenderMemoryBudget::effective(world);
        Self {
            preset: match memory.preset {
                NaraPreset::CompactTbdr => RenderBudgetPreset::Compact,
                NaraPreset::BalancedUma => RenderBudgetPreset::Balanced,
                NaraPreset::Desktop => RenderBudgetPreset::Desktop,
            },
            atlas_bytes: memory.max_total_ui_atlas_bytes,
            offscreen_bytes: memory.max_active_texture_bytes,
        }
    }

    pub fn for_adapter(adapter: &wgpu::Adapter) -> Self {
        let preset = RenderBudgetPreset::recommended_for(adapter);
        Self {
            preset,
            atlas_bytes: Some(preset.glyph_atlas_budget().max_bytes),
            offscreen_bytes: None,
        }
    }

    pub fn for_pass(mut self, remaining: Option<u64>) -> Self {
        if let Some(bytes) = remaining {
            self.offscreen_bytes = Some(bytes.min(self.offscreen_bytes.unwrap_or(u64::MAX)));
        }
        self
    }

    pub fn admission_limits(self, device: &wgpu::Device) -> fret_wgpu::GpuAdmissionLimits {
        let mut limits = self.preset.gpu_admission_limits();
        limits.max_attachment_dimension = limits
            .max_attachment_dimension
            .min(device.limits().max_texture_dimension_2d);
        if let Some(bytes) = self.offscreen_bytes {
            // Fret counts physical samples in whole megapixels. Reserve for RGBA16F
            // even when the preset allows an SDR intermediate.
            let mp = (bytes / 8_000_000).min(u64::from(limits.max_offscreen_megapixels)) as u32;
            limits.max_offscreen_megapixels = mp;
            limits.max_attachment_megapixels = limits.max_attachment_megapixels.min(mp);
        }
        limits
    }

    pub fn create_renderer(
        self,
        device: &wgpu::Device,
        adapter: &wgpu::Adapter,
    ) -> Result<WgpuUiRenderer, WgpuRenderError> {
        // The engine allocates independent residency shares per surface. Only passes
        // of that surface share a cache. Fret keeps private text local to the renderer.
        let cache =
            fret_wgpu::SharedGlyphCache::new(device, adapter, self.preset.glyph_atlas_budget())
                .map_err(super::validation)?;
        cache.create_renderer().map_err(super::validation)
    }
}

// Reserve the preset's private fraction inside the engine share. Do not charge
// the full private atlas on top of each surface's public allowance.
pub(super) fn atlas_budgets(
    requested: GlyphAtlasBudget,
    budget: FretBudget,
) -> (GlyphAtlasBudget, GlyphAtlasBudget) {
    let preset = budget.preset;
    let mut public = preset.glyph_atlas_budget();
    let mut private = preset.private_glyph_atlas_budget();
    // Nara already split its global cap among mounts and applied pressure.
    // The host may explicitly raise or disable that cap.
    let total = requested
        .max_bytes
        .min(budget.atlas_bytes.unwrap_or(u64::MAX));
    private.max_bytes = total.min(public.max_bytes) * private.max_bytes / public.max_bytes;
    // Give the first page to public text. Both channels need their own page.
    private.max_pages = private.max_pages.min(requested.max_pages.saturating_sub(1));
    if private.max_bytes < nara_render_core::gpu::MIN_GLYPH_ATLAS_BYTES || private.max_pages == 0 {
        private.max_bytes = 0;
        private.max_pages = 0;
    }
    public.max_pages = public
        .max_pages
        .min(requested.max_pages - private.max_pages);
    public.max_bytes = total - private.max_bytes;
    for budget in [&mut public, &mut private] {
        budget.max_page_extent = budget.max_page_extent.min(requested.max_page_extent);
        budget.distance_array_layers = budget
            .distance_array_layers
            .min(requested.distance_array_layers);
    }
    (public, private)
}

pub(super) fn apply_renderer_policy(
    device: &wgpu::Device,
    renderer: &mut WgpuUiRenderer,
    settings: UiTextRenderSettings,
    budget: FretBudget,
) {
    renderer.set_gpu_admission_limits(budget.admission_limits(device));
    let (public, private) = atlas_budgets(settings.atlas_budget, budget);
    renderer.set_glyph_atlas_budget(public);
    renderer.set_private_glyph_atlas_budget(private);
    renderer.set_max_new_glyphs_per_frame(settings.max_new_glyphs_per_prepare);
    renderer.set_gamma(
        settings
            .coverage
            .gamma
            .filter(|g| g.is_valid())
            .unwrap_or_else(GammaParams::platform_default),
    );
}

// Fret clamps prewarm requests to the renderer quota as well. Explicit prewarm
// batches and reload validation have their own limits, independent of live draws.
pub(super) struct GlyphQuota<'a> {
    pub(super) renderer: &'a mut WgpuUiRenderer,
    restore: NonZeroU32,
}

impl<'a> GlyphQuota<'a> {
    pub(super) fn override_for(
        renderer: &'a mut WgpuUiRenderer,
        settings: UiTextRenderSettings,
        limit: NonZeroU32,
    ) -> Self {
        renderer.set_max_new_glyphs_per_frame(limit);
        Self {
            renderer,
            restore: settings.max_new_glyphs_per_prepare,
        }
    }
}

impl Drop for GlyphQuota<'_> {
    fn drop(&mut self) {
        self.renderer.set_max_new_glyphs_per_frame(self.restore);
    }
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
    runs: std::collections::VecDeque<(Mat4, fret_render::TextRenderMode, Vec<PositionedGlyph>)>,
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
                    flags,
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
                        let mode = flags.render_mode();
                        if cursor
                            .runs
                            .back()
                            .is_none_or(|run| run.0 != active.0 || run.1 != mode)
                        {
                            cursor.runs.push_back((active.0, mode, Vec::new()));
                        }
                        cursor.runs.back_mut().unwrap().2.push(PositionedGlyph {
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
        mut warm: impl FnMut(
            Mat4,
            fret_render::TextRenderMode,
            &[PositionedGlyph],
        ) -> Result<(), WgpuRenderError>,
    ) -> Result<bool, WgpuRenderError> {
        if self.scope != list.font_scope() {
            *self = Self::new(list);
        }
        let mut remaining = batch.get() as usize;
        while remaining > 0
            && let Some((transform, mode, glyphs)) = self.runs.front()
        {
            let take = remaining.min(glyphs.len() - self.next);
            warm(*transform, *mode, &glyphs[self.next..self.next + take])?;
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
