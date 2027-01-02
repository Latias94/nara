use std::{
    collections::{BTreeSet, VecDeque},
    num::NonZeroU32,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Waker,
};

use fret_render::{
    DrawCmd, DrawList, DrawListCacheKey, FontScope, GlyphKey, GlyphRunSource, PositionedGlyph,
    SnapMode, TextRenderMode,
};
use fret_wgpu::{
    FrameStats, GlyphAtlasBudget, GlyphAtlasPressure, GlyphPrewarmBudget, GlyphPrewarmRequest,
    GlyphWarmupProgress, RenderBudgetPreset, WgpuUiRenderer,
};
use nara_core::Mat4;
use nara_ecs::Resource;
use nara_render_core::gpu::{
    RenderBudgetPreset as NaraPreset, RenderMemoryBudget, RenderPassContext, WgpuRenderError, wgpu,
};

use crate::{
    GammaParams, UiDocument, UiFrameWork, UiGlyphAtlasPressure, UiId, UiTextRenderSettings,
};

static NEXT_RESIDENCY_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_residency_generation() -> u64 {
    NEXT_RESIDENCY_GENERATION.fetch_add(1, Ordering::Relaxed)
}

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
    runs: VecDeque<(Mat4, fret_render::TextRenderMode, Vec<PositionedGlyph>)>,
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

/// Scheduling priority for explicit character-set glyph prewarming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UiGlyphPrewarmPriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Critical = 3,
}

/// Per-frame rasterization and eviction caps for [`UiGlyphPrewarmQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiGlyphPrewarmBudget {
    /// Maximum glyph placements attempted per rendered frame across queued plans for a surface.
    pub max_new_glyphs_per_frame: NonZeroU32,
    /// Maximum glyph atlas page evictions allowed across a single frame's speculative prewarm.
    /// Defaults to `0` so scene-load prewarming never evicts live UI glyphs unexpectedly.
    pub max_evictions_per_frame: u32,
    /// Consecutive zero-progress pressure frames (`BudgetExhausted`, `PinnedByPeer`, etc.) before
    /// a plan parks until resumed or until the surface atlas rebuilds.
    pub max_budget_exhausted_retries: u32,
}

impl Default for UiGlyphPrewarmBudget {
    fn default() -> Self {
        Self {
            max_new_glyphs_per_frame: NonZeroU32::new(128).expect("non-zero default"),
            max_evictions_per_frame: 0,
            max_budget_exhausted_retries: 8,
        }
    }
}

/// Explicit character-set prewarm request submitted during scene load or title screens.
///
/// Standalone characters are separated during shaping to avoid unintended cross-character
/// ligatures; glyphs are rasterized at integer pixel origin `(0.0, 0.0)` using the target
/// document's active font stack, fallback chain, and CJK locale.
#[derive(Clone, Debug, PartialEq)]
pub struct UiGlyphWarmupPlan {
    pub ui: UiId,
    pub label: String,
    pub text: String,
    pub font_sizes: Vec<f32>,
    pub font_family: Option<String>,
    pub locale: Option<String>,
    pub render_mode: TextRenderMode,
    pub priority: UiGlyphPrewarmPriority,
}

impl UiGlyphWarmupPlan {
    #[must_use]
    pub fn new(ui: UiId, text: impl Into<String>) -> Self {
        Self {
            ui,
            label: String::from("prewarm"),
            text: text.into(),
            font_sizes: vec![16.0],
            font_family: None,
            locale: None,
            render_mode: TextRenderMode::Auto,
            priority: UiGlyphPrewarmPriority::High,
        }
    }

    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    #[must_use]
    pub fn with_font_size(mut self, size: f32) -> Self {
        self.font_sizes = vec![size];
        self
    }

    #[must_use]
    pub fn with_font_sizes(mut self, sizes: impl IntoIterator<Item = f32>) -> Self {
        self.font_sizes = sizes.into_iter().collect();
        self
    }

    #[must_use]
    pub fn with_font_family(mut self, family: impl Into<String>) -> Self {
        self.font_family = Some(family.into());
        self
    }

    #[must_use]
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    #[must_use]
    pub fn with_render_mode(mut self, mode: TextRenderMode) -> Self {
        self.render_mode = mode;
        self
    }

    #[must_use]
    pub fn with_priority(mut self, priority: UiGlyphPrewarmPriority) -> Self {
        self.priority = priority;
        self
    }
}

/// Lifecycle state of one queued warmup plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiGlyphPrewarmStatus {
    Queued,
    Warming,
    /// Paused due to `BudgetExhausted` atlas capacity pressure; may resume automatically on
    /// atlas recovery or explicitly via [`UiGlyphPrewarmQueue::resume_paused`].
    PausedBudgetExhausted,
    /// Parked after repeated zero-progress non-budget pressure (e.g. `PinnedByPeer`); prevents
    /// unbounded redraw loops and starving lower-priority plans.
    PausedPressure,
    Completed,
    Cancelled,
    /// Terminated by a non-recoverable renderer or surface error (distinct from atlas pressure).
    Failed,
}

/// Per-plan prewarm telemetry snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiGlyphPrewarmPlanTelemetry {
    pub id: u64,
    pub ui: UiId,
    pub label: String,
    pub priority: UiGlyphPrewarmPriority,
    pub status: UiGlyphPrewarmStatus,
    pub total_glyphs: usize,
    pub processed_glyphs: usize,
    pub already_resident: u64,
    pub newly_rasterized: u64,
    pub empty_glyphs: u64,
    pub deferred_glyphs: u64,
    pub budget_exhausted_frames: u32,
    pub frames_spent: u32,
    pub last_pressure: UiGlyphAtlasPressure,
    pub last_error: Option<String>,
}

