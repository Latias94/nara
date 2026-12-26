//! Multi-tier CPU crowd skeletal skinning evaluator built directly on [`CompiledSkinLayout`],
//! [`SkeletalClipAsset`], and [`SkeletalLodFastLane`].
//!
//! Evaluates thousands of animated crowd agents into contiguous mesh-local skinning palettes
//! without spawning per-bone ECS entities, reusing `prepose`'s FK kernels and `SkeletalLodFastLane`
//! with zero duplicate pose math.

use std::{collections::HashMap, sync::Arc};

use nara_core::{Affine3A, Mat4, Vec3};
use prepose::{
    ClipBindingRef, FkError, LocalPose, PoseWriter, SampleError, ScaleInheritance,
    local_to_skinning_matrices_mapped,
};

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
    #[inline]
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
        let d = if distance.is_finite() {
            distance.max(0.0)
        } else {
            f32::INFINITY
        };
        let lod1 = if self.lod1_distance.is_finite() {
            self.lod1_distance.max(0.0)
        } else {
            f32::INFINITY
        };
        let lod2 = if self.lod2_distance.is_finite() {
            self.lod2_distance.max(lod1)
        } else {
            f32::INFINITY
        };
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
    /// Number of unique (LOD0 / LOD1) palettes stored in [`Self::matrices`].
    pub unique_palette_count: usize,
    /// Number of deduplicated shared (LOD2) palettes stored in [`Self::matrices`].
    pub shared_palette_count: usize,
    /// Agent counts per [`CrowdLodTier`]: `[Full, FastLane, SharedCache]`.
    pub tier_counts: [usize; 3],
    /// LOD1 agents that reused their previous tick's palette due to stagger policy.
    pub staggered_reused_count: usize,
    /// LOD2 shared palette cache hits reused without re-evaluating FK.
    pub cache_hits: usize,
    /// LOD2 shared palette cache misses freshly evaluated this tick.
    pub cache_misses: usize,
}

impl CrowdEvaluationOutput {
    /// Total distinct palette slices resident in [`Self::matrices`].
    #[inline]
    #[must_use]
    pub const fn total_palette_count(&self) -> usize {
        self.shared_palette_count + self.unique_palette_count
    }
}

struct RegisteredClip {
    asset: Arc<SkeletalClipAsset>,
    clip_id: u64,
    clip_binding_id: u64,
}

struct CachedPaletteEntry {
    last_used_tick: u64,
    matrices: Box<[Mat4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StaggerHistoryMeta {
    agent_id: Option<u64>,
    clip_index: usize,
    clip_id: u64,
    active_set_id: u64,
    scale_inheritance: u8,
}

#[derive(Clone, Copy)]
enum EvalJob {
    Full {
        slot_index: usize,
        clip_index: usize,
        time_seconds: f64,
    },
    FastLane {
        slot_index: usize,
        clip_index: usize,
        time_seconds: f64,
    },
    SharedMiss {
        slot_index: usize,
        clip_index: usize,
        quantized_seconds: f64,
        key: SharedPaletteCacheKey,
    },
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
    prev_agent_meta: Vec<Option<StaggerHistoryMeta>>,
    prev_agent_palettes: Vec<Mat4>,
    tick: u64,
}

impl SkinnedCrowdEvaluator {
    /// Builds a crowd evaluator for `layout` using prefix-selected core bones (`policy.lod1_active_bones`).
    pub fn new(
        layout: Arc<CompiledSkinLayout>,
        policy: CrowdLodPolicy,
    ) -> Result<Self, CrowdEvalError> {
        let active_count = policy
            .lod1_active_bones
            .clamp(1, layout.bone_count().max(1));
        let active_leaves: Vec<u16> = (0..active_count as u16).collect();
        Self::with_active_leaves(layout, &active_leaves, policy)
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
            prev_agent_meta: Vec::new(),
            prev_agent_palettes: Vec::new(),
            tick: 0,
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
        self.clips.push(RegisteredClip {
            asset: clip,
            clip_id,
            clip_binding_id,
        });
        Ok(clip_index)
    }

    /// Returns the evaluator's compiled layout.
    #[inline]
    #[must_use]
    pub fn layout(&self) -> &CompiledSkinLayout {
        &self.layout
    }

    /// Returns the deterministic layout identity hash used in [`SharedPaletteCacheKey`].
    #[inline]
    #[must_use]
    pub const fn compiled_layout_id(&self) -> u64 {
        self.compiled_layout_id
    }

    /// Returns the deterministic active-joint-set identity hash used in [`SharedPaletteCacheKey`].
    #[inline]
    #[must_use]
    pub const fn active_set_id(&self) -> u64 {
        self.active_set_id
    }

    /// Returns the active LOD fast-lane joint indices.
    #[inline]
    #[must_use]
    pub fn fast_lane_active_joints(&self) -> &[u16] {
        self.fast_lane_template.active_joints()
    }

    /// Returns the active [`CrowdLodPolicy`].
    #[inline]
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
            let active_count = policy
                .lod1_active_bones
                .clamp(1, self.layout.bone_count().max(1));
            let active_leaves: Vec<u16> = (0..active_count as u16).collect();
            self.fast_lane_template = SkeletalLodFastLane::from_compiled_layout(
                &self.layout,
                &active_leaves,
                self.compiled_layout_id,
            )?;
            self.active_set_id = hash_u16_slice(self.fast_lane_template.active_joints());
            invalidate_stagger = true;
        }
        if invalidate_stagger {
            self.prev_agent_meta.fill(None);
        }
        self.policy = policy;
        self.evict_shared_cache();
        Ok(())
    }

    /// Clears all staggered-update history and cached LOD2 palettes.
    pub fn reset(&mut self) {
        self.shared_cache.clear();
        self.prev_agent_count = 0;
        self.prev_agent_meta.clear();
        self.prev_agent_palettes.clear();
        self.tick = 0;
    }

