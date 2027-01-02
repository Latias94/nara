//! Multi-tier CPU crowd skeletal skinning evaluator built directly on [`CompiledSkinLayout`],
//! [`SkeletalClipAsset`], and [`SkeletalLodFastLane`].
//!
//! Evaluates thousands of animated crowd agents into contiguous mesh-local skinning palettes
//! without spawning per-bone ECS entities, reusing `prepose`'s FK kernels and `SkeletalLodFastLane`
//! with zero duplicate pose math.

use std::{collections::HashMap, sync::Arc};

use nara_core::{Affine3A, Mat4, Vec3};
use prepose::{ClipBindingRef, FkError, SampleError, ScaleInheritance};

use crate::{
    CompiledSkinLayout, DEFAULT_LOD_FAST_LANE_BONES, SkeletalClipAsset, SkeletalLodError,
    SkeletalLodFastLane,
};

/// Fixed work chunk size shared identically by parallel native and sequential Wasm execution.
const EVAL_CHUNK_SIZE: usize = 64;

/// Default cap on resident quantized LOD2 palette cache entries before stale eviction.
const DEFAULT_MAX_SHARED_CACHE_ENTRIES: usize = 2048;

/// Maximum palette joints supported by [`SkinnedCrowdEvaluator`], matching
/// `nara_render_data_3d::MAX_SKINNED_MULTI_MESH_JOINTS` (`256`).
const MAX_SKIN_JOINTS: usize = 256;

/// Sentinel quantized frame reserved for the exact end pose (`seconds >= duration`) of a
/// non-looping clip so it never collides with interior quantized frames.
const NON_LOOPING_END_FRAME: i64 = i64::MAX;

/// Precision tier for one crowd agent's skinning evaluation.
///
/// Ordered from highest precision (`Full = 0`) to lowest (`SharedCache = 2`) so taking the
/// minimum across active views automatically enforces the multi-view highest-precision rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum CrowdLodTier {
    /// Near-field: full skeleton evaluation at full update rate.
    Full = 0,
    /// Mid-field: [`SkeletalLodFastLane`] active bone subset (default 16 active joints) writing a
    /// full `joints_per_instance` palette, with optional staggered tick updates.
    FastLane = 1,
    /// Far-field: [`SkeletalLodFastLane`] backed by a shared quantized clip-frame palette cache
    /// so thousands of distant agents share a compact palette table in GPU memory.
    SharedCache = 2,
}

impl CrowdLodTier {
    /// Returns the higher-precision tier between `self` and `other`.
    #[must_use]
    pub fn highest_precision(self, other: Self) -> Self {
        self.min(other)
    }

    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// Policy controlling distance thresholds, active fast-lane bone count, stagger divisor,
/// quantized cache frame rate, and scale inheritance for [`SkinnedCrowdEvaluator`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrowdLodPolicy {
    /// Distance at or above which agents transition from [`CrowdLodTier::Full`] to
    /// [`CrowdLodTier::FastLane`].
    pub lod1_distance: f32,
    /// Distance at or above which agents transition from [`CrowdLodTier::FastLane`] to
    /// [`CrowdLodTier::SharedCache`].
    pub lod2_distance: f32,
    /// Number of active core bones evaluated by [`SkeletalLodFastLane`] for LOD1/LOD2.
    /// The emitted palette length ALWAYS stays equal to the full layout's `palette_len()`.
    pub lod1_active_bones: usize,
    /// Tick stagger divisor for [`CrowdLodTier::FastLane`] (`1` = update every tick, `2` = half
    /// the LOD1 agents per tick, preserving prior palettes on skipped ticks).
    pub lod1_stagger_divisor: u32,
    /// Quantized sampling frame rate (frames per second) for [`CrowdLodTier::SharedCache`].
    pub lod2_quantized_fps: f32,
    /// Maximum entries retained in the LOD2 shared quantized palette cache across frames.
    pub max_shared_cache_entries: usize,
    /// Scale inheritance rule forwarded to `prepose` FK evaluation.
    pub scale_inheritance: ScaleInheritance,
}