/// Aggregate telemetry snapshot returned by [`UiGlyphPrewarmQueue::report`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiGlyphPrewarmReport {
    pub pending_plans: usize,
    pub paused_plans: usize,
    pub completed_plans: usize,
    pub failed_plans: usize,
    pub total_glyphs_queued: usize,
    pub total_glyphs_remaining: usize,
    pub total_already_resident: u64,
    pub total_newly_rasterized: u64,
    pub total_empty_glyphs: u64,
    pub total_deferred_glyphs: u64,
    pub total_budget_exhausted_frames: u32,
    pub last_pressure: UiGlyphAtlasPressure,
    pub plans: Vec<UiGlyphPrewarmPlanTelemetry>,
}

impl UiGlyphPrewarmReport {
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.pending_plans == 0
    }

    /// Completion fraction in `0.0..=1.0` across all tracked non-cancelled plans (`1.0` when idle).
    #[must_use]
    pub fn progress_ratio(&self) -> f32 {
        if self.total_glyphs_queued == 0 {
            return if self.pending_plans == 0 { 1.0 } else { 0.0 };
        }
        let done = self
            .total_glyphs_queued
            .saturating_sub(self.total_glyphs_remaining);
        (done as f32 / self.total_glyphs_queued as f32).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlanResidencyKey {
    residency_generation: u64,
    scope: FontScope,
    scale_bits: u32,
    render_mode: TextRenderMode,
}

struct QueuedPlan {
    id: u64,
    version: u64,
    plan: UiGlyphWarmupPlan,
    unique_text: String,
    font_sizes: Vec<f32>,
    shaped_key: Option<PlanResidencyKey>,
    total_glyphs: usize,
    processed_glyphs: usize,
    pending: VecDeque<PositionedGlyph>,
    status: UiGlyphPrewarmStatus,
    already_resident: u64,
    newly_rasterized: u64,
    empty_glyphs: u64,
    deferred_glyphs: u64,
    budget_exhausted_frames: u32,
    consecutive_stalled_frames: u32,
    frames_spent: u32,
    last_pressure: UiGlyphAtlasPressure,
    last_error: Option<String>,
}

impl QueuedPlan {
    fn telemetry(&self) -> UiGlyphPrewarmPlanTelemetry {
        let total = if self.shaped_key.is_some() {
            self.total_glyphs
        } else {
            self.unique_text
                .chars()
                .count()
                .saturating_mul(self.font_sizes.len())
        };
        let processed = if self.shaped_key.is_some() {
            self.total_glyphs.saturating_sub(self.pending.len())
        } else {
            self.processed_glyphs.min(total)
        };
        UiGlyphPrewarmPlanTelemetry {
            id: self.id,
            ui: self.plan.ui,
            label: self.plan.label.clone(),
            priority: self.plan.priority,
            status: self.status,
            total_glyphs: total,
            processed_glyphs: processed,
            already_resident: self.already_resident,
            newly_rasterized: self.newly_rasterized,
            empty_glyphs: self.empty_glyphs,
            deferred_glyphs: self.deferred_glyphs,
            budget_exhausted_frames: self.budget_exhausted_frames,
            frames_spent: self.frames_spent,
            last_pressure: self.last_pressure,
            last_error: self.last_error.clone(),
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            UiGlyphPrewarmStatus::Completed
                | UiGlyphPrewarmStatus::Cancelled
                | UiGlyphPrewarmStatus::Failed
        )
    }

    fn is_runnable(&self, max_stalled: u32) -> bool {
        let max_stalled = max_stalled.max(1);
        match self.status {
            UiGlyphPrewarmStatus::Queued | UiGlyphPrewarmStatus::Warming => {
                self.consecutive_stalled_frames < max_stalled
            }
            UiGlyphPrewarmStatus::PausedBudgetExhausted => {
                self.consecutive_stalled_frames < max_stalled
            }
            UiGlyphPrewarmStatus::PausedPressure
            | UiGlyphPrewarmStatus::Completed
            | UiGlyphPrewarmStatus::Cancelled
            | UiGlyphPrewarmStatus::Failed => false,
        }
    }

    fn reset_for_residency_change(&mut self) {
        if self.is_terminal() {
            return;
        }
        self.version = self.version.wrapping_add(1);
        self.shaped_key = None;
        self.pending.clear();
        self.total_glyphs = 0;
        self.processed_glyphs = 0;
        self.consecutive_stalled_frames = 0;
        if matches!(
            self.status,
            UiGlyphPrewarmStatus::PausedBudgetExhausted | UiGlyphPrewarmStatus::PausedPressure
        ) {
            self.status = UiGlyphPrewarmStatus::Queued;
        }
    }
}

struct PrewarmQueueInner {
    budget: UiGlyphPrewarmBudget,
    next_id: u64,
    plans: Vec<QueuedPlan>,
    last_pressure: UiGlyphAtlasPressure,
}

impl Default for PrewarmQueueInner {
    fn default() -> Self {
        Self {
            budget: UiGlyphPrewarmBudget::default(),
            next_id: 1,
            plans: Vec::new(),
            last_pressure: UiGlyphAtlasPressure::None,
        }
    }
}

/// ECS resource and multi-frame prewarm scheduler for pre-rasterizing large CJK common/rare
/// character sets into Fret's `SharedGlyphCache` under per-frame budget caps.
#[derive(Clone, Default, Resource)]
pub struct UiGlyphPrewarmQueue {
    inner: Arc<Mutex<PrewarmQueueInner>>,
}

impl UiGlyphPrewarmQueue {
    #[must_use]
    pub fn with_budget(budget: UiGlyphPrewarmBudget) -> Self {
        let queue = Self::default();
        queue.set_budget(budget);
        queue
    }

    pub fn set_budget(&self, budget: UiGlyphPrewarmBudget) {
        self.lock().budget = budget;
    }

    #[must_use]
    pub fn budget(&self) -> UiGlyphPrewarmBudget {
        self.lock().budget
    }

    /// Enqueues a character-set warmup plan and returns its monotonic plan ID.
    pub fn enqueue(&self, plan: UiGlyphWarmupPlan) -> u64 {
        let unique_text = deduplicate_visible_chars(&plan.text);
        let font_sizes = sanitize_font_sizes(&plan.font_sizes);
        let mut inner = self.lock();
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        let status = if unique_text.is_empty() {
            UiGlyphPrewarmStatus::Completed
        } else {
            UiGlyphPrewarmStatus::Queued
        };
        inner.plans.push(QueuedPlan {
            id,
            version: 1,
            plan,
            unique_text,
            font_sizes,
            shaped_key: None,
            total_glyphs: 0,
            processed_glyphs: 0,
            pending: VecDeque::new(),
            status,
            already_resident: 0,
            newly_rasterized: 0,
            empty_glyphs: 0,
            deferred_glyphs: 0,
            budget_exhausted_frames: 0,
            consecutive_stalled_frames: 0,
            frames_spent: 0,
            last_pressure: UiGlyphAtlasPressure::None,
            last_error: None,
        });
        inner.plans.sort_by(|a, b| {
            b.plan
                .priority
                .cmp(&a.plan.priority)
                .then_with(|| a.id.cmp(&b.id))
        });
        id
    }

    /// Cancels a queued or paused plan by ID. Returns `true` if the plan was active.
    pub fn cancel(&self, plan_id: u64) -> bool {
        let mut inner = self.lock();
        let Some(entry) = inner.plans.iter_mut().find(|entry| entry.id == plan_id) else {
            return false;
        };
        if entry.is_terminal() {
            return false;
        }
        entry.version = entry.version.wrapping_add(1);
        entry.pending.clear();
        entry.status = UiGlyphPrewarmStatus::Cancelled;
        true
    }

    /// Cancels every non-terminal plan targeting `ui`. Returns the number cancelled.
    pub fn cancel_surface(&self, ui: UiId) -> usize {
        let mut inner = self.lock();
        let mut cancelled = 0usize;
        for entry in &mut inner.plans {
            if entry.plan.ui == ui && !entry.is_terminal() {
                entry.version = entry.version.wrapping_add(1);
                entry.pending.clear();
                entry.status = UiGlyphPrewarmStatus::Cancelled;
                cancelled += 1;
            }
        }
        cancelled
    }

    pub(crate) fn prune_unmounted_surfaces(&self, is_live: impl Fn(UiId) -> bool) -> usize {
        let mut inner = self.lock();
        let mut cancelled = 0usize;
        for entry in &mut inner.plans {
            if !entry.is_terminal() && !is_live(entry.plan.ui) {
                entry.version = entry.version.wrapping_add(1);
                entry.pending.clear();
                entry.status = UiGlyphPrewarmStatus::Cancelled;
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Resumes any plans paused by recoverable atlas pressure (`BudgetExhausted` or
    /// `PausedPressure`). Does not resurrect `Failed` or `Cancelled` plans.
    pub fn resume_paused(&self) -> usize {
        let mut inner = self.lock();
        let mut resumed = 0usize;
        for entry in &mut inner.plans {
            if matches!(
                entry.status,
                UiGlyphPrewarmStatus::PausedBudgetExhausted | UiGlyphPrewarmStatus::PausedPressure
            ) {
                entry.consecutive_stalled_frames = 0;
                entry.status = UiGlyphPrewarmStatus::Warming;
                resumed += 1;
            }
        }
        resumed
    }

    /// Drops completed, cancelled, and failed plan history while retaining queued and paused work.
    pub fn prune_finished(&self) {
        self.lock().plans.retain(|entry| !entry.is_terminal());
    }

    /// Clears all queued, paused, and historical plans.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.plans.clear();
        inner.last_pressure = UiGlyphAtlasPressure::None;
    }

    /// Captures an immutable telemetry snapshot across all tracked prewarm plans.
    #[must_use]
    pub fn report(&self) -> UiGlyphPrewarmReport {
        let inner = self.lock();
        let mut report = UiGlyphPrewarmReport {
            last_pressure: inner.last_pressure,
            plans: Vec::with_capacity(inner.plans.len()),
            ..Default::default()
        };
        for entry in &inner.plans {
            let info = entry.telemetry();
            match info.status {
                UiGlyphPrewarmStatus::Queued | UiGlyphPrewarmStatus::Warming => {
                    report.pending_plans += 1;
                    report.total_glyphs_remaining +=
                        info.total_glyphs.saturating_sub(info.processed_glyphs);
                }
                UiGlyphPrewarmStatus::PausedBudgetExhausted
                | UiGlyphPrewarmStatus::PausedPressure => {
                    report.pending_plans += 1;
                    report.paused_plans += 1;
                    report.total_glyphs_remaining +=
                        info.total_glyphs.saturating_sub(info.processed_glyphs);
                }
                UiGlyphPrewarmStatus::Completed => {
                    report.completed_plans += 1;
                }
                UiGlyphPrewarmStatus::Failed => {
                    report.failed_plans += 1;
                }
                UiGlyphPrewarmStatus::Cancelled => {}
            }
            if !matches!(
                info.status,
                UiGlyphPrewarmStatus::Cancelled | UiGlyphPrewarmStatus::Failed
            ) {
                report.total_glyphs_queued += info.total_glyphs;
            }
            report.total_already_resident += info.already_resident;
            report.total_newly_rasterized += info.newly_rasterized;
            report.total_empty_glyphs += info.empty_glyphs;
            report.total_deferred_glyphs += info.deferred_glyphs;
            report.total_budget_exhausted_frames += info.budget_exhausted_frames;
            report.plans.push(info);
        }
        report
    }

    /// Notifies the queue that a surface's atlas/device residency was recreated or reclaimed,
    /// resetting unfinished/paused plans so they re-warm cleanly against the fresh atlas.
    pub fn invalidate_surface_residency(&self, ui: UiId, new_residency_generation: u64) {
        let mut inner = self.lock();
        for entry in &mut inner.plans {
            if entry.plan.ui == ui
                && entry
                    .shaped_key
                    .is_some_and(|key| key.residency_generation != new_residency_generation)
            {
                entry.reset_for_residency_change();
            }
        }
    }

    /// Drives one budget-capped prewarm step for `ui` against Fret's `WgpuUiRenderer`.
    /// Returns `true` when runnable work remains for a subsequent frame.
    pub(super) fn step_surface(
        &self,
        ui: UiId,
        residency_generation: u64,
        document: &mut UiDocument,
        renderer: &mut WgpuUiRenderer,
        queue: &wgpu::Queue,
        admission: super::gpu::RenderAdmission,
    ) -> bool {
        let surface = admission.surface;
        let scale_factor = surface.scale_factor();
        let scale_bits = scale_factor.to_bits();
        let current_scope = document.draw_list().font_scope();

        // Reset unfinished/paused plans whenever the surface atlas generation, font scope,
        // scale factor, or effective render mode changed (e.g. device loss or reclaim).
        {
            let mut inner = self.lock();
            for entry in &mut inner.plans {
                if entry.plan.ui != ui || entry.is_terminal() {
                    continue;
                }
                let expected = PlanResidencyKey {
                    residency_generation,
                    scope: current_scope,
                    scale_bits,
                    render_mode: admission.prewarm_mode(entry.plan.render_mode),
                };
                if entry.shaped_key.is_some_and(|key| key != expected) {
                    entry.reset_for_residency_change();
                }
            }
        }

        // Lazily shape only the next runnable plan that actually needs shaping, outside the lock.
        let budget = self.budget();
        let shape_job = {
            let inner = self.lock();
            inner.plans.iter().find_map(|entry| {
                if entry.plan.ui == ui
                    && entry.is_runnable(budget.max_budget_exhausted_retries)
                    && entry.shaped_key.is_none()
                {
                    Some((
                        entry.id,
                        entry.version,
                        entry.unique_text.clone(),
                        entry.font_sizes.clone(),
                        entry.plan.font_family.clone(),
                        entry.plan.locale.clone(),
                        admission.prewarm_mode(entry.plan.render_mode),
                    ))
                } else {
                    None
                }
            })
        };
        if let Some((plan_id, version, text, sizes, family, locale, resolved_mode)) = shape_job {
            let (scope, glyphs) = shape_plan_glyphs(
                document,
                &text,
                &sizes,
                family.as_deref(),
                locale.as_deref(),
                scale_factor,
            );
            let mut inner = self.lock();
            if let Some(entry) = inner
                .plans
                .iter_mut()
                .find(|entry| entry.id == plan_id && entry.version == version)
            {
                entry.shaped_key = Some(PlanResidencyKey {
                    residency_generation,
                    scope,
                    scale_bits,
                    render_mode: resolved_mode,
                });
                entry.total_glyphs = glyphs.len();
                entry.processed_glyphs = 0;
                entry.pending = glyphs.into();
                if entry.pending.is_empty() {
                    entry.status = UiGlyphPrewarmStatus::Completed;
                }
            }
        }

        let fonts = document.fonts();
        let quota = GlyphQuota::override_for(
            renderer,
            admission.settings,
            budget.max_new_glyphs_per_frame,
        );
        self.step_with(ui, |scope, mode, slice, prewarm_budget| {
            quota
                .renderer
                .prewarm_glyphs(
                    queue,
                    GlyphPrewarmRequest::new(
                        scope,
                        (surface, Mat4::IDENTITY.to_cols_array_2d()),
                        slice,
                        GlyphRunSource::Text {
                            start: 0,
                            count: slice.len() as u32,
                        },
                    )
                    .with_render_mode(admission.prewarm_mode(mode))
                    .with_budget(prewarm_budget),
                    fonts,
                )
                .map_err(|error| error.to_string())
        })
    }

    /// Executes one budget-capped prewarm frame for `ui` using a caller-supplied raster backend.
    ///
    /// Releases the internal queue lock before invoking `warm`, so callbacks may safely query
    /// [`Self::report`], [`Self::budget`], or [`Self::cancel`] without deadlocking.
    ///
    /// Returns `true` when runnable work remains for a subsequent frame.
    pub fn step_with(
        &self,
        ui: UiId,
        mut warm: impl FnMut(
            FontScope,
            TextRenderMode,
            &[PositionedGlyph],
            GlyphPrewarmBudget,
        ) -> Result<GlyphWarmupProgress, String>,
    ) -> bool {
        let budget = self.budget();
        let mut remaining = budget.max_new_glyphs_per_frame.get() as usize;
        let mut evictions_remaining = budget.max_evictions_per_frame;
        let mut attempted_plans = BTreeSet::new();
        let mut any_surface_pressure: Option<UiGlyphAtlasPressure> = None;

        while remaining > 0 {
            let work = {
                let mut inner = self.lock();
                let max_retries = inner.budget.max_budget_exhausted_retries;
                let mut selected = None;
                for entry in &mut inner.plans {
                    if entry.plan.ui != ui
                        || attempted_plans.contains(&entry.id)
                        || !entry.is_runnable(max_retries)
                    {
                        continue;
                    }
                    let Some(key) = entry.shaped_key else {
                        continue;
                    };
                    if entry.pending.is_empty() {
                        entry.status = UiGlyphPrewarmStatus::Completed;
                        continue;
                    }
                    let take = remaining.min(entry.pending.len());
                    let slice: Vec<PositionedGlyph> =
                        entry.pending.iter().take(take).copied().collect();
                    entry.status = UiGlyphPrewarmStatus::Warming;
                    entry.frames_spent = entry.frames_spent.saturating_add(1);
                    selected = Some((entry.id, entry.version, key.scope, key.render_mode, slice));
                    break;
                }
                selected
            };

            let Some((plan_id, version, scope, mode, slice)) = work else {
                break;
            };
            attempted_plans.insert(plan_id);

            // Grant eviction budget at most once per frame across all calls so non-zero
            // `max_evictions_per_frame` never multiplies across plans or sub-slice probes.
            let frame_evictions = std::mem::take(&mut evictions_remaining);
            let resolution = resolve_batch_exact(&slice, scope, mode, frame_evictions, &mut warm);

            let mut stop_frame = false;
            {
                let mut inner = self.lock();
                let max_retries = inner.budget.max_budget_exhausted_retries.max(1);
                if let Some(entry) = inner
                    .plans
                    .iter_mut()
                    .find(|entry| entry.id == plan_id && entry.version == version)
                {
                    match resolution {
                        Ok(outcome) => {
                            let taken = slice.len().min(entry.pending.len());
                            entry.pending.drain(..taken);
                            for glyph in outcome.unresolved.into_iter().rev() {
                                entry.pending.push_front(glyph);
                            }
                            let advanced = taken.saturating_sub(outcome.unresolved_count);
                            entry.processed_glyphs =
                                entry.total_glyphs.saturating_sub(entry.pending.len());
                            entry.already_resident += outcome.already_resident;
                            entry.newly_rasterized += outcome.newly_rasterized;
                            entry.empty_glyphs += outcome.empty;
                            entry.deferred_glyphs += outcome.deferred;
                            let pressure: UiGlyphAtlasPressure = outcome.pressure.into();
                            entry.last_pressure = pressure;
                            any_surface_pressure = Some(
                                any_surface_pressure.map_or(pressure, |prev| prev.max(pressure)),
                            );
                            remaining = remaining.saturating_sub(advanced.max(1));

                            if entry.pending.is_empty() {
                                entry.status = UiGlyphPrewarmStatus::Completed;
                                entry.consecutive_stalled_frames = 0;
                            } else if outcome.pressure == GlyphAtlasPressure::BudgetExhausted {
                                entry.budget_exhausted_frames =
                                    entry.budget_exhausted_frames.saturating_add(1);
                                if advanced > 0 {
                                    entry.consecutive_stalled_frames = 0;
                                } else {
                                    entry.consecutive_stalled_frames =
                                        entry.consecutive_stalled_frames.saturating_add(1);
                                }
                                entry.status = UiGlyphPrewarmStatus::PausedBudgetExhausted;
                                // Stop hammering an exhausted atlas during this frame if we
                                // already tried new rasterizations, unless this plan just parked.
                                if entry.consecutive_stalled_frames < max_retries {
                                    stop_frame = true;
                                }
                            } else if outcome.pressure != GlyphAtlasPressure::None
                                || outcome.unresolved_count > 0
                            {
                                if advanced > 0 {
                                    entry.consecutive_stalled_frames = 0;
                                    entry.status = UiGlyphPrewarmStatus::Warming;
                                    stop_frame = true;
                                } else {
                                    entry.consecutive_stalled_frames =
                                        entry.consecutive_stalled_frames.saturating_add(1);
                                    if entry.consecutive_stalled_frames >= max_retries {
                                        entry.status = UiGlyphPrewarmStatus::PausedPressure;
                                    } else {
                                        entry.status = UiGlyphPrewarmStatus::Warming;
                                    }
                                }
                            } else {
                                entry.consecutive_stalled_frames = 0;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                plan_id = entry.id,
                                label = %entry.plan.label,
                                %error,
                                "Marking glyph prewarm plan failed after non-recoverable renderer error"
                            );
                            entry.status = UiGlyphPrewarmStatus::Failed;
                            entry.last_error = Some(error);
                            entry.pending.clear();
                        }
                    }
                }
            }

            if stop_frame {
                break;
            }
        }

        let mut inner = self.lock();
        if let Some(pressure) = any_surface_pressure {
            inner.last_pressure = pressure;
        }
        let max_retries = inner.budget.max_budget_exhausted_retries;
        inner.plans.iter().any(|entry| {
            entry.plan.ui == ui
                && entry.is_runnable(max_retries)
                && entry.shaped_key.is_none_or(|_| !entry.pending.is_empty())
        })
    }

    #[cfg(test)]
    pub(crate) fn install_prebuilt_glyphs(
        &self,
        plan_id: u64,
        residency_generation: u64,
        scope: FontScope,
        glyphs: Vec<PositionedGlyph>,
    ) -> bool {
        let mut inner = self.lock();
        let Some(entry) = inner.plans.iter_mut().find(|entry| entry.id == plan_id) else {
            return false;
        };
        entry.version = entry.version.wrapping_add(1);
        entry.shaped_key = Some(PlanResidencyKey {
            residency_generation,
            scope,
            scale_bits: 1.0f32.to_bits(),
            render_mode: entry.plan.render_mode,
        });
        entry.total_glyphs = glyphs.len();
        entry.processed_glyphs = 0;
        entry.pending = glyphs.into();
        if entry.pending.is_empty() {
            entry.status = UiGlyphPrewarmStatus::Completed;
        }
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PrewarmQueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct BatchResolution {
    unresolved: Vec<PositionedGlyph>,
    unresolved_count: usize,
    already_resident: u64,
    newly_rasterized: u64,
    empty: u64,
    deferred: u64,
    pressure: GlyphAtlasPressure,
}

/// Resolves which exact glyphs in `slice` were satisfied vs deferred.
///
/// - When `deferred == 0`: every glyph succeeded in 1 call.
/// - When `deferred == slice.len()`: every glyph was deferred in 1 call.
/// - When `0 < deferred < slice.len()`: recursively bisects `slice` with zero eviction budget
///   so out-of-order mixtures like `[A(deferred), B(resident)]` never drop `A` or falsely mark
///   the plan completed.
fn resolve_batch_exact(
    slice: &[PositionedGlyph],
    scope: FontScope,
    mode: TextRenderMode,
    max_evictions: u32,
    warm: &mut impl FnMut(
        FontScope,
        TextRenderMode,
        &[PositionedGlyph],
        GlyphPrewarmBudget,
    ) -> Result<GlyphWarmupProgress, String>,
) -> Result<BatchResolution, String> {
    let mut request_budget = GlyphPrewarmBudget::default();
    request_budget.max_new_glyphs = slice.len() as u32;
    request_budget.max_evictions = max_evictions;
    let initial = warm(scope, mode, slice, request_budget)?;

    if initial.deferred == 0 {
        return Ok(BatchResolution {
            unresolved: Vec::new(),
            unresolved_count: 0,
            already_resident: u64::from(initial.already_resident),
            newly_rasterized: u64::from(initial.newly_rasterized),
            empty: u64::from(initial.empty),
            deferred: 0,
            pressure: initial.pressure,
        });
    }
    if initial.deferred as usize >= slice.len() || slice.len() == 1 {
        return Ok(BatchResolution {
            unresolved: slice.to_vec(),
            unresolved_count: slice.len(),
            already_resident: 0,
            newly_rasterized: 0,
            empty: 0,
            deferred: slice.len() as u64,
            pressure: initial.pressure,
        });
    }

    // Mixed batch (`0 < deferred < slice.len()`): bisect without granting extra evictions.
    // The initial pass already rasterized whatever fit, so probing sub-slices identifies the
    // exact unresolved glyphs cleanly without losing deferred items.
    let mut unresolved = Vec::new();
    let mut pressure = initial.pressure;
    collect_unresolved_bisect(slice, scope, mode, &mut unresolved, &mut pressure, warm)?;
    let unresolved_count = unresolved.len();
    Ok(BatchResolution {
        unresolved,
        unresolved_count,
        already_resident: u64::from(initial.already_resident),
        newly_rasterized: u64::from(initial.newly_rasterized),
        empty: u64::from(initial.empty),
        deferred: unresolved_count as u64,
        pressure,
    })
}

fn collect_unresolved_bisect(
    slice: &[PositionedGlyph],
    scope: FontScope,
    mode: TextRenderMode,
    unresolved: &mut Vec<PositionedGlyph>,
    strongest_pressure: &mut GlyphAtlasPressure,
    warm: &mut impl FnMut(
        FontScope,
        TextRenderMode,
        &[PositionedGlyph],
        GlyphPrewarmBudget,
    ) -> Result<GlyphWarmupProgress, String>,
) -> Result<(), String> {
    if slice.is_empty() {
        return Ok(());
    }
    let mid = slice.len() / 2;
    for part in [&slice[..mid], &slice[mid..]] {
        if part.is_empty() {
            continue;
        }
        let mut probe_budget = GlyphPrewarmBudget::default();
        probe_budget.max_new_glyphs = part.len() as u32;
        probe_budget.max_evictions = 0;
        let progress = warm(scope, mode, part, probe_budget)?;
        let prev: UiGlyphAtlasPressure = (*strongest_pressure).into();
        let next: UiGlyphAtlasPressure = progress.pressure.into();
        if next > prev {
            *strongest_pressure = progress.pressure;
        }
        if progress.deferred == 0 {
            continue;
        }
        if progress.deferred as usize >= part.len() || part.len() == 1 {
            unresolved.extend_from_slice(part);
        } else {
            collect_unresolved_bisect(part, scope, mode, unresolved, strongest_pressure, warm)?;
        }
    }
    Ok(())
}

fn deduplicate_visible_chars(text: &str) -> String {
    let mut seen = BTreeSet::new();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if !ch.is_control() && !ch.is_whitespace() && seen.insert(ch) {
            out.push(ch);
        }
    }
    out
}

fn sanitize_font_sizes(sizes: &[f32]) -> Vec<f32> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for &size in sizes {
        if size.is_finite() && size > 0.0 {
            let clamped = size.clamp(4.0, 256.0);
            let quantized = (clamped * 4.0).round() as u32;
            if seen.insert(quantized) {
                out.push(clamped);
            }
        }
    }
    if out.is_empty() {
        out.push(16.0);
    }
    out
}

fn shape_plan_glyphs(
    document: &mut UiDocument,
    unique_text: &str,
    font_sizes: &[f32],
    font_family: Option<&str>,
    locale: Option<&str>,
    scale_factor: f32,
) -> (FontScope, Vec<PositionedGlyph>) {
    // Separate standalone characters with spaces so independent character-set entries (e.g. 'f'
    // and 'i') do not accidentally fuse into a ligature and omit the base glyph.
    let mut isolated = String::with_capacity(unique_text.len().saturating_mul(2));
    for (idx, ch) in unique_text.chars().enumerate() {
        if idx > 0 {
            isolated.push(' ');
        }
        isolated.push(ch);
    }
    let mut seen_keys: BTreeSet<(u32, u16, u16)> = BTreeSet::new();
    let mut glyphs = Vec::new();
    let mut last_scope = document.draw_list().font_scope();
    for &size in font_sizes {
        let (scope, shaped) =
            document.shape_prewarm_glyphs(&isolated, size, font_family, locale, scale_factor);
        last_scope = scope;
        for glyph in shaped {
            let GlyphKey {
                font_id,
                glyph_id,
                size_px_q4,
            } = glyph.key;
            if seen_keys.insert((font_id, glyph_id, size_px_q4)) {
                glyphs.push(PositionedGlyph {
                    x: 0.0,
                    y: 0.0,
                    ..glyph
                });
            }
        }
    }
    (last_scope, glyphs)
}

#[cfg(test)]
mod prewarm_queue_tests {
    use super::*;

    fn synthetic_glyphs(count: usize, font_id: u32) -> Vec<PositionedGlyph> {
        (0..count)
            .map(|i| PositionedGlyph {
                key: GlyphKey {
                    font_id,
                    glyph_id: (i as u16).saturating_add(1),
                    size_px_q4: 256,
                },
                x: 0.0,
                y: 0.0,
            })
            .collect()
    }

    #[test]
    fn prewarm_queue_respects_priority_budget_and_continues_gracefully_after_budget_exhausted() {
        let ui = UiId(42);
        let queue = UiGlyphPrewarmQueue::with_budget(UiGlyphPrewarmBudget {
            max_new_glyphs_per_frame: NonZeroU32::new(64).unwrap(),
            max_evictions_per_frame: 0,
            max_budget_exhausted_retries: 3,
        });
        let common_id = queue.enqueue(
            UiGlyphWarmupPlan::new(ui, "常驻常用字集")
                .with_label("common_3500")
                .with_priority(UiGlyphPrewarmPriority::Normal),
        );
        let rare_id = queue.enqueue(
            UiGlyphWarmupPlan::new(ui, "彧毌蒯笮郯邳鄄")
                .with_label("three_kingdoms_rare")
                .with_priority(UiGlyphPrewarmPriority::Critical),
        );
        let scope = FontScope::new(7, 1);
        assert!(queue.install_prebuilt_glyphs(rare_id, 1, scope, synthetic_glyphs(100, 1)));
        assert!(queue.install_prebuilt_glyphs(common_id, 1, scope, synthetic_glyphs(80, 2)));

        // Frame 1: Critical plan runs first, warms 64 glyphs cleanly.
        let mut seen_fonts = Vec::new();
        let has_more = queue.step_with(ui, |_, _, slice, budget| {
            assert_eq!(budget.max_evictions, 0);
            seen_fonts.push((slice[0].key.font_id, slice.len()));
            let mut progress = GlyphWarmupProgress::default();
            progress.requested = slice.len() as u32;
            progress.newly_rasterized = slice.len() as u32;
            Ok(progress)
        });
        assert!(has_more);
        assert_eq!(seen_fonts, [(1, 64)]);

        // Frame 2: Simulate BudgetExhausted where glyphs <= 80 fit and glyphs > 80 are deferred.
        let has_more = queue.step_with(ui, |_, _, slice, _| {
            let mut progress = GlyphWarmupProgress::default();
            progress.requested = slice.len() as u32;
            for glyph in slice {
                if glyph.key.glyph_id <= 80 {
                    progress.newly_rasterized += 1;
                } else {
                    progress.deferred += 1;
                    progress.pressure = GlyphAtlasPressure::BudgetExhausted;
                }
            }
            Ok(progress)
        });
        assert!(has_more);
        let mid_report = queue.report();
        assert_eq!(mid_report.paused_plans, 1);
        assert_eq!(mid_report.total_budget_exhausted_frames, 1);
        assert_eq!(mid_report.plans[0].processed_glyphs, 80);
        assert_eq!(
            mid_report.plans[0].status,
            UiGlyphPrewarmStatus::PausedBudgetExhausted
        );

        // Frame 3: Atlas frees space; continuation finishes the remaining 20 of Critical AND starts 44 of Normal.
        let mut frame3_batches = Vec::new();
        let has_more = queue.step_with(ui, |_, _, slice, _| {
            frame3_batches.push((slice[0].key.font_id, slice.len()));
            let mut progress = GlyphWarmupProgress::default();
            progress.requested = slice.len() as u32;
            progress.newly_rasterized = slice.len() as u32;
            Ok(progress)
        });
        assert!(has_more);
        assert_eq!(frame3_batches, [(1, 20), (2, 44)]);

        // Frame 4: Remaining 36 glyphs of Normal plan finish cleanly.
        let has_more = queue.step_with(ui, |_, _, slice, _| {
            assert_eq!(slice[0].key.font_id, 2);
            assert_eq!(slice.len(), 36);
            let mut progress = GlyphWarmupProgress::default();
            progress.requested = 36;
            progress.already_resident = 10;
            progress.newly_rasterized = 26;
            Ok(progress)
        });
        assert!(!has_more);

        let final_report = queue.report();
        assert!(final_report.is_idle());
        assert_eq!(final_report.completed_plans, 2);
        assert_eq!(final_report.total_glyphs_remaining, 0);
        assert!((final_report.progress_ratio() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn out_of_order_deferred_then_resident_never_skips_deferred_glyph() {
        let ui = UiId(43);
        let queue = UiGlyphPrewarmQueue::with_budget(UiGlyphPrewarmBudget {
            max_new_glyphs_per_frame: NonZeroU32::new(8).unwrap(),
            max_evictions_per_frame: 0,
            max_budget_exhausted_retries: 4,
        });
        let id = queue.enqueue(UiGlyphWarmupPlan::new(ui, "彧毌"));
        let glyphs = synthetic_glyphs(2, 1); // glyph_id 1 = A (deferred), glyph_id 2 = B (resident)
        queue.install_prebuilt_glyphs(id, 1, FontScope::new(1, 0), glyphs);

        // Frame 1: A (glyph_id 1) is deferred while B (glyph_id 2) is already resident.
        let more = queue.step_with(ui, |_, _, slice, _| {
            let mut progress = GlyphWarmupProgress::default();
            progress.requested = slice.len() as u32;
            for glyph in slice {
                if glyph.key.glyph_id == 1 {
                    progress.deferred += 1;
                    progress.pressure = GlyphAtlasPressure::BudgetExhausted;
                } else {
                    progress.already_resident += 1;
                }
            }
            Ok(progress)
        });
        assert!(more);
        assert_eq!(queue.report().plans[0].processed_glyphs, 1);

        // Frame 2: Only A (glyph_id 1) must remain pending and be retried!
        let mut retried_ids = Vec::new();
        let more = queue.step_with(ui, |_, _, slice, _| {
            retried_ids.extend(slice.iter().map(|g| g.key.glyph_id));
            let mut progress = GlyphWarmupProgress::default();
            progress.requested = slice.len() as u32;
            progress.newly_rasterized = slice.len() as u32;
            Ok(progress)
        });
        assert!(!more);
        assert_eq!(retried_ids, [1]);
        assert_eq!(
            queue.report().plans[0].status,
            UiGlyphPrewarmStatus::Completed
        );
    }

    #[test]
    fn pinned_by_peer_parks_stalled_high_priority_plan_and_unblocks_lower_priority() {
        let ui = UiId(44);
        let queue = UiGlyphPrewarmQueue::with_budget(UiGlyphPrewarmBudget {
            max_new_glyphs_per_frame: NonZeroU32::new(16).unwrap(),
            max_evictions_per_frame: 1,
            max_budget_exhausted_retries: 2,
        });
        let high = queue.enqueue(
            UiGlyphWarmupPlan::new(ui, "高优")
                .with_label("high")
                .with_priority(UiGlyphPrewarmPriority::Critical),
        );
        let low = queue.enqueue(
            UiGlyphWarmupPlan::new(ui, "低优")
                .with_label("low")
                .with_priority(UiGlyphPrewarmPriority::Low),
        );
        let scope = FontScope::new(1, 0);
        queue.install_prebuilt_glyphs(high, 1, scope, synthetic_glyphs(4, 1));
        queue.install_prebuilt_glyphs(low, 1, scope, synthetic_glyphs(4, 2));

        // High plan keeps receiving PinnedByPeer with 0 progress; low plan's glyphs are resident.
        let mut low_completed_frame = None;
        for frame in 1..=3 {
            let mut eviction_grants = Vec::new();
            let more = queue.step_with(ui, |_, _, slice, budget| {
                eviction_grants.push(budget.max_evictions);
                let mut progress = GlyphWarmupProgress::default();
                progress.requested = slice.len() as u32;
                if slice[0].key.font_id == 1 {
                    progress.deferred = slice.len() as u32;
                    progress.pressure = GlyphAtlasPressure::PinnedByPeer;
                } else {
                    progress.already_resident = slice.len() as u32;
                }
                Ok(progress)
            });
            // Non-zero eviction allowance must never multiply across multiple calls in one frame.
            assert!(eviction_grants.iter().sum::<u32>() <= 1);
            if queue
                .report()
                .plans
                .iter()
                .any(|p| p.id == low && p.status == UiGlyphPrewarmStatus::Completed)
            {
                low_completed_frame.get_or_insert(frame);
            }
            if frame == 2 {
                // High plan parked after 2 stalled frames -> no infinite redraw spin!
                assert!(!more);
                break;
            }
        }
        assert!(low_completed_frame.is_some());
        let report = queue.report();
        assert_eq!(report.plans[0].status, UiGlyphPrewarmStatus::PausedPressure);
        assert_eq!(report.plans[1].status, UiGlyphPrewarmStatus::Completed);
    }

    #[test]
    fn residency_generation_reset_restarts_unfinished_and_wakes_paused_plans() {
        let ui = UiId(45);
        let queue = UiGlyphPrewarmQueue::with_budget(UiGlyphPrewarmBudget {
            max_new_glyphs_per_frame: NonZeroU32::new(4).unwrap(),
            max_evictions_per_frame: 0,
            max_budget_exhausted_retries: 1,
        });
        let id = queue.enqueue(UiGlyphWarmupPlan::new(ui, "彧毌蒯笮郯邳鄄"));
        queue.install_prebuilt_glyphs(id, 10, FontScope::new(1, 0), synthetic_glyphs(8, 1));

        // Warm 4 of 8 glyphs on generation 10, then exhaust budget on the remaining 4.
        assert!(queue.step_with(ui, |_, _, slice, _| {
            let mut p = GlyphWarmupProgress::default();
            p.requested = slice.len() as u32;
            p.newly_rasterized = slice.len() as u32;
            Ok(p)
        }));
        assert!(!queue.step_with(ui, |_, _, slice, _| {
            let mut p = GlyphWarmupProgress::default();
            p.requested = slice.len() as u32;
            p.deferred = slice.len() as u32;
            p.pressure = GlyphAtlasPressure::BudgetExhausted;
            Ok(p)
        }));
        assert_eq!(
            queue.report().plans[0].status,
            UiGlyphPrewarmStatus::PausedBudgetExhausted
        );

        // Device loss / atlas recreation bumps generation to 11 -> plan resets and wakes!
        queue.invalidate_surface_residency(ui, 11);
        let report = queue.report();
        assert_eq!(report.plans[0].status, UiGlyphPrewarmStatus::Queued);
        assert_eq!(report.plans[0].processed_glyphs, 0);
    }

    #[test]
    fn step_with_allows_reentrant_queries_handles_errors_as_failed_and_prunes_unmounted() {
        let ui = UiId(46);
        let queue = UiGlyphPrewarmQueue::default();
        let ok_id = queue.enqueue(UiGlyphWarmupPlan::new(ui, "甲乙"));
        let err_id = queue.enqueue(UiGlyphWarmupPlan::new(ui, "丙丁"));
        let orphan_id = queue.enqueue(UiGlyphWarmupPlan::new(UiId(999), "孤儿"));
        queue.install_prebuilt_glyphs(ok_id, 1, FontScope::new(1, 0), synthetic_glyphs(2, 1));
        queue.install_prebuilt_glyphs(err_id, 1, FontScope::new(1, 0), synthetic_glyphs(2, 2));

        // Re-entrant callback calling `queue.report()` must NOT deadlock!
        let cloned = queue.clone();
        queue.step_with(ui, |_, _, slice, _| {
            let _snapshot = cloned.report();
            if slice[0].key.font_id == 2 {
                return Err("InvalidSurface".into());
            }
            let mut p = GlyphWarmupProgress::default();
            p.requested = slice.len() as u32;
            p.newly_rasterized = slice.len() as u32;
            Ok(p)
        });

        let report = queue.report();
        let failed = report.plans.iter().find(|p| p.id == err_id).unwrap();
        assert_eq!(failed.status, UiGlyphPrewarmStatus::Failed);
        assert_eq!(failed.last_error.as_deref(), Some("InvalidSurface"));
        assert_eq!(failed.budget_exhausted_frames, 0);
        // `resume_paused()` must NOT resurrect Failed plans.
        assert_eq!(queue.resume_paused(), 0);

        // Pruning unmounted surfaces cancels orphan plan cleanly so queue becomes idle.
        assert_eq!(queue.prune_unmounted_surfaces(|id| id == ui), 1);
        let final_report = queue.report();
        assert!(final_report.is_idle());
        assert_eq!(
            final_report
                .plans
                .iter()
                .find(|p| p.id == orphan_id)
                .unwrap()
                .status,
            UiGlyphPrewarmStatus::Cancelled
        );
    }
}