    /// Returns the number of currently resident LOD2 shared palette cache entries.
    #[inline]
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
                quantized_fps_bits: quantized_fps.to_bits(),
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
        Ok(self.build_shared_cache_key(clip, time_seconds))
    }

    fn evict_shared_cache(&mut self) {
        let max_entries = self.policy.max_shared_cache_entries;
        if max_entries == 0 {
            self.shared_cache.clear();
            return;
        }
        if self.shared_cache.len() > max_entries {
            let mut entries: Vec<(u64, SharedPaletteCacheKey)> = self
                .shared_cache
                .iter()
                .map(|(&k, v)| (v.last_used_tick, k))
                .collect();
            entries.sort_unstable_by_key(|&(tick, key)| {
                (
                    tick,
                    key.clip_id,
                    key.quantized_frame,
                    key.quantized_fps_bits,
                    key.compiled_layout_id,
                    key.clip_binding_id,
                    key.active_set_id,
                    key.scale_inheritance,
                )
            });
            let remove_count = self.shared_cache.len() - max_entries;
            for &(_, key) in entries.iter().take(remove_count) {
                self.shared_cache.remove(&key);
            }
        }
    }

    fn evaluate_internal(
        &mut self,
        agents: &[CrowdAgentAnimState],
        view_origins: &[Vec3],
        use_parallel: bool,
    ) -> Result<CrowdEvaluationOutput, CrowdEvalError> {
        let joints = self.layout.palette_len();
        let joints_u32 = u32::try_from(joints).map_err(|_| CrowdEvalError::InvalidPaletteLength)?;
        let current_tick = self.tick;

        if agents.is_empty() {
            self.tick = current_tick.wrapping_add(1);
            self.prev_agent_count = 0;
            self.prev_agent_meta.clear();
            self.prev_agent_palettes.clear();
            return Ok(CrowdEvaluationOutput {
                joints_per_instance: joints_u32,
                matrices: Arc::from([]),
                instance_palette_slots: Arc::from([]),
                unique_palette_count: 0,
                shared_palette_count: 0,
                tier_counts: [0; 3],
                staggered_reused_count: 0,
                cache_hits: 0,
                cache_misses: 0,
            });
        }

        // Validate all agent inputs before mutating any evaluator state (`tick`, stagger history,
        // or shared cache timestamps) so a failed call leaves the evaluator unchanged.
        let history_same_len = self.prev_agent_count == agents.len();
        let stagger_divisor = u64::from(self.policy.resolved_stagger());
        let scale_tag = scale_inheritance_tag(self.policy.scale_inheritance);

        let mut tier_counts = [0usize; 3];
        let mut staggered_reused_count = 0usize;
        let mut cache_hits = 0usize;
        let mut cache_misses = 0usize;

        // Deterministic shared slot assignment (in first-seen agent order).
        let mut shared_key_to_slot: HashMap<SharedPaletteCacheKey, usize> = HashMap::new();
        let mut shared_keys_order: Vec<SharedPaletteCacheKey> = Vec::new();
        let mut shared_hit_keys: Vec<SharedPaletteCacheKey> = Vec::new();
        let mut shared_miss_specs: Vec<(usize, usize, f64, SharedPaletteCacheKey)> = Vec::new();

        // Per-agent assignment before combining `[shared_slots..., unique_slots...]`.
        enum AgentSlotRef {
            Shared(usize),
            Unique(usize),
        }
        let mut agent_refs: Vec<AgentSlotRef> = Vec::with_capacity(agents.len());
        let mut unique_jobs: Vec<(usize, CrowdLodTier, usize, f64, bool)> = Vec::new();
        let mut unique_agent_indices: Vec<usize> = Vec::new();
        let mut unique_agent_metas: Vec<StaggerHistoryMeta> = Vec::new();

        for (agent_idx, agent) in agents.iter().enumerate() {
            let clip =
                self.clips
                    .get(agent.clip_index)
                    .ok_or(CrowdEvalError::ClipIndexOutOfRange {
                        agent: agent_idx,
                        clip_index: agent.clip_index,
                        clip_count: self.clips.len(),
                    })?;
            let view_tier = self
                .policy
                .select_tier_for_views(agent.world_position, view_origins);
            let tier = agent
                .min_tier
                .map_or(view_tier, |min_tier| view_tier.highest_precision(min_tier));
            tier_counts[tier.index()] += 1;

            match tier {
                CrowdLodTier::SharedCache => {
                    let (key, quantized_seconds) =
                        self.build_shared_cache_key(clip, agent.time_seconds);
                    let shared_slot = if let Some(&existing) = shared_key_to_slot.get(&key) {
                        cache_hits += 1;
                        existing
                    } else {
                        let slot = shared_keys_order.len();
                        shared_key_to_slot.insert(key, slot);
                        shared_keys_order.push(key);
                        if self.shared_cache.contains_key(&key) {
                            shared_hit_keys.push(key);
                            cache_hits += 1;
                        } else {
                            cache_misses += 1;
                            shared_miss_specs.push((
                                slot,
                                agent.clip_index,
                                quantized_seconds,
                                key,
                            ));
                        }
                        slot
                    };
                    agent_refs.push(AgentSlotRef::Shared(shared_slot));
                }
                CrowdLodTier::Full | CrowdLodTier::FastLane => {
                    let unique_index = unique_agent_indices.len();
                    let meta = StaggerHistoryMeta {
                        agent_id: agent.agent_id,
                        clip_index: agent.clip_index,
                        clip_id: clip.clip_id,
                        active_set_id: self.active_set_id,
                        scale_inheritance: scale_tag,
                    };
                    let history_matches =
                        history_same_len && self.prev_agent_meta[agent_idx] == Some(meta);
                    let stagger_id = agent.agent_id.unwrap_or(agent_idx as u64);
                    let skip_for_stagger = tier == CrowdLodTier::FastLane
                        && stagger_divisor > 1
                        && history_matches
                        && !stagger_id
                            .wrapping_add(current_tick)
                            .is_multiple_of(stagger_divisor);
                    if skip_for_stagger {
                        staggered_reused_count += 1;
                    }
                    unique_agent_indices.push(agent_idx);
                    unique_agent_metas.push(meta);
                    unique_jobs.push((
                        unique_index,
                        tier,
                        agent.clip_index,
                        agent.time_seconds,
                        skip_for_stagger,
                    ));
                    agent_refs.push(AgentSlotRef::Unique(unique_index));
                }
            }
        }

        let shared_palette_count = shared_keys_order.len();
        let unique_palette_count = unique_agent_indices.len();
        let total_palettes = shared_palette_count + unique_palette_count;
        if u32::try_from(total_palettes).is_err() {
            return Err(CrowdEvalError::PaletteSlotOverflow);
        }

        let mut matrices = vec![Mat4::IDENTITY; total_palettes * joints];

        // Fill already-cached shared LOD2 slots before running evaluation jobs.
        for (slot, key) in shared_keys_order.iter().enumerate() {
            if let Some(entry) = self.shared_cache.get(key) {
                let dst = &mut matrices[slot * joints..(slot + 1) * joints];
                dst.copy_from_slice(&entry.matrices);
            }
        }

        // Copy retained staggered LOD1 palettes and collect jobs that need FK evaluation.
        let mut jobs: Vec<EvalJob> =
            Vec::with_capacity(shared_miss_specs.len() + unique_jobs.len());
        for &(shared_slot, clip_index, quantized_seconds, key) in &shared_miss_specs {
            jobs.push(EvalJob::SharedMiss {
                slot_index: shared_slot,
                clip_index,
                quantized_seconds,
                key,
            });
        }
        for &(unique_idx, tier, clip_index, time_seconds, skip_for_stagger) in &unique_jobs {
            let slot_index = shared_palette_count + unique_idx;
            if skip_for_stagger {
                let agent_idx = unique_agent_indices[unique_idx];
                let src = &self.prev_agent_palettes[agent_idx * joints..(agent_idx + 1) * joints];
                let dst = &mut matrices[slot_index * joints..(slot_index + 1) * joints];
                dst.copy_from_slice(src);
            } else {
                jobs.push(match tier {
                    CrowdLodTier::Full => EvalJob::Full {
                        slot_index,
                        clip_index,
                        time_seconds,
                    },
                    CrowdLodTier::FastLane => EvalJob::FastLane {
                        slot_index,
                        clip_index,
                        time_seconds,
                    },
                    CrowdLodTier::SharedCache => unreachable!(),
                });
            }
        }

        // Execute evaluation jobs through the shared deterministic chunk kernel.
        // This is the final fallible step; commit state mutations only after it succeeds.
        let mut job_outputs = Vec::new();
        if !jobs.is_empty() {
            job_outputs.resize(jobs.len() * joints, Mat4::IDENTITY);
            evaluate_jobs(
                &self.layout,
                self.compiled_layout_id,
                &self.fast_lane_template,
                &self.clips,
                self.policy.scale_inheritance,
                &jobs,
                &mut job_outputs,
                use_parallel,
            )?;
        }

        // --- Infallible commit phase ---
        self.tick = current_tick.wrapping_add(1);

        for key in shared_hit_keys {
            if let Some(entry) = self.shared_cache.get_mut(&key) {
                entry.last_used_tick = current_tick;
            }
        }
        for (job_idx, &job) in jobs.iter().enumerate() {
            let src = &job_outputs[job_idx * joints..(job_idx + 1) * joints];
            let slot_index = match job {
                EvalJob::Full { slot_index, .. }
                | EvalJob::FastLane { slot_index, .. }
                | EvalJob::SharedMiss { slot_index, .. } => slot_index,
            };
            matrices[slot_index * joints..(slot_index + 1) * joints].copy_from_slice(src);
            if let EvalJob::SharedMiss { key, .. } = job
                && self.policy.max_shared_cache_entries > 0
            {
                self.shared_cache.insert(
                    key,
                    CachedPaletteEntry {
                        last_used_tick: current_tick,
                        matrices: src.to_vec().into_boxed_slice(),
                    },
                );
            }
        }

        if !history_same_len {
            self.prev_agent_count = agents.len();
            self.prev_agent_meta.clear();
            self.prev_agent_meta.resize(agents.len(), None);
            self.prev_agent_palettes.clear();
            self.prev_agent_palettes
                .resize(agents.len() * joints, Mat4::IDENTITY);
        }

        // Persist updated unique palettes and identity metadata for future staggered LOD1 reuse.
        for (unique_idx, (&agent_idx, &meta)) in unique_agent_indices
            .iter()
            .zip(unique_agent_metas.iter())
            .enumerate()
        {
            let slot_index = shared_palette_count + unique_idx;
            let src = &matrices[slot_index * joints..(slot_index + 1) * joints];
            self.prev_agent_palettes[agent_idx * joints..(agent_idx + 1) * joints]
                .copy_from_slice(src);
            self.prev_agent_meta[agent_idx] = Some(meta);
        }
        // Invalidate previous unique cache for agents currently in SharedCache so returning to
        // FastLane always evaluates fresh on the first tick back.
        for (agent_idx, slot_ref) in agent_refs.iter().enumerate() {
            if matches!(slot_ref, AgentSlotRef::Shared(_)) {
                self.prev_agent_meta[agent_idx] = None;
            }
        }

        // Strictly enforce configured cross-frame cache capacity after building current output.
        self.evict_shared_cache();

        let instance_palette_slots: Vec<u32> = agent_refs
            .into_iter()
            .map(|r| match r {
                AgentSlotRef::Shared(slot) => slot as u32,
                AgentSlotRef::Unique(idx) => (shared_palette_count + idx) as u32,
            })
            .collect();

        Ok(CrowdEvaluationOutput {
            joints_per_instance: joints_u32,
            matrices: matrices.into(),
            instance_palette_slots: instance_palette_slots.into(),
            unique_palette_count,
            shared_palette_count,
            tier_counts,
            staggered_reused_count,
            cache_hits,
            cache_misses,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_jobs(
    layout: &CompiledSkinLayout,
    skeleton_hash: u64,
    fast_lane_template: &SkeletalLodFastLane,
    clips: &[RegisteredClip],
    scale_inheritance: ScaleInheritance,
    jobs: &[EvalJob],
    outputs: &mut [Mat4],
    use_parallel: bool,
) -> Result<(), CrowdEvalError> {
    #[cfg(all(feature = "runtime", not(target_arch = "wasm32")))]
    if use_parallel && jobs.len() >= EVAL_CHUNK_SIZE * 2 {
        let joints = layout.palette_len();
        let pool = nara_app::tasks::compute_pool();
        let results: Vec<Result<(), CrowdEvalError>> = pool.scope(|scope| {
            for (job_chunk, out_chunk) in jobs
                .chunks(EVAL_CHUNK_SIZE)
                .zip(outputs.chunks_mut(EVAL_CHUNK_SIZE * joints))
            {
                let fast_lane_clone = fast_lane_template.clone();
                scope.spawn(async move {
                    evaluate_job_chunk(
                        layout,
                        skeleton_hash,
                        fast_lane_clone,
                        clips,
                        scale_inheritance,
                        job_chunk,
                        out_chunk,
                    )
                });
            }
        });
        for result in results {
            result?;
        }
        return Ok(());
    }
    let _ = use_parallel;
    evaluate_job_chunk(
        layout,
        skeleton_hash,
        fast_lane_template.clone(),
        clips,
        scale_inheritance,
        jobs,
        outputs,
    )
}

/// Shared deterministic evaluation kernel executed identically on native chunks and Wasm.
fn evaluate_job_chunk(
    layout: &CompiledSkinLayout,
    skeleton_hash: u64,
    mut fast_lane: SkeletalLodFastLane,
    clips: &[RegisteredClip],
    scale_inheritance: ScaleInheritance,
    jobs: &[EvalJob],
    out_matrices: &mut [Mat4],
) -> Result<(), CrowdEvalError> {
    let bone_count = layout.bone_count();
    let palette_len = layout.palette_len();
    let rest_transforms: Vec<prepose::Transform> = layout
        .afterpose_skeleton()
        .rest_locals()
        .iter()
        .copied()
        .map(crate::afterpose_to_prepose_transform)
        .collect();
    let mut local_transforms = rest_transforms.clone();
    let mut local_scratch = LocalPose::identity(bone_count, true);
    let mut model_scratch = vec![Affine3A::IDENTITY; bone_count];
    let skeleton_view = layout.prepose_skeleton_view(skeleton_hash);

    struct SlicePoseWriter<'a>(&'a mut [prepose::Transform]);
    impl PoseWriter for SlicePoseWriter<'_> {
        #[inline]
        fn expected_len(&self) -> Option<usize> {
            Some(self.0.len())
        }
        #[inline]
        fn write_rotation(&mut self, joint: usize, rotation: nara_core::Quat) {
            self.0[joint].rotation = rotation;
        }
        #[inline]
        fn write_translation(&mut self, joint: usize, translation: Vec3) {
            self.0[joint].translation = translation;
        }
        #[inline]
        fn write_scale(&mut self, joint: usize, scale: Vec3) {
            self.0[joint].scale = scale;
        }
        #[inline]
        fn write_transform(&mut self, joint: usize, transform: prepose::Transform) {
            self.0[joint] = transform;
        }
    }

    for (job, out_slice) in jobs.iter().zip(out_matrices.chunks_exact_mut(palette_len)) {
        match *job {
            EvalJob::Full {
                clip_index,
                time_seconds,
                ..
            } => {
                let clip = &clips[clip_index].asset;
                let binding = layout.resolve_clip_binding(clip.joint_count()).ok_or(
                    CrowdEvalError::ClipBindingMismatch {
                        clip_index,
                        clip_joints: clip.joint_count(),
                    },
                )?;
                local_transforms.copy_from_slice(&rest_transforms);
                let mut writer = SlicePoseWriter(&mut local_transforms);
                clip.sample_pose_writer(
                    time_seconds,
                    binding,
                    Some(skeleton_view.rest_pose),
                    &mut writer,
                )?;
                local_scratch
                    .as_mut()
                    .copy_from_transforms(&local_transforms)
                    .expect("local_scratch matches bone count with scale storage");
                local_to_skinning_matrices_mapped(
                    &skeleton_view,
                    local_scratch.as_ref(),
                    Affine3A::IDENTITY,
                    Affine3A::IDENTITY,
                    scale_inheritance,
                    layout.palette_bones_u16(),
                    layout.inverse_bind(),
                    &mut model_scratch,
                    out_slice,
                )?;
            }
            EvalJob::FastLane {
                clip_index,
                time_seconds,
                ..
            } => {
                let clip = &clips[clip_index].asset;
                let binding = layout.resolve_clip_binding(clip.joint_count()).ok_or(
                    CrowdEvalError::ClipBindingMismatch {
                        clip_index,
                        clip_joints: clip.joint_count(),
                    },
                )?;
                fast_lane.evaluate_skinning_matrices(
                    clip,
                    time_seconds,
                    binding,
                    Affine3A::IDENTITY,
                    Affine3A::IDENTITY,
                    scale_inheritance,
                    out_slice,
                )?;
            }
            EvalJob::SharedMiss {
                clip_index,
                quantized_seconds,
                ..
            } => {
                let clip = &clips[clip_index].asset;
                let binding = layout.resolve_clip_binding(clip.joint_count()).ok_or(
                    CrowdEvalError::ClipBindingMismatch {
                        clip_index,
                        clip_joints: clip.joint_count(),
                    },
                )?;
                fast_lane.evaluate_skinning_matrices(
                    clip,
                    quantized_seconds,
                    binding,
                    Affine3A::IDENTITY,
                    Affine3A::IDENTITY,
                    scale_inheritance,
                    out_slice,
                )?;
            }
        }
    }
    Ok(())
}

fn quantize_clip_time(clip: &SkeletalClipAsset, seconds: f64, fps: f64) -> (i64, f64) {
    let duration = clip.duration_secs_f64();
    if !seconds.is_finite() || duration <= 0.0 {
        return (0, 0.0);
    }
    if clip.is_looping() {
        let frame_count = ((duration * fps).round() as i64).max(1);
        let wrapped = seconds.rem_euclid(duration);
        let frame = ((wrapped * fps).floor() as i64).rem_euclid(frame_count);
        let quantized_seconds = (frame as f64) / fps;
        (frame, quantized_seconds.min(duration))
    } else {
        if seconds <= 0.0 {
            return (0, 0.0);
        }
        if seconds >= duration {
            return (NON_LOOPING_END_FRAME, duration);
        }
        let frame = (seconds * fps).round() as i64;
        let quantized_seconds = (frame as f64) / fps;
        if quantized_seconds >= duration {
            (NON_LOOPING_END_FRAME, duration)
        } else {
            (frame, quantized_seconds.max(0.0))
        }
    }
}

fn scale_inheritance_tag(policy: ScaleInheritance) -> u8 {
    match policy {
        ScaleInheritance::FullAffine => 0,
        ScaleInheritance::IgnoreParentScale => 1,
    }
}

// Deterministic FNV-1a 64-bit hashes so cache keys are stable across runs and targets.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv_bytes(mut state: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        state ^= u64::from(b);
        state = state.wrapping_mul(FNV_PRIME);
    }
    state
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    fnv_bytes(FNV_OFFSET, bytes)
}