impl Default for CrowdLodPolicy {
    fn default() -> Self {
        Self {
            lod1_distance: 25.0,
            lod2_distance: 60.0,
            lod1_active_bones: DEFAULT_LOD_FAST_LANE_BONES,
            lod1_stagger_divisor: 2,
            lod2_quantized_fps: 15.0,
            max_shared_cache_entries: DEFAULT_MAX_SHARED_CACHE_ENTRIES,
            scale_inheritance: ScaleInheritance::FullAffine,
        }
    }
}

impl CrowdLodPolicy {
    /// Selects the precision tier for a single view distance.
    #[inline]
    #[must_use]
    pub fn select_tier_for_distance(&self, distance: f32) -> CrowdLodTier {
        let distance_or_far = |d: f32| {
            if d.is_finite() {
                d.max(0.)
            } else {
                f32::INFINITY
            }
        };
        let d = distance_or_far(distance);
        let lod1 = distance_or_far(self.lod1_distance);
        let lod2 = distance_or_far(self.lod2_distance).max(lod1);
        if d < lod1 {
            CrowdLodTier::Full
        } else if d < lod2 {
            CrowdLodTier::FastLane
        } else {
            CrowdLodTier::SharedCache
        }
    }

    /// Selects the highest-precision tier requested across all active `view_origins`.
    ///
    /// When `view_origins` is empty, defaults conservatively to [`CrowdLodTier::Full`].
    #[must_use]
    pub fn select_tier_for_views(
        &self,
        agent_world_position: Vec3,
        view_origins: &[Vec3],
    ) -> CrowdLodTier {
        if view_origins.is_empty() {
            return CrowdLodTier::Full;
        }
        let mut best = CrowdLodTier::SharedCache;
        for &origin in view_origins {
            let tier = self.select_tier_for_distance(agent_world_position.distance(origin));
            best = best.highest_precision(tier);
            if best == CrowdLodTier::Full {
                break;
            }
        }
        best
    }

    #[inline]
    fn active_prefix(self, layout: &CompiledSkinLayout) -> Result<Vec<u16>, CrowdEvalError> {
        let n = self.lod1_active_bones.clamp(1, layout.bone_count().max(1));
        Ok((0..u16::try_from(n).map_err(|_| CrowdEvalError::InvalidPaletteLength)?).collect())
    }
    fn resolved_stagger(&self) -> u32 {
        self.lod1_stagger_divisor.max(1)
    }

    #[inline]
    fn resolved_quantized_fps(&self) -> f64 {
        if self.lod2_quantized_fps.is_finite() && self.lod2_quantized_fps > 0.0 {
            f64::from(self.lod2_quantized_fps)
        } else {
            15.0
        }
    }
}

/// Per-agent animation input consumed by [`SkinnedCrowdEvaluator::evaluate`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrowdAgentAnimState {
    /// Index into the evaluator's registered clip list.
    pub clip_index: usize,
    /// Playback time in seconds.
    pub time_seconds: f64,
    /// World-space position used for multi-view LOD distance selection.
    pub world_position: Vec3,
    /// Optional minimum required precision tier merged with active views via highest-precision.
    pub min_tier: Option<CrowdLodTier>,
    /// Optional stable agent identity (e.g., ECS entity bits or crowd slot ID) validated against
    /// LOD1 staggered history so swapping or recycling agents forces immediate re-evaluation.
    pub agent_id: Option<u64>,
}

/// Strict 7-part key for LOD2 shared quantized skinning palettes.
///
/// Guarantees shared palettes are never reused across mismatched layouts, clip bindings, active
/// joint sets, scale inheritance policies, clips, quantized animation frames, or quantization FPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SharedPaletteCacheKey {
    pub compiled_layout_id: u64,
    pub clip_binding_id: u64,
    pub active_set_id: u64,
    pub scale_inheritance: u8,
    pub clip_id: u64,
    pub quantized_frame: i64,
    pub quantized_fps_bits: u64,
}