fn hash_u16_slice(values: &[u16]) -> u64 {
    let mut state = fnv_bytes(FNV_OFFSET, &(values.len() as u64).to_le_bytes());
    for &v in values {
        state = fnv_bytes(state, &v.to_le_bytes());
    }
    state
}

fn hash_compiled_layout(layout: &CompiledSkinLayout) -> u64 {
    let mut state = FNV_OFFSET;
    state = fnv_bytes(state, &(layout.bone_count() as u64).to_le_bytes());
    for &p in layout.parents_u16() {
        state = fnv_bytes(state, &p.to_le_bytes());
    }
    for tr in layout.afterpose_skeleton().rest_locals() {
        for f in tr
            .translation
            .to_array()
            .into_iter()
            .chain(tr.rotation.to_array())
            .chain(tr.scale.to_array())
        {
            state = fnv_bytes(state, &f.to_bits().to_le_bytes());
        }
    }
    state = fnv_bytes(state, &(layout.palette_len() as u64).to_le_bytes());
    for &bone in layout.palette_bones_u16() {
        state = fnv_bytes(state, &bone.to_le_bytes());
    }
    for inv in layout.inverse_bind() {
        for f in inv.to_cols_array() {
            state = fnv_bytes(state, &f.to_bits().to_le_bytes());
        }
    }
    if let Some(binding) = layout.clip_binding() {
        state = fnv_bytes(state, &[1]);
        state = fnv_bytes(state, &hash_clip_binding(binding.as_ref()).to_le_bytes());
    } else {
        state = fnv_bytes(state, &[0]);
    }
    state
}

fn hash_clip_binding(binding: ClipBindingRef<'_>) -> u64 {
    let mut state = FNV_OFFSET;
    match binding {
        ClipBindingRef::Identity { joint_count } => {
            state = fnv_bytes(state, &[0]);
            state = fnv_bytes(state, &(joint_count as u64).to_le_bytes());
        }
        ClipBindingRef::Mapped {
            target_joint_count,
            track_to_joint,
            missing_policy,
            coverage_mask,
        } => {
            state = fnv_bytes(state, &[1]);
            state = fnv_bytes(state, &(target_joint_count as u64).to_le_bytes());
            state = fnv_bytes(state, &[missing_policy as u8]);
            state = fnv_bytes(state, &(track_to_joint.len() as u64).to_le_bytes());
            for &j in track_to_joint {
                state = fnv_bytes(state, &j.to_le_bytes());
            }
            if let Some(mask) = coverage_mask {
                state = fnv_bytes(state, &[1]);
                for &word in mask {
                    state = fnv_bytes(state, &word.to_le_bytes());
                }
            } else {
                state = fnv_bytes(state, &[0]);
            }
        }
    }
    state
}