/// Errors from [`SkinnedCrowdEvaluator`] setup or batch evaluation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CrowdEvalError {
    #[error("compiled skin layout palette joint count must be in 1..={MAX_SKIN_JOINTS}")]
    InvalidPaletteLength,
    #[error(
        "agent {agent} references clip index {clip_index} out of {clip_count} registered clips"
    )]
    ClipIndexOutOfRange {
        agent: usize,
        clip_index: usize,
        clip_count: usize,
    },
    #[error("clip {clip_index} joint count {clip_joints} cannot bind to compiled layout")]
    ClipBindingMismatch {
        clip_index: usize,
        clip_joints: usize,
    },
    #[error("crowd palette slot count exceeds u32::MAX")]
    PaletteSlotOverflow,
    #[error("crowd matrix storage exceeds capacity")]
    MatrixCapacity,
    #[error("uncompressed clip builder requires 1..=16 non-empty uniform frames and fps > 0")]
    InvalidClipInput,
    #[error(transparent)]
    Clip(#[from] prepose::ClipError),
    #[error(transparent)]
    Sample(#[from] SampleError),
    #[error(transparent)]
    Fk(#[from] FkError),
    #[error(transparent)]
    Lod(#[from] SkeletalLodError),
}

/// Deterministic output of one [`SkinnedCrowdEvaluator::evaluate`] call, ready to upload into
/// `nara_render_data_3d::SkinnedPaletteBuffer3d::set_shared_palettes`.
#[derive(Clone, Debug, PartialEq)]
pub struct CrowdEvaluationOutput {
    /// Full palette joint count (`layout.palette_len()`, never truncated for LOD1/LOD2).
    pub joints_per_instance: u32,
    /// Contiguous `[palette_count * joints_per_instance]` mesh-local skinning matrices.
    pub matrices: Arc<[Mat4]>,
    /// Per-agent palette slot indices matching the input `agents` slice length.
    pub instance_palette_slots: Arc<[u32]>,
    /// Number of exact palettes used exclusively by LOD0 / LOD1 in [`Self::matrices`].
    pub unique_palette_count: usize,
    /// Number of distinct palettes referenced by LOD2 in [`Self::matrices`].
    pub shared_palette_count: usize,
    /// Agent counts per [`CrowdLodTier`]: `[Full, FastLane, SharedCache]`.
    pub tier_counts: [usize; 3],
    /// LOD1 agents that reused their previous tick's palette due to stagger policy.
    pub staggered_reused_count: usize,
    /// LOD2 agents reusing a resident, staggered, or same-frame palette without extra FK.
    pub cache_hits: usize,
    /// Distinct palettes referenced by LOD2 that required fresh FK this tick.
    pub cache_misses: usize,
}

impl CrowdEvaluationOutput {
    /// Total distinct palette slices resident in [`Self::matrices`].
    #[must_use]
    pub const fn total_palette_count(&self) -> usize {
        self.shared_palette_count + self.unique_palette_count
    }
}

struct RegisteredClip {
    asset: Arc<SkeletalClipAsset>,
    canonical_index: usize,
    clip_id: u64,
    clip_binding_id: u64,
}

struct CachedPaletteEntry {
    last_used_tick: u64,
    matrices: Box<[Mat4]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaggerHistoryMeta {
    agent_id: u64,
    clip_index: usize,
}

/// Multi-tier CPU crowd skinning evaluator sharing one [`CompiledSkinLayout`] and clip library.
///
/// Produces mesh-local skinning palettes (leaving instance world placement to `DrawData`) via
/// `nara_app::tasks::compute_pool()` on native targets and the identical deterministic sequential
/// kernel on Wasm.
pub struct SkinnedCrowdEvaluator {
    layout: Arc<CompiledSkinLayout>,
    compiled_layout_id: u64,
    policy: CrowdLodPolicy,
    fast_lane_template: SkeletalLodFastLane,
    active_set_id: u64,
    clips: Vec<RegisteredClip>,
    shared_cache: HashMap<SharedPaletteCacheKey, CachedPaletteEntry>,
    prev_agent_count: usize,
    previous_slots: Arc<[u32]>,
    prev_agent_meta: HashMap<usize, (StaggerHistoryMeta, prepose::SampleTime, usize)>,
    workers: Vec<SkeletalLodFastLane>,
    prev_agent_palettes: Option<Arc<[Mat4]>>,
    tick: u64,
    scratch: runtime::FrameScratch,
}

impl SkinnedCrowdEvaluator {
    /// Builds a crowd evaluator for `layout` using prefix-selected core bones (`policy.lod1_active_bones`).
    pub fn new(
        layout: Arc<CompiledSkinLayout>,
        policy: CrowdLodPolicy,
    ) -> Result<Self, CrowdEvalError> {
        let leaves = policy.active_prefix(&layout)?;
        Self::with_active_leaves(layout, &leaves, policy)
    }

    /// Builds a crowd evaluator for `layout` with explicit `active_leaves` for LOD1/LOD2
    /// [`SkeletalLodFastLane`] evaluation.
    pub fn with_active_leaves(
        layout: Arc<CompiledSkinLayout>,
        active_leaves: &[u16],
        policy: CrowdLodPolicy,
    ) -> Result<Self, CrowdEvalError> {
        let palette_len = layout.palette_len();
        if palette_len == 0 || palette_len > MAX_SKIN_JOINTS {
            return Err(CrowdEvalError::InvalidPaletteLength);
        }
        let compiled_layout_id = hash_compiled_layout(&layout);
        let fast_lane_template =
            SkeletalLodFastLane::from_compiled_layout(&layout, active_leaves, compiled_layout_id)?;
        let active_set_id = hash_u16_slice(fast_lane_template.active_joints());
        Ok(Self {
            layout,
            compiled_layout_id,
            policy,
            fast_lane_template,
            active_set_id,
            clips: Vec::new(),
            shared_cache: HashMap::new(),
            prev_agent_count: 0,
            previous_slots: Arc::default(),
            prev_agent_meta: HashMap::new(),
            workers: Vec::new(),
            prev_agent_palettes: None,
            tick: 0,
            scratch: runtime::FrameScratch::default(),
        })
    }

    /// Registers a validated [`SkeletalClipAsset`] and returns its `clip_index`.
    pub fn register_clip(&mut self, clip: Arc<SkeletalClipAsset>) -> Result<usize, CrowdEvalError> {
        let clip_index = self.clips.len();
        let Some(binding) = self.layout.resolve_clip_binding(clip.joint_count()) else {
            return Err(CrowdEvalError::ClipBindingMismatch {
                clip_index,
                clip_joints: clip.joint_count(),
            });
        };
        let clip_binding_id = hash_clip_binding(binding);
        let clip_id = hash_bytes(clip.as_bytes());
        // A fixed layout resolves the same binding for equal clip bytes. Keep public
        // indices distinct for agent history, but evaluate aliases as one pose.
        let canonical_index = self
            .clips
            .iter()
            .position(|other| {
                other.clip_id == clip_id
                    && other.clip_binding_id == clip_binding_id
                    && other.asset.as_bytes() == clip.as_bytes()
            })
            .unwrap_or(clip_index);
        self.clips.push(RegisteredClip {
            asset: clip,
            canonical_index,
            clip_id,
            clip_binding_id,
        });
        Ok(clip_index)
    }

    /// Returns the evaluator's compiled layout.
    #[must_use]
    pub fn layout(&self) -> &CompiledSkinLayout {
        &self.layout
    }

    /// Returns the deterministic layout identity hash used in [`SharedPaletteCacheKey`].
    #[must_use]
    pub const fn compiled_layout_id(&self) -> u64 {
        self.compiled_layout_id
    }

    /// Returns the deterministic active-joint-set identity hash used in [`SharedPaletteCacheKey`].
    #[must_use]
    pub const fn active_set_id(&self) -> u64 {
        self.active_set_id
    }

    /// Returns the active LOD fast-lane joint indices.
    #[must_use]
    pub fn fast_lane_active_joints(&self) -> &[u16] {
        self.fast_lane_template.active_joints()
    }

    /// Returns the active [`CrowdLodPolicy`].
    #[must_use]
    pub const fn policy(&self) -> CrowdLodPolicy {
        self.policy
    }

    /// Updates the [`CrowdLodPolicy`], recompiling the fast lane if `lod1_active_bones` changed
    /// and invalidating staggered LOD1 history whenever evaluation semantics change.
    pub fn set_policy(&mut self, policy: CrowdLodPolicy) -> Result<(), CrowdEvalError> {
        let mut invalidate_stagger = policy.scale_inheritance != self.policy.scale_inheritance
            || policy.resolved_stagger() != self.policy.resolved_stagger();
        if policy.lod1_active_bones != self.policy.lod1_active_bones {
            let active_leaves = policy.active_prefix(&self.layout)?;
            self.fast_lane_template = SkeletalLodFastLane::from_compiled_layout(
                &self.layout,
                &active_leaves,
                self.compiled_layout_id,
            )?;
            self.active_set_id = hash_u16_slice(self.fast_lane_template.active_joints());
            invalidate_stagger = true;
        }
        if invalidate_stagger {
            self.clear_history();
        }
        self.policy = policy;
        self.evict_shared_cache();
        Ok(())
    }

    /// Clears all staggered-update history and cached LOD2 palettes.
    pub fn reset(&mut self) {
        self.shared_cache.clear();
        self.clear_history();
        self.tick = 0;
    }

    fn clear_history(&mut self) {
        self.workers.clear();
        self.prev_agent_count = 0;
        self.previous_slots = Arc::default();
        self.prev_agent_meta.clear();
        self.prev_agent_palettes = None;
    }

    /// Returns the number of currently resident LOD2 shared palette cache entries.
    #[must_use]
    pub fn shared_cache_len(&self) -> usize {
        self.shared_cache.len()
    }

    /// Evaluates all `agents` against `view_origins` using the native parallel compute pool when
    /// available (and the identical deterministic sequential kernel on Wasm / small batches).
    pub fn evaluate(
        &mut self,
        agents: &[CrowdAgentAnimState],
        view_origins: &[Vec3],
    ) -> Result<CrowdEvaluationOutput, CrowdEvalError> {
        let use_parallel = cfg!(all(feature = "runtime", not(target_arch = "wasm32")))
            && agents.len() >= EVAL_CHUNK_SIZE * 2;
        self.evaluate_internal(agents, view_origins, use_parallel)
    }

    /// Evaluates all `agents` strictly sequentially using the shared chunk kernel.
    pub fn evaluate_sequential(
        &mut self,
        agents: &[CrowdAgentAnimState],
        view_origins: &[Vec3],
    ) -> Result<CrowdEvaluationOutput, CrowdEvalError> {
        self.evaluate_internal(agents, view_origins, false)
    }

    fn build_shared_cache_key(
        &self,
        clip: &RegisteredClip,
        time_seconds: f64,
    ) -> (SharedPaletteCacheKey, f64) {
        let quantized_fps = self.policy.resolved_quantized_fps();
        let (quantized_frame, quantized_seconds) =
            quantize_clip_time(&clip.asset, time_seconds, quantized_fps);
        (
            SharedPaletteCacheKey {
                compiled_layout_id: self.compiled_layout_id,
                clip_binding_id: clip.clip_binding_id,
                active_set_id: self.active_set_id,
                scale_inheritance: scale_inheritance_tag(self.policy.scale_inheritance),
                clip_id: clip.clip_id,
                quantized_frame,
                quantized_fps_bits: (quantized_fps + 0.0).to_bits(),
            },
            quantized_seconds,
        )
    }

    /// Computes the exact [`SharedPaletteCacheKey`] and quantized sample time for an agent.
    pub fn shared_cache_key(
        &self,
        clip_index: usize,
        time_seconds: f64,
    ) -> Result<(SharedPaletteCacheKey, f64), CrowdEvalError> {
        let clip = self
            .clips
            .get(clip_index)
            .ok_or(CrowdEvalError::ClipIndexOutOfRange {
                agent: 0,
                clip_index,
                clip_count: self.clips.len(),
            })?;
        if !time_seconds.is_finite() {
            return Err(SampleError::InvalidTime.into());
        }
        Ok(self.build_shared_cache_key(clip, time_seconds))
    }
}

mod bake;
mod cache;
mod runtime;
pub use bake::build_uncompressed_skeletal_clip;
use cache::*;

#[cfg(test)]
#[path = "../tests/unit/animation/crowd.rs"]
mod tests;