/// Builds a validated lossless `PCLIP` v0.1 [`SkeletalClipAsset`] from dense per-frame local
/// transforms (1..=16 frames, single segment), useful for procedural crowd clips and tests.
pub fn build_uncompressed_skeletal_clip(
    frames: &[Vec<nara_scene_data::spatial::Transform>],
    fps: u32,
    looping: bool,
) -> Result<SkeletalClipAsset, CrowdEvalError> {
    use prepose::format;

    let logical_frames = u32::try_from(frames.len()).unwrap_or(0);
    if !(1..=16).contains(&logical_frames) || fps == 0 {
        return Err(CrowdEvalError::InvalidClipInput);
    }
    let joint_count = frames[0].len();
    if joint_count == 0 || frames.iter().any(|f| f.len() != joint_count) {
        return Err(CrowdEvalError::InvalidClipInput);
    }

    let has_non_unit_scale = frames
        .iter()
        .any(|frame| frame.iter().any(|tr| tr.scale != Vec3::ONE));
    let all_uniform_scale = frames.iter().all(|frame| {
        frame
            .iter()
            .all(|tr| tr.scale.x == tr.scale.y && tr.scale.y == tr.scale.z)
    });
    let has_negative_scale = frames.iter().any(|frame| {
        frame
            .iter()
            .any(|tr| tr.scale.x * tr.scale.y * tr.scale.z < 0.0)
    });

    let full_mask = format::full_resident_mask(logical_frames as u8);
    let mut req_features = if looping {
        format::required_features::LOOP_WRAP
    } else {
        0
    };
    if has_non_unit_scale {
        req_features |= format::required_features::HAS_ANIMATED_SCALE;
    }
    let mut opt_flags = if !has_non_unit_scale {
        format::optional_flags::ALL_STORED_SCALES_UNIT | format::optional_flags::UNIFORM_SCALE_ONLY
    } else if all_uniform_scale {
        format::optional_flags::UNIFORM_SCALE_ONLY
    } else {
        0
    };
    if has_negative_scale {
        opt_flags |= format::optional_flags::HAS_NEGATIVE_SCALE;
    }

    let mut words: Vec<u32> = vec![0u32; format::FRONT_MATTER_WORDS];
    let mut sections = [(0u32, 0u32); format::SECTION_COUNT];

    let sec0_off = words.len() as u32;
    let cw = joint_count.div_ceil(16);
    let groups = joint_count.div_ceil(32);
    let animated_channels = if has_non_unit_scale { 3 } else { 2 };
    for _ch in 0..animated_channels {
        for w_idx in 0..cw {
            let mut w = 0u32;
            for j in 0..16 {
                if w_idx * 16 + j < joint_count {
                    w |= 2u32 << (2 * j);
                }
            }
            words.push(w);
        }
    }
    if !has_non_unit_scale {
        words.extend(std::iter::repeat_n(0u32, cw));
    }
    words.extend(std::iter::repeat_n(0u32, 3 * groups));
    for ch in 0..3 {
        for g in 0..groups {
            let animated = if ch < animated_channels {
                (g * 32) as u32
            } else {
                0
            };
            words.push(animated << 16);
        }
    }
    sections[0] = (sec0_off, words.len() as u32 - sec0_off);

    let sec2_off = words.len() as u32;
    let range_words = 2 * joint_count * 4
        + 2 * joint_count * 3
        + if has_non_unit_scale {
            2 * joint_count * 3
        } else {
            0
        };
    words.extend(std::iter::repeat_n(0u32, range_words));
    sections[2] = (sec2_off, range_words as u32);

    let sec3_off = words.len() as u32;
    words.extend(std::iter::repeat_n(0u32, format::SEGMENT_DESC_WORDS));
    sections[3] = (sec3_off, format::SEGMENT_DESC_WORDS as u32);

    let sec4_off = words.len() as u32;
    let fmt_off = words.len() as u32;
    let mut fmt_bytes = Vec::with_capacity(joint_count * animated_channels);
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_QUAT_F32, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, joint_count));
    if has_non_unit_scale {
        fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, joint_count));
    }
    for chunk in fmt_bytes.chunks(4) {
        let mut word = 0u32;
        for (i, &b) in chunk.iter().enumerate() {
            word |= u32::from(b) << (8 * i);
        }
        words.push(word);
    }

    let prefix_off = words.len() as u32;
    for g in 0..joint_count.div_ceil(8) {
        words.push((g * 8 * 128) as u32);
    }
    let rot_bits = joint_count * 128;
    for g in 0..joint_count.div_ceil(8) {
        words.push((rot_bits + g * 8 * 96) as u32);
    }
    if has_non_unit_scale {
        let rot_trans_bits = rot_bits + joint_count * 96;
        for g in 0..joint_count.div_ceil(8) {
            words.push((rot_trans_bits + g * 8 * 96) as u32);
        }
    }

    let anim_off = words.len() as u32;
    let bits_per_frame =
        (joint_count as u32) * (128 + 96 + if has_non_unit_scale { 96 } else { 0 });
    for frame in frames {
        for tr in frame {
            for c in tr.orientation().normalize().to_array() {
                words.push(c.to_bits());
            }
        }
        for tr in frame {
            for c in tr.translation.to_array() {
                words.push(c.to_bits());
            }
        }
        if has_non_unit_scale {
            for tr in frame {
                for c in tr.scale.to_array() {
                    words.push(c.to_bits());
                }
            }
        }
    }
    sections[4] = (sec4_off, words.len() as u32 - sec4_off);

    let s3 = sec3_off as usize;
    words[s3] = logical_frames;
    words[s3 + 1] = full_mask;
    words[s3 + 2] = bits_per_frame;
    words[s3 + 3] = fmt_off;
    words[s3 + 4] = 0;
    words[s3 + 5] = prefix_off;
    words[s3 + 6] = anim_off;
    words[s3 + 7] = bits_per_frame * full_mask.count_ones();

    while !words.len().is_multiple_of(4) {
        words.push(0);
    }
    let total_words = words.len() as u32;

    words[0] = format::MAGIC;
    words[1] = u32::from(format::VERSION_MAJOR) | (u32::from(format::VERSION_MINOR) << 16);
    words[2] = total_words;
    words[3] = req_features;
    words[4] = opt_flags;
    words[5] = joint_count as u32;
    words[6] = logical_frames;
    words[7] = fps;
    words[8] = 1;
    words[9] = 1;
    words[10] = u32::from(format::SEGMENT_SHIFT_16)
        | (u32::from(format::DefaultPoseSource::Identity as u8) << 8)
        | (u32::from(format::AdditiveMode::None as u8) << 16);
    words[11] = 0x1234_5678;
    words[12] = 0x9ABC_DEF0;
    words[13] = (joint_count as u32) | ((joint_count as u32) << 16);
    words[14] = if has_non_unit_scale {
        joint_count as u32
    } else {
        0
    };
    words[15] = 0;

    for (i, (off, len)) in sections.into_iter().enumerate() {
        words[format::COMMON_HEADER_WORDS + i * 2] = off;
        words[format::COMMON_HEADER_WORDS + i * 2 + 1] = len;
    }

    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let hash = format::compute_content_hash(&bytes);
    bytes[15 * 4..16 * 4].copy_from_slice(&hash.to_le_bytes());
    Ok(SkeletalClipAsset::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::model::{SkeletonAsset, SkeletonJoint};
    use nara_core::Quat;
    use prepose::{ClipBinding, MissingJointPolicy};

    fn build_chain_skeleton(joint_count: usize) -> Arc<CompiledSkinLayout> {
        let mut joints = Vec::with_capacity(joint_count);
        for i in 0..joint_count {
            let local = if i == 0 {
                Affine3A::IDENTITY
            } else {
                Affine3A::from_translation(Vec3::Y)
            };
            let world_bind = Affine3A::from_translation(Vec3::Y * i as f32);
            joints.push(SkeletonJoint {
                name: format!("joint_{i}"),
                parent: i.checked_sub(1).map(|p| p as u32),
                local_transform: local,
                inverse_bind: world_bind.inverse(),
            });
        }
        let skeleton = SkeletonAsset::new(joints).unwrap();
        Arc::new(CompiledSkinLayout::try_from_skeleton(&skeleton).unwrap())
    }

    fn pack_bytes_as_words(bytes: &[u8]) -> Vec<u32> {
        let mut words = Vec::with_capacity(bytes.len().div_ceil(4));
        for chunk in bytes.chunks(4) {
            let mut word = 0u32;
            for (i, &b) in chunk.iter().enumerate() {
                word |= u32::from(b) << (8 * i);
            }
            words.push(word);
        }
        words
    }

    fn build_test_pclip(
        frames: &[Vec<prepose::Transform>],
        fps: u32,
        looping: bool,
    ) -> Arc<SkeletalClipAsset> {
        use prepose::format;

        let logical_frames = frames.len() as u32;
        let joint_count = frames[0].len();
        let full_mask = format::full_resident_mask(logical_frames as u8);
        let req_features = if looping {
            format::required_features::LOOP_WRAP
        } else {
            0
        };

        let mut words: Vec<u32> = vec![0u32; format::FRONT_MATTER_WORDS];
        let mut sections = [(0u32, 0u32); format::SECTION_COUNT];

        let sec0_off = words.len() as u32;
        let cw = joint_count.div_ceil(16);
        let groups = joint_count.div_ceil(32);
        for _ch in 0..2 {
            for w_idx in 0..cw {
                let mut w = 0u32;
                for j in 0..16 {
                    if w_idx * 16 + j < joint_count {
                        w |= 2u32 << (2 * j);
                    }
                }
                words.push(w);
            }
        }
        words.extend(std::iter::repeat_n(0u32, cw));
        words.extend(std::iter::repeat_n(0u32, 3 * groups));
        for ch in 0..3 {
            for g in 0..groups {
                let animated = if ch < 2 { (g * 32) as u32 } else { 0 };
                words.push(animated << 16);
            }
        }
        sections[0] = (sec0_off, words.len() as u32 - sec0_off);

        let sec2_off = words.len() as u32;
        let range_words = 2 * joint_count * 4 + 2 * joint_count * 3;
        words.extend(std::iter::repeat_n(0u32, range_words));
        sections[2] = (sec2_off, range_words as u32);

        let sec3_off = words.len() as u32;
        words.extend(std::iter::repeat_n(0u32, format::SEGMENT_DESC_WORDS));
        sections[3] = (sec3_off, format::SEGMENT_DESC_WORDS as u32);

        let sec4_off = words.len() as u32;
        let fmt_off = words.len() as u32;
        let mut fmt_bytes = Vec::with_capacity(joint_count * 2);
        fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_QUAT_F32, joint_count));
        fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, joint_count));
        words.extend(pack_bytes_as_words(&fmt_bytes));

        let prefix_off = words.len() as u32;
        for g in 0..joint_count.div_ceil(8) {
            words.push((g * 8 * 128) as u32);
        }
        let rot_bits = joint_count * 128;
        for g in 0..joint_count.div_ceil(8) {
            words.push((rot_bits + g * 8 * 96) as u32);
        }

        let anim_off = words.len() as u32;
        let bits_per_frame = (joint_count as u32) * (128 + 96);
        for frame in frames {
            for tr in frame {
                for c in tr.rotation.normalize().to_array() {
                    words.push(c.to_bits());
                }
            }
            for tr in frame {
                for c in tr.translation.to_array() {
                    words.push(c.to_bits());
                }
            }
        }
        sections[4] = (sec4_off, words.len() as u32 - sec4_off);

        let s3 = sec3_off as usize;
        words[s3] = logical_frames;
        words[s3 + 1] = full_mask;
        words[s3 + 2] = bits_per_frame;
        words[s3 + 3] = fmt_off;
        words[s3 + 4] = 0;
        words[s3 + 5] = prefix_off;
        words[s3 + 6] = anim_off;
        words[s3 + 7] = bits_per_frame * full_mask.count_ones();

        while !words.len().is_multiple_of(4) {
            words.push(0);
        }
        let total_words = words.len() as u32;

        words[0] = format::MAGIC;
        words[1] = u32::from(format::VERSION_MAJOR) | (u32::from(format::VERSION_MINOR) << 16);
        words[2] = total_words;
        words[3] = req_features;
        words[4] = format::optional_flags::ALL_STORED_SCALES_UNIT;
        words[5] = joint_count as u32;
        words[6] = logical_frames;
        words[7] = fps;
        words[8] = 1;
        words[9] = 1;
        words[10] = u32::from(format::SEGMENT_SHIFT_16)
            | (u32::from(format::DefaultPoseSource::Identity as u8) << 8)
            | (u32::from(format::AdditiveMode::None as u8) << 16);
        words[11] = 0x1234_5678;
        words[12] = 0x9ABC_DEF0;
        words[13] = (joint_count as u32) | ((joint_count as u32) << 16);
        words[14] = 0;
        words[15] = 0;

        for (i, (off, len)) in sections.into_iter().enumerate() {
            words[format::COMMON_HEADER_WORDS + i * 2] = off;
            words[format::COMMON_HEADER_WORDS + i * 2 + 1] = len;
        }

        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        let hash = format::compute_content_hash(&bytes);
        bytes[15 * 4..16 * 4].copy_from_slice(&hash.to_le_bytes());
        Arc::new(SkeletalClipAsset::from_bytes(bytes).unwrap())
    }

    fn rest_chain_frames(joint_count: usize) -> Vec<Vec<prepose::Transform>> {
        let rest: Vec<prepose::Transform> = (0..joint_count)
            .map(|i| {
                prepose::Transform::new(
                    if i == 0 { Vec3::ZERO } else { Vec3::Y },
                    Quat::IDENTITY,
                    Vec3::ONE,
                )
            })
            .collect();
        let mut f1 = rest.clone();
        f1[0].rotation = Quat::from_rotation_z(0.5);
        f1[10].rotation = Quat::from_rotation_x(0.4);
        if joint_count > 18 {
            f1[18].translation = Vec3::new(9.0, 1.0, 0.0);
        }
        let mut f2 = rest.clone();
        f2[0].rotation = Quat::from_rotation_z(-0.35);
        f2[5].rotation = Quat::from_rotation_y(0.6);
        vec![rest, f1, f2]
    }

    #[test]
    fn lod_tiers_preserve_full_palette_length_and_stagger_and_dedup_cache() {
        let joint_count = 20;
        let layout = build_chain_skeleton(joint_count);
        let frames = rest_chain_frames(joint_count);
        let clip = build_test_pclip(&frames, 10, true);

        let policy = CrowdLodPolicy {
            lod1_distance: 20.0,
            lod2_distance: 50.0,
            lod1_active_bones: 16,
            lod1_stagger_divisor: 2,
            lod2_quantized_fps: 10.0,
            ..Default::default()
        };
        let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let clip_idx = eval.register_clip(clip).unwrap();
        assert_eq!(eval.fast_lane_active_joints().len(), 16);

        // Agent 0: LOD0 (near), Agent 1 & 2: LOD1 (mid), Agents 3..103: LOD2 (far, sharing frames).
        let mut agents = vec![
            CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: 0.1,
                world_position: Vec3::new(0.0, 0.0, 5.0),
                min_tier: None,
                agent_id: Some(0),
            },
            CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: 0.1,
                world_position: Vec3::new(0.0, 0.0, 30.0),
                min_tier: None,
                agent_id: Some(1),
            },
            CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: 0.1,
                world_position: Vec3::new(0.0, 0.0, 35.0),
                min_tier: None,
                agent_id: Some(2),
            },
        ];
        for i in 0..100 {
            agents.push(CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: (i % 3) as f64 * 0.1,
                world_position: Vec3::new(0.0, 0.0, 90.0),
                min_tier: None,
                agent_id: Some(3 + i as u64),
            });
        }

        let out0 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        assert_eq!(out0.joints_per_instance, joint_count as u32);
        assert_eq!(out0.tier_counts, [1, 2, 100]);
        assert_eq!(out0.shared_palette_count, 3);
        assert_eq!(out0.unique_palette_count, 3);
        assert_eq!(out0.matrices.len(), 6 * joint_count);
        assert_eq!(out0.instance_palette_slots.len(), 103);

        // LOD0 includes joint 18's animated offset (+9 X); LOD1 keeps joint 18 rigidly attached
        // to ancestor while STILL writing all 20 matrices!
        let lod0_slot = out0.instance_palette_slots[0] as usize;
        let lod1_slot = out0.instance_palette_slots[1] as usize;
        let lod0_j18 = out0.matrices[lod0_slot * joint_count + 18];
        let lod1_j18 = out0.matrices[lod1_slot * joint_count + 18];
        assert!(
            (lod0_j18.w_axis - lod1_j18.w_axis).length() > 5.0,
            "LOD0 must animate bone 18 while LOD1 holds it at rest relative to active parent"
        );
        assert!(lod1_j18.is_finite());

        // Advance time on tick 1: half of LOD1 agents reuse previous palette via stagger; LOD2
        // shared frames hit resident cache with 0 misses.
        agents[1].time_seconds = 0.2;
        agents[2].time_seconds = 0.2;
        let out1 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        assert_eq!(out1.staggered_reused_count, 1);
        assert_eq!(out1.cache_misses, 0);
        assert_eq!(out1.cache_hits, 100);
    }

    #[test]
    fn multi_view_precision_picks_highest_tier_across_views() {
        let layout = build_chain_skeleton(20);
        let clip = build_test_pclip(&rest_chain_frames(20), 10, true);
        let policy = CrowdLodPolicy {
            lod1_distance: 20.0,
            lod2_distance: 50.0,
            ..Default::default()
        };
        let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let clip_idx = eval.register_clip(clip).unwrap();
        let agent = CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: 0.1,
            world_position: Vec3::new(100.0, 0.0, 0.0),
            min_tier: None,
            agent_id: Some(0),
        };
        // Far from view 0 (100m -> LOD2), near view 1 (4m -> LOD0) => must evaluate at LOD0.
        let out = eval
            .evaluate(&[agent], &[Vec3::ZERO, Vec3::new(96.0, 0.0, 0.0)])
            .unwrap();
        assert_eq!(out.tier_counts, [1, 0, 0]);
    }

    #[test]
    fn shared_cache_key_distinguishes_all_six_dimensions() {
        let layout_a = build_chain_skeleton(20);
        let mut mapped_tracks: Vec<u16> = (0..20).collect();
        mapped_tracks.swap(1, 2);
        let layout_mapped = Arc::new(
            CompiledSkinLayout::try_from_skeleton(
                &SkeletonAsset::new(
                    (0usize..20)
                        .map(|i| SkeletonJoint {
                            name: format!("joint_{i}"),
                            parent: i.checked_sub(1).map(|p| p as u32),
                            local_transform: if i == 0 {
                                Affine3A::IDENTITY
                            } else {
                                Affine3A::from_translation(Vec3::Y)
                            },
                            inverse_bind: Affine3A::from_translation(Vec3::Y * i as f32).inverse(),
                        })
                        .collect(),
                )
                .unwrap(),
            )
            .unwrap()
            .with_clip_binding(ClipBinding::Mapped {
                target_joint_count: 20,
                track_to_joint: mapped_tracks.into_boxed_slice(),
                missing_policy: MissingJointPolicy::FillRest,
                coverage_mask: Box::from([]),
            })
            .unwrap(),
        );
        let clip_a = build_test_pclip(&rest_chain_frames(20), 10, true);
        let mut frames_b = rest_chain_frames(20);
        frames_b[1][0].rotation = Quat::from_rotation_y(0.9);
        let clip_b = build_test_pclip(&frames_b, 10, true);

        let base_policy = CrowdLodPolicy::default();
        let mut eval_a = SkinnedCrowdEvaluator::new(layout_a.clone(), base_policy).unwrap();
        let c_a = eval_a.register_clip(clip_a.clone()).unwrap();
        let c_b = eval_a.register_clip(clip_b).unwrap();
        let (k_base, _) = eval_a.shared_cache_key(c_a, 0.0).unwrap();
        let (k_frame, _) = eval_a.shared_cache_key(c_a, 0.1).unwrap();
        let (k_clip, _) = eval_a.shared_cache_key(c_b, 0.0).unwrap();

        let mut eval_mapped = SkinnedCrowdEvaluator::new(layout_mapped, base_policy).unwrap();
        let c_m = eval_mapped.register_clip(clip_a.clone()).unwrap();
        let (k_binding, _) = eval_mapped.shared_cache_key(c_m, 0.0).unwrap();

        let mut eval_active = SkinnedCrowdEvaluator::new(
            layout_a.clone(),
            CrowdLodPolicy {
                lod1_active_bones: 12,
                ..base_policy
            },
        )
        .unwrap();
        let c_act = eval_active.register_clip(clip_a.clone()).unwrap();
        let (k_active, _) = eval_active.shared_cache_key(c_act, 0.0).unwrap();

        let mut eval_scale = SkinnedCrowdEvaluator::new(
            layout_a,
            CrowdLodPolicy {
                scale_inheritance: ScaleInheritance::IgnoreParentScale,
                ..base_policy
            },
        )
        .unwrap();
        let c_sc = eval_scale.register_clip(clip_a).unwrap();
        let (k_scale, _) = eval_scale.shared_cache_key(c_sc, 0.0).unwrap();

        assert_ne!(k_base.quantized_frame, k_frame.quantized_frame);
        assert_ne!(k_base.clip_id, k_clip.clip_id);
        assert_ne!(k_base.clip_binding_id, k_binding.clip_binding_id);
        assert_ne!(k_base.active_set_id, k_active.active_set_id);
        assert_ne!(k_base.scale_inheritance, k_scale.scale_inheritance);
        assert_ne!(k_base, k_frame);
        assert_ne!(k_base, k_clip);
        assert_ne!(k_base, k_binding);
        assert_ne!(k_base, k_active);
        assert_ne!(k_base, k_scale);
    }

    #[test]
    fn parallel_evaluation_matches_sequential_bit_for_bit() {
        let layout = build_chain_skeleton(20);
        let clip = build_test_pclip(&rest_chain_frames(20), 15, true);
        let policy = CrowdLodPolicy {
            lod1_distance: 15.0,
            lod2_distance: 40.0,
            lod1_stagger_divisor: 1,
            lod2_quantized_fps: 15.0,
            ..Default::default()
        };
        let mut eval_par = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
        let mut eval_seq = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let c_par = eval_par.register_clip(clip.clone()).unwrap();
        let c_seq = eval_seq.register_clip(clip).unwrap();

        let agents: Vec<CrowdAgentAnimState> = (0..320)
            .map(|i| CrowdAgentAnimState {
                clip_index: c_par,
                time_seconds: (i as f64) * 0.0073,
                world_position: Vec3::new(0.0, 0.0, (i % 60) as f32),
                min_tier: None,
                agent_id: Some(i as u64),
            })
            .collect();
        let _ = c_seq;

        let out_par = eval_par.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        let out_seq = eval_seq
            .evaluate_sequential(&agents, &[Vec3::ZERO])
            .unwrap();
        assert_eq!(out_par.joints_per_instance, out_seq.joints_per_instance);
        assert_eq!(
            out_par.instance_palette_slots,
            out_seq.instance_palette_slots
        );
        assert_eq!(out_par.tier_counts, out_seq.tier_counts);
        assert_eq!(out_par.matrices.len(), out_seq.matrices.len());
        for (idx, (a, b)) in out_par
            .matrices
            .iter()
            .zip(out_seq.matrices.iter())
            .enumerate()
        {
            assert_eq!(
                a.to_cols_array().map(f32::to_bits),
                b.to_cols_array().map(f32::to_bits),
                "matrix mismatch at index {idx}"
            );
        }
    }

    #[test]
    fn shared_cache_key_and_evaluation_distinguish_quantized_fps() {
        let joint_count = 8;
        let layout = build_chain_skeleton(joint_count);
        // 5-frame clip at 20 fps (0.00, 0.05, 0.10, 0.15, 0.20s) with distinct poses at 0.05 vs 0.10s.
        let mut frames = Vec::new();
        for f in 0..5 {
            let mut frame: Vec<nara_scene_data::spatial::Transform> = (0..joint_count)
                .map(|i| nara_scene_data::spatial::Transform {
                    translation: if i == 0 { Vec3::ZERO } else { Vec3::Y },
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                })
                .collect();
            frame[0].translation = Vec3::new(f as f32 * 3.0, 0.0, 0.0);
            frame[1].rotation = Quat::from_rotation_z(f as f32 * 0.25);
            frames.push(frame);
        }
        let clip = Arc::new(build_uncompressed_skeletal_clip(&frames, 20, true).unwrap());
        let mut policy = CrowdLodPolicy {
            lod1_distance: 10.0,
            lod2_distance: 20.0,
            lod1_active_bones: joint_count,
            lod2_quantized_fps: 10.0,
            ..Default::default()
        };
        let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let clip_idx = eval.register_clip(clip).unwrap();

        let (key_10, t_10) = eval.shared_cache_key(clip_idx, 0.10).unwrap();
        assert_eq!(key_10.quantized_frame, 1);
        assert!((t_10 - 0.10).abs() < 1e-9);

        let agent_10 = CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: 0.10,
            world_position: Vec3::new(0.0, 0.0, 50.0),
            min_tier: None,
            agent_id: Some(1),
        };
        let out_10 = eval.evaluate(&[agent_10], &[Vec3::ZERO]).unwrap();
        assert_eq!(out_10.cache_misses, 1);
        assert_eq!(out_10.cache_hits, 0);
        // Frame 2 of 20fps clip (t=0.10s) translates root by +6.0 X.
        assert!((out_10.matrices[0].w_axis.x - 6.0).abs() < 1e-4);

        // Switch policy to 20fps and sample t=0.05s: quantized_frame is ALSO 1,
        // but quantized_fps_bits differs so it must NOT hit the stale 10fps pose!
        policy.lod2_quantized_fps = 20.0;
        eval.set_policy(policy).unwrap();
        let (key_20, t_20) = eval.shared_cache_key(clip_idx, 0.05).unwrap();
        assert_eq!(key_20.quantized_frame, 1);
        assert!((t_20 - 0.05).abs() < 1e-9);
        assert_ne!(key_10, key_20);

        let agent_20 = CrowdAgentAnimState {
            time_seconds: 0.05,
            ..agent_10
        };
        let out_20 = eval.evaluate(&[agent_20], &[Vec3::ZERO]).unwrap();
        assert_eq!(out_20.cache_misses, 1);
        assert_eq!(out_20.cache_hits, 0);
        // Frame 1 of 20fps clip (t=0.05s) translates root by +3.0 X (NOT +6.0!).
        assert!(
            (out_20.matrices[0].w_axis.x - 3.0).abs() < 1e-4,
            "expected t=0.05s root X=3.0, got {}",
            out_20.matrices[0].w_axis.x
        );
    }

    #[test]
    fn build_uncompressed_skeletal_clip_round_trips_non_unit_non_uniform_and_negative_scales() {
        use prepose::{format, types::LocalPose};

        let unit_frames = vec![
            vec![
                nara_scene_data::spatial::Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
                nara_scene_data::spatial::Transform::from_translation(Vec3::Y),
            ],
            vec![
                nara_scene_data::spatial::Transform::from_translation(Vec3::new(4.0, 5.0, 6.0)),
                nara_scene_data::spatial::Transform::from_translation(Vec3::Y * 2.0),
            ],
        ];
        let unit_clip = build_uncompressed_skeletal_clip(&unit_frames, 30, false).unwrap();
        let unit_view = prepose::ClipView::parse(unit_clip.as_bytes()).unwrap();
        assert_ne!(
            unit_view.header().optional_flags & format::optional_flags::ALL_STORED_SCALES_UNIT,
            0
        );
        assert_eq!(
            unit_view.header().required_features & format::required_features::HAS_ANIMATED_SCALE,
            0
        );

        let scaled_frames = vec![
            vec![
                nara_scene_data::spatial::Transform {
                    translation: Vec3::new(0.25, -0.5, 1.0),
                    rotation: Quat::from_rotation_y(0.3).normalize(),
                    scale: Vec3::splat(2.0),
                },
                nara_scene_data::spatial::Transform {
                    translation: Vec3::Y,
                    rotation: Quat::IDENTITY,
                    scale: Vec3::new(0.5, 2.5, 1.25),
                },
                nara_scene_data::spatial::Transform {
                    translation: Vec3::Y,
                    rotation: Quat::from_rotation_x(-0.4).normalize(),
                    scale: Vec3::new(-1.0, 1.5, 1.0),
                },
            ],
            vec![
                nara_scene_data::spatial::Transform {
                    translation: Vec3::new(1.0, 0.0, -2.0),
                    rotation: Quat::from_rotation_z(0.6).normalize(),
                    scale: Vec3::new(-2.0, 0.75, 1.5),
                },
                nara_scene_data::spatial::Transform {
                    translation: Vec3::Y * 1.5,
                    rotation: Quat::from_rotation_y(-0.2).normalize(),
                    scale: Vec3::ONE,
                },
                nara_scene_data::spatial::Transform {
                    translation: Vec3::Y,
                    rotation: Quat::IDENTITY,
                    scale: Vec3::new(3.0, -0.5, 2.0),
                },
            ],
        ];
        let scaled_clip =
            Arc::new(build_uncompressed_skeletal_clip(&scaled_frames, 10, false).unwrap());
        let view = prepose::ClipView::parse(scaled_clip.as_bytes()).unwrap();
        assert_eq!(
            view.header().optional_flags & format::optional_flags::ALL_STORED_SCALES_UNIT,
            0,
            "non-unit scale clip must NOT declare ALL_STORED_SCALES_UNIT"
        );
        assert_ne!(
            view.header().required_features & format::required_features::HAS_ANIMATED_SCALE,
            0
        );
        assert_ne!(
            view.header().optional_flags & format::optional_flags::HAS_NEGATIVE_SCALE,
            0
        );
        assert_eq!(
            view.header().optional_flags & format::optional_flags::UNIFORM_SCALE_ONLY,
            0
        );

        let binding = ClipBindingRef::Identity { joint_count: 3 };
        let mut pose = LocalPose::identity(3, true);
        for (frame_idx, expected_frame) in scaled_frames.iter().enumerate() {
            let t = frame_idx as f64 / 10.0;
            let sample_time = scaled_clip.sample_time(t).unwrap();
            view.sample_pose(sample_time, binding, None, &mut pose.as_mut())
                .unwrap();
            let pose_ref = pose.as_ref();
            for (j, expected) in expected_frame.iter().enumerate() {
                let sampled = pose_ref.transform(j);
                assert!(
                    (sampled.translation - expected.translation).length() < 1e-6,
                    "frame {frame_idx} joint {j} translation mismatch"
                );
                assert!(
                    (sampled.scale - expected.scale).length() < 1e-6,
                    "frame {frame_idx} joint {j} scale mismatch: got {:?}, expected {:?}",
                    sampled.scale,
                    expected.scale
                );
                assert!(
                    sampled
                        .rotation
                        .abs_diff_eq(expected.orientation().normalize(), 1e-5)
                        || sampled
                            .rotation
                            .abs_diff_eq(-expected.orientation().normalize(), 1e-5),
                    "frame {frame_idx} joint {j} rotation mismatch"
                );
            }
        }

        // Verify negative scale survives full SkinnedCrowdEvaluator FK and reflects determinant.
        let layout = build_chain_skeleton(3);
        let mut eval = SkinnedCrowdEvaluator::new(layout, CrowdLodPolicy::default()).unwrap();
        let clip_idx = eval.register_clip(scaled_clip).unwrap();
        let out = eval
            .evaluate(
                &[CrowdAgentAnimState {
                    clip_index: clip_idx,
                    time_seconds: 0.1,
                    world_position: Vec3::ZERO,
                    min_tier: Some(CrowdLodTier::Full),
                    agent_id: Some(1),
                }],
                &[Vec3::ZERO],
            )
            .unwrap();
        // Frame 1 joint 0 has scale (-2.0, 0.75, 1.5) -> determinant = -2.25.
        assert!(
            (out.matrices[0].determinant() - (-2.25)).abs() < 1e-4,
            "expected reflected determinant -2.25, got {}",
            out.matrices[0].determinant()
        );
    }

    #[test]
    fn lod1_stagger_invalidates_on_agent_swap_clip_change_and_policy_change() {
        let joint_count = 20;
        let layout = build_chain_skeleton(joint_count);

        let make_clip = |x_offset: f32| {
            let mut frames = Vec::new();
            for f in 0..3 {
                let mut frame: Vec<nara_scene_data::spatial::Transform> = (0..joint_count)
                    .map(|i| nara_scene_data::spatial::Transform {
                        translation: if i == 0 { Vec3::ZERO } else { Vec3::Y },
                        rotation: Quat::IDENTITY,
                        scale: Vec3::ONE,
                    })
                    .collect();
                frame[0].translation = Vec3::new(x_offset + f as f32, 0.0, 0.0);
                frames.push(frame);
            }
            Arc::new(build_uncompressed_skeletal_clip(&frames, 10, true).unwrap())
        };
        let clip_a = make_clip(0.0);
        let clip_b = make_clip(100.0);

        let mut policy = CrowdLodPolicy {
            lod1_distance: 10.0,
            lod2_distance: 80.0,
            lod1_active_bones: 16,
            lod1_stagger_divisor: 2,
            ..Default::default()
        };
        let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let c_a = eval.register_clip(clip_a).unwrap();
        let c_b = eval.register_clip(clip_b).unwrap();

        let agent_a = CrowdAgentAnimState {
            clip_index: c_a,
            time_seconds: 0.0,
            world_position: Vec3::new(0.0, 0.0, 30.0),
            min_tier: None,
            agent_id: Some(100),
        };
        let agent_b = CrowdAgentAnimState {
            clip_index: c_b,
            time_seconds: 0.0,
            world_position: Vec3::new(0.0, 0.0, 30.0),
            min_tier: None,
            agent_id: Some(201),
        };

        // Tick 0: cold evaluation of both LOD1 agents.
        let out0 = eval.evaluate(&[agent_a, agent_b], &[Vec3::ZERO]).unwrap();
        assert_eq!(out0.staggered_reused_count, 0);
        assert!((out0.matrices[0].w_axis.x - 0.0).abs() < 1e-4);
        assert!((out0.matrices[joint_count].w_axis.x - 100.0).abs() < 1e-4);

        // Tick 1: swap agents keeping total count == 2 -> neither may reuse the other's history!
        let out1 = eval.evaluate(&[agent_b, agent_a], &[Vec3::ZERO]).unwrap();
        assert_eq!(
            out1.staggered_reused_count, 0,
            "swapped agents must force immediate re-evaluation"
        );
        assert!((out1.matrices[0].w_axis.x - 100.0).abs() < 1e-4);
        assert!((out1.matrices[joint_count].w_axis.x - 0.0).abs() < 1e-4);

        // Tick 2: steady order advances time -> exactly one agent (100 vs 201 parity) staggers.
        let mut stable = [
            CrowdAgentAnimState {
                time_seconds: 0.1,
                ..agent_b
            },
            CrowdAgentAnimState {
                time_seconds: 0.1,
                ..agent_a
            },
        ];
        let out2 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
        assert_eq!(out2.staggered_reused_count, 1);

        // Tick 3: switch clips on both agents -> must force immediate re-evaluation (0 reused).
        stable[0].clip_index = c_a;
        stable[1].clip_index = c_b;
        let out3 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
        assert_eq!(
            out3.staggered_reused_count, 0,
            "changing clip_index must invalidate staggered history immediately"
        );
        assert!((out3.matrices[0].w_axis.x - 1.0).abs() < 1e-4);
        assert!((out3.matrices[joint_count].w_axis.x - 101.0).abs() < 1e-4);

        // Policy active-bone change invalidates staggered history.
        policy.lod1_active_bones = 12;
        eval.set_policy(policy).unwrap();
        let out4 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
        assert_eq!(out4.staggered_reused_count, 0);

        // Policy scale-inheritance change invalidates staggered history.
        policy.scale_inheritance = ScaleInheritance::IgnoreParentScale;
        eval.set_policy(policy).unwrap();
        let out5 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
        assert_eq!(out5.staggered_reused_count, 0);
    }

    #[test]
    fn non_looping_short_clip_reaches_exact_final_pose_at_duration() {
        let joint_count = 6;
        let layout = build_chain_skeleton(joint_count);
        let rest: Vec<nara_scene_data::spatial::Transform> = (0..joint_count)
            .map(|i| nara_scene_data::spatial::Transform {
                translation: if i == 0 { Vec3::ZERO } else { Vec3::Y },
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            })
            .collect();
        let mut final_frame = rest.clone();
        final_frame[0].translation = Vec3::new(7.5, 0.0, 0.0);
        // 2-frame non-looping 60fps clip: duration = 1/60s (~0.01667s) < 0.5 / 15fps (~0.0333s)!
        let short_clip =
            Arc::new(build_uncompressed_skeletal_clip(&[rest, final_frame], 60, false).unwrap());
        let duration = short_clip.duration_secs_f64();
        assert!(duration < 0.5 / 15.0);

        let policy = CrowdLodPolicy {
            lod1_distance: 10.0,
            lod2_distance: 20.0,
            lod1_active_bones: joint_count,
            lod2_quantized_fps: 15.0,
            ..Default::default()
        };
        let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let clip_idx = eval.register_clip(short_clip).unwrap();

        let (key_start, t_start) = eval.shared_cache_key(clip_idx, 0.0).unwrap();
        let (key_end, t_end) = eval.shared_cache_key(clip_idx, duration).unwrap();
        let (key_past, t_past) = eval.shared_cache_key(clip_idx, duration + 2.0).unwrap();
        assert_ne!(key_start, key_end);
        assert_eq!(key_end, key_past);
        assert_eq!(key_end.quantized_frame, NON_LOOPING_END_FRAME);
        assert_eq!(t_start, 0.0);
        assert_eq!(t_end, duration);
        assert_eq!(t_past, duration);

        let out = eval
            .evaluate(
                &[
                    CrowdAgentAnimState {
                        clip_index: clip_idx,
                        time_seconds: 0.0,
                        world_position: Vec3::new(0.0, 0.0, 50.0),
                        min_tier: None,
                        agent_id: Some(0),
                    },
                    CrowdAgentAnimState {
                        clip_index: clip_idx,
                        time_seconds: duration,
                        world_position: Vec3::new(0.0, 0.0, 50.0),
                        min_tier: None,
                        agent_id: Some(1),
                    },
                    CrowdAgentAnimState {
                        clip_index: clip_idx,
                        time_seconds: duration + 5.0,
                        world_position: Vec3::new(0.0, 0.0, 50.0),
                        min_tier: None,
                        agent_id: Some(2),
                    },
                ],
                &[Vec3::ZERO],
            )
            .unwrap();
        assert_eq!(out.shared_palette_count, 2);
        let s0 = out.instance_palette_slots[0] as usize;
        let s1 = out.instance_palette_slots[1] as usize;
        let s2 = out.instance_palette_slots[2] as usize;
        assert_ne!(s0, s1);
        assert_eq!(s1, s2);
        assert!((out.matrices[s0 * joint_count].w_axis.x - 0.0).abs() < 1e-4);
        assert!((out.matrices[s1 * joint_count].w_axis.x - 7.5).abs() < 1e-4);
    }

    #[test]
    fn shared_cache_strictly_enforces_max_entries_including_zero() {
        let joint_count = 12;
        let layout = build_chain_skeleton(joint_count);
        let clip = build_test_pclip(&rest_chain_frames(joint_count), 10, true);

        // Case 1: max_shared_cache_entries == 0 retains ZERO cross-frame entries while still
        // deduplicating within the current frame.
        let mut policy = CrowdLodPolicy {
            lod1_distance: 10.0,
            lod2_distance: 20.0,
            lod2_quantized_fps: 10.0,
            max_shared_cache_entries: 0,
            ..Default::default()
        };
        let mut eval = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
        let clip_idx = eval.register_clip(clip.clone()).unwrap();
        let agents: Vec<CrowdAgentAnimState> = (0..6)
            .map(|i| CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: (i % 3) as f64 * 0.1,
                world_position: Vec3::new(0.0, 0.0, 50.0),
                min_tier: None,
                agent_id: Some(i as u64),
            })
            .collect();
        let out0 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        assert_eq!(out0.shared_palette_count, 3);
        assert_eq!(out0.cache_misses, 3);
        assert_eq!(out0.cache_hits, 3);
        assert_eq!(eval.shared_cache_len(), 0);

        let out1 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        assert_eq!(out1.cache_misses, 3);
        assert_eq!(eval.shared_cache_len(), 0);

        // Case 2: max_shared_cache_entries == 2 with 3 unique LOD2 frames in one tick returns
        // all 3 palettes for the frame, then evicts down to 2 cross-frame!
        policy.max_shared_cache_entries = 2;
        eval.set_policy(policy).unwrap();
        let out2 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        assert_eq!(out2.shared_palette_count, 3);
        assert_eq!(out2.matrices.len(), 3 * joint_count);
        assert_eq!(eval.shared_cache_len(), 2);

        // Lowering max_shared_cache_entries via set_policy evicts immediately.
        policy.max_shared_cache_entries = 1;
        eval.set_policy(policy).unwrap();
        assert_eq!(eval.shared_cache_len(), 1);
    }

    #[test]
    fn evaluator_enforces_max_256_skin_joints() {
        let layout_256 = build_chain_skeleton(256);
        let eval_256 = SkinnedCrowdEvaluator::new(layout_256, CrowdLodPolicy::default());
        assert!(eval_256.is_ok(), "256 joints must be accepted");

        let layout_257 = build_chain_skeleton(257);
        let err_257 = SkinnedCrowdEvaluator::new(layout_257, CrowdLodPolicy::default());
        assert!(
            matches!(err_257, Err(CrowdEvalError::InvalidPaletteLength)),
            "257 joints must be rejected with InvalidPaletteLength"
        );
    }

    #[test]
    fn failed_evaluate_leaves_tick_and_stagger_history_unchanged() {
        let joint_count = 16;
        let layout = build_chain_skeleton(joint_count);
        let clip = build_test_pclip(&rest_chain_frames(joint_count), 10, true);
        let policy = CrowdLodPolicy {
            lod1_distance: 10.0,
            lod2_distance: 80.0,
            lod1_stagger_divisor: 2,
            ..Default::default()
        };
        let mut eval_err = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
        let mut eval_ref = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
        let c_err = eval_err.register_clip(clip.clone()).unwrap();
        let c_ref = eval_ref.register_clip(clip).unwrap();
        assert_eq!(c_err, c_ref);

        let tick0 = [
            CrowdAgentAnimState {
                clip_index: c_err,
                time_seconds: 0.0,
                world_position: Vec3::new(0.0, 0.0, 30.0),
                min_tier: None,
                agent_id: Some(0),
            },
            CrowdAgentAnimState {
                clip_index: c_err,
                time_seconds: 0.0,
                world_position: Vec3::new(0.0, 0.0, 35.0),
                min_tier: None,
                agent_id: Some(1),
            },
        ];
        let _ = eval_err.evaluate(&tick0, &[Vec3::ZERO]).unwrap();
        let _ = eval_ref.evaluate(&tick0, &[Vec3::ZERO]).unwrap();

        // Failed call 1 (same length, out-of-range clip on agent 1).
        let mut bad_same_len = tick0;
        bad_same_len[1].clip_index = 99;
        assert!(matches!(
            eval_err.evaluate(&bad_same_len, &[Vec3::ZERO]),
            Err(CrowdEvalError::ClipIndexOutOfRange {
                agent: 1,
                clip_index: 99,
                clip_count: 1
            })
        ));

        // Failed call 2 (different length, out-of-range clip on agent 3 -> must NOT wipe prev history!).
        let bad_diff_len = [
            tick0[0],
            tick0[1],
            tick0[0],
            CrowdAgentAnimState {
                clip_index: 42,
                ..tick0[1]
            },
        ];
        assert!(matches!(
            eval_err.evaluate(&bad_diff_len, &[Vec3::ZERO]),
            Err(CrowdEvalError::ClipIndexOutOfRange {
                agent: 3,
                clip_index: 42,
                clip_count: 1
            })
        ));

        // Corrected retry on tick 1 must match clean reference evaluator bit-for-bit!
        let tick1 = [
            CrowdAgentAnimState {
                time_seconds: 0.1,
                ..tick0[0]
            },
            CrowdAgentAnimState {
                time_seconds: 0.1,
                ..tick0[1]
            },
        ];
        let out_err = eval_err.evaluate(&tick1, &[Vec3::ZERO]).unwrap();
        let out_ref = eval_ref.evaluate(&tick1, &[Vec3::ZERO]).unwrap();
        assert_eq!(out_err.staggered_reused_count, 1);
        assert_eq!(out_err, out_ref);
    }
}
