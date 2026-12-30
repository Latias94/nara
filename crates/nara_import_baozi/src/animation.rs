use std::{collections::HashMap, collections::HashSet, time::Duration};

use baozi::Scene;
use baozi::formats::gltf::{animation_source_index, unique_animation_name};
use baozi::scene::{
    AnimationChannel, AnimationClip, AnimationExtrapolation, AnimationInterpolation,
    AnimationTarget, AnimationValues, EulerOrder, MeshInstanceId, NodeId,
};
use nara_animation::{
    Easing, KeyframeValue, MAX_PROPERTY_ANIMATION_KEYFRAMES, MAX_PROPERTY_ANIMATION_TRACKS,
    PropertyAnimationClip, PropertyAnimationClipError, PropertyKeyframe, PropertyMarker,
    PropertyPlaybackMode, PropertyTrack,
};
use nara_asset::{
    ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{ModelClipKind, ModelNode, ModelTypedClip, named_animation_product},
};
use nara_core::{EntityUuid, Quat, Vec3, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};
use nara_scene::spatial::{MorphWeights3d, Transform};
use prepose::{BulkTier, ValidationLimits as PreposeValidationLimits};
use prepose_baozi::{
    ClipDiagnostic, ClipDiagnosticKind, ClipExtractConfig, ExtractedClip, ExtractedSkeleton,
    PointerPolicy, ScalarChannelBinding, SkeletonConfig as PreposeSkeletonConfig,
    TransformDecomposePolicy as PreposeTransformPolicy, extract_clip as extract_prepose_clip,
    extract_clips as extract_prepose_clips, extract_skeleton as extract_prepose_skeleton,
};
use prepose_cook::{
    AssetDiagnostic, AssetDiagnosticKind, BonePrecisionPreset, CookConfig, CookDiagnostic,
    DatabaseBudget, DatabaseConfig, PrecisionOutcome, RawClip, RawKeyframeTrack, RawScalarTrack,
    build_database, cook as cook_skeletal_clip, diagnose_clip, plan_database_budget,
};

use crate::{
    BaoziImportSettings, ModelImportAnimation, ModelImportWarning, collect_baozi_diagnostics,
    geometry, gltf_diagnostics, preflight,
};

#[derive(Debug, thiserror::Error)]
enum AnimationError {
    #[error("animation target {0} has no Nara property binding")]
    UnsupportedTarget(&'static str),
    #[error("animation channel on node {node} still uses unbaked Euler rotation ({order:?})")]
    UnbakedEulerRotation { node: NodeId, order: EulerOrder },
    #[error("animation channel still uses unlowered Bezier interpolation")]
    UnloweredBezier,
    #[error("animation interpolation {0:?} is unsupported")]
    Interpolation(AnimationInterpolation),
    #[error("animation extrapolation {0:?} is unsupported outside the keyed range")]
    Extrapolation(AnimationExtrapolation),
    #[error("animation target node {0} does not belong to the imported model")]
    MissingNode(NodeId),
    #[error("animation target mesh instance {0} has no cooked model node")]
    MissingInstance(MeshInstanceId),
    #[error("animation channel samples do not match the target or key count")]
    InvalidSamples,
    #[error("animation keyframe rotation must be non-zero and finite")]
    InvalidRotation,
    #[error(
        "animation {field} keyframe {index} rounds to the same nanosecond as the previous keyframe"
    )]
    TimestampCollision { field: &'static str, index: usize },
}

/// Memory budget for planning a streaming `PDB0` pose database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoseDatabaseBudget {
    pub max_resident_bytes: usize,
}

/// Planned storage breakdown produced by `prepose_cook::plan_database_budget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoseDatabasePlan {
    pub directory_bytes: usize,
    pub resident_bytes: usize,
    pub cold_bytes: usize,
    pub chunk_count: usize,
}

/// Streaming residency tier assigned to a `PBCK` bulk chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoseDatabaseChunkTier {
    Medium,
    Cold,
}

/// One cooked `PBCK` bulk chunk belonging to a [`CookedPoseDatabase`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookedPoseDatabaseChunk {
    pub chunk_id: u32,
    pub tier: PoseDatabaseChunkTier,
    pub bytes: Vec<u8>,
}

/// Cooked `PDB0` streaming pose database, hot `PCLIP` anchors, `PBCK` bulk chunks, and diagnostics.
#[derive(Debug)]
pub struct CookedPoseDatabase {
    /// Primary `NpakEntryKind::PoseDatabase` (`PDB0`) product referencing all hot `PCLIP` products.
    pub database_product: ImportedProduct,
    /// Resident hot fallback `NpakEntryKind::SkeletalClip` (`PCLIP`) products in clip order.
    pub hot_clip_products: Vec<ImportedProduct>,
    /// Streamable `PBCK` bulk transform pages indexed by `chunk_id`.
    pub chunks: Vec<CookedPoseDatabaseChunk>,
    /// Budget plan when a [`PoseDatabaseBudget`] was supplied.
    pub plan: Option<PoseDatabasePlan>,
    pub hot_total_bytes: usize,
    pub cold_total_bytes: usize,
    pub full_standalone_bytes: usize,
    pub full_resident_max_ratio: f64,
    pub hot_fallback_max_mm: f64,
    pub warnings: Vec<ModelImportWarning>,
}

/// Cooks all animations in a glTF/GLB/VRM model into a `PDB0` (`NpakEntryKind::PoseDatabase`)
/// streaming database using `prepose-baozi` and `prepose-cook` (`plan_database_budget` +
/// `build_database`).
///
/// The decoded scene is conditioned once into `SceneSpace::WGPU` (`-Z` forward) by
/// `geometry::prepare` and passed directly to `prepose-baozi` without re-conditioning.
pub fn cook_pose_database(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    budget: Option<PoseDatabaseBudget>,
) -> Result<CookedPoseDatabase, ImportError> {
    let settings = BaoziImportSettings::read(ctx)?;
    let (outcome, preflight) = preflight::inspect(bytes, ctx, &settings)?;
    preflight.check(&settings.compatibility)?;
    let report = outcome.report;
    let format = report.format.id;
    let mut warnings = Vec::new();
    let vrm_lenient = outcome.vrm_lenient_fallback.is_some();
    if let Some(strict_error) = outcome.vrm_lenient_fallback {
        warnings.push(ModelImportWarning::VrmLenientFallback { strict_error });
    }
    collect_baozi_diagnostics(report.diagnostics, &mut warnings);
    if format == "gltf" {
        gltf_diagnostics::record_ignored_tangents(bytes, &report.scene, &mut warnings);
    }
    let prepared = geometry::prepare(report.scene, format, &mut warnings)?;
    cook_pose_database_from_scene(&prepared.scene, ctx, budget, vrm_lenient, warnings)
}

pub(crate) fn cook_pose_database_from_scene(
    scene: &Scene,
    ctx: &ImportContext<'_>,
    budget: Option<PoseDatabaseBudget>,
    lenient: bool,
    mut warnings: Vec<ModelImportWarning>,
) -> Result<CookedPoseDatabase, ImportError> {
    if scene.animations.is_empty() {
        return Err(ImportError::adapter(
            "pose database cooking requires at least one animation clip",
        ));
    }
    debug_assert_eq!(scene.space, baozi::SceneSpace::WGPU);
    let pb_skeleton = extract_prepose_skeleton(scene, &prepose_skeleton_config(lenient))
        .map_err(ImportError::adapter)?;
    for lossy in &pb_skeleton.lossy_transforms {
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index: 0,
            clip_name: None,
            code: "nara.model.skeletal_lossy_transform",
            message: format!(
                "skeletal joint {} ({:?}) required lossy TRS decomposition (max error {:.4e})",
                lossy.joint, lossy.name, lossy.max_matrix_error
            ),
        });
    }
    let clip_cfg = skeletal_clip_extract_config();
    let mut extracted_clips =
        extract_prepose_clips(scene, &pb_skeleton, &clip_cfg).map_err(ImportError::adapter)?;
    let morph_layout = CanonicalMorphLayout::from_scene(scene)?;
    for clip in &mut extracted_clips {
        morph_layout.remap_clip(clip)?;
        normalize_raw_clip_sampling(&mut clip.raw)?;
    }
    let cook_cfg = build_skeletal_cook_config(scene, &pb_skeleton);

    for clip in &extracted_clips {
        let diag_report = diagnose_clip(&pb_skeleton.raw, &clip.raw);
        push_asset_diagnostics(
            clip.clip_index,
            clip.name.as_deref(),
            &diag_report.diagnostics,
            &mut warnings,
        );
        push_clip_diagnostics(clip.name.as_deref(), &clip.diagnostics, &mut warnings);
    }

    let entries: Vec<_> = extracted_clips
        .iter()
        .map(|clip| (&pb_skeleton.raw, &clip.raw, &cook_cfg))
        .collect();

    let (db_config, plan) = if let Some(budget) = budget {
        let planned = plan_database_budget(
            &entries,
            &DatabaseBudget {
                max_resident_bytes: budget.max_resident_bytes,
            },
        )
        .map_err(ImportError::adapter)?;
        let summary = PoseDatabasePlan {
            directory_bytes: planned.directory_bytes,
            resident_bytes: planned.resident_bytes,
            cold_bytes: planned.cold_bytes,
            chunk_count: planned.chunk_count,
        };
        (planned.config, Some(summary))
    } else {
        (DatabaseConfig::default(), None)
    };

    let report = build_database(&entries, &db_config).map_err(ImportError::adapter)?;
    for (clip_index, diags) in report.diagnostics.iter().enumerate() {
        let clip_name = extracted_clips
            .get(clip_index)
            .and_then(|c| c.name.as_deref());
        push_cook_diagnostics(
            clip_index,
            clip_name,
            diags,
            cook_cfg.rebase_extreme_translations,
            &mut warnings,
        );
    }

    let mut hot_clip_products = Vec::with_capacity(report.hot_clips.len());
    let mut hot_deps = Vec::with_capacity(report.hot_clips.len());
    for (idx, hot_bytes) in report.hot_clips.into_iter().enumerate() {
        let hot_ref = ctx.named_subproduct(&format!("pose_database:hot:{idx}"))?;
        hot_deps.push(hot_ref);
        hot_clip_products.push(ImportedProduct::new(
            hot_ref,
            NpakEntryKind::SkeletalClip,
            hot_bytes,
            Vec::new(),
        ));
    }

    let db_ref = ctx.named_subproduct("pose_database:default")?;
    let database_product = ImportedProduct::new(
        db_ref,
        NpakEntryKind::PoseDatabase,
        report.database_header,
        hot_deps,
    );

    let chunks = report
        .chunks
        .into_iter()
        .map(|chunk| CookedPoseDatabaseChunk {
            chunk_id: chunk.chunk_id,
            tier: match chunk.tier {
                BulkTier::Medium => PoseDatabaseChunkTier::Medium,
                BulkTier::Cold => PoseDatabaseChunkTier::Cold,
            },
            bytes: chunk.bytes,
        })
        .collect();

    Ok(CookedPoseDatabase {
        database_product,
        hot_clip_products,
        chunks,
        plan,
        hot_total_bytes: report.hot_total_bytes,
        cold_total_bytes: report.cold_total_bytes,
        full_standalone_bytes: report.full_standalone_bytes,
        full_resident_max_ratio: report.full_resident_max_ratio,
        hot_fallback_max_mm: report.hot_fallback_max_mm,
        warnings,
    })
}

pub(super) struct Targets<'a> {
    pub nodes: &'a [ModelNode],
    pub node_to_model: &'a [u32],
    pub instance_nodes: &'a [usize],
}
pub(super) fn encode(
    scene: &Scene,
    ctx: &ImportContext<'_>,
    targets: Targets<'_>,
    mut bounds: Option<crate::bounds::ModelBounds<'_>>,
    lenient: bool,
    products: &mut Vec<ImportedProduct>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<(Vec<ModelImportAnimation>, Vec<ModelTypedClip>), ImportError> {
    let Targets {
        nodes,
        node_to_model,
        instance_nodes,
    } = targets;
    let mut name_counts = HashMap::new();
    for name in scene
        .animations
        .iter()
        .filter_map(|clip| clip.name.as_deref())
    {
        *name_counts.entry(name).or_insert(0_usize) += 1;
    }

    let emit_skeletal =
        !scene.animations.is_empty() && (!scene.skins.is_empty() || scene.vrm.is_some());
    let skeletal_context = if emit_skeletal {
        debug_assert_eq!(scene.space, baozi::SceneSpace::WGPU);
        let pb_skeleton = extract_prepose_skeleton(scene, &prepose_skeleton_config(lenient))
            .map_err(ImportError::adapter)?;
        for lossy in &pb_skeleton.lossy_transforms {
            warnings.push(ModelImportWarning::AnimationDiagnostic {
                clip_index: 0,
                clip_name: None,
                code: "nara.model.skeletal_lossy_transform",
                message: format!(
                    "skeletal joint {} ({:?}) required lossy TRS decomposition (max error {:.4e})",
                    lossy.joint, lossy.name, lossy.max_matrix_error
                ),
            });
        }
        let cook_cfg = build_skeletal_cook_config(scene, &pb_skeleton);
        let clip_cfg = skeletal_clip_extract_config();
        let morph_layout = CanonicalMorphLayout::from_scene(scene)?;
        Some((pb_skeleton, cook_cfg, clip_cfg, morph_layout))
    } else {
        None
    };

    let mut animations = Vec::with_capacity(scene.animations.len());
    let mut typed_clips = Vec::new();
    for (id, clip) in scene.animations_iter() {
        let animation = encode_clip(clip, nodes, node_to_model, instance_nodes)?;
        let source_index = animation_source_index(scene, id);
        let name = if source_index.is_some() {
            unique_animation_name(scene, id)
        } else {
            clip.name
                .as_deref()
                .filter(|name| name_counts.get(name) == Some(&1))
        };
        let reference = match name.and_then(|name| named_animation_product(ctx.source_id(), name)) {
            Some(reference) => reference,
            None => {
                let key = source_index.map_or_else(
                    || format!("animation:index:{}", id.index()),
                    |index| format!("animation:gltf:{index}"),
                );
                ctx.named_subproduct(&key)?
            }
        };
        products.push(ImportedProduct::new(
            reference,
            NpakEntryKind::PropertyAnimation,
            animation.encode_cooked().map_err(ImportError::adapter)?,
            Vec::new(),
        ));

        let mut report_entry = if let Some(bounds) = &mut bounds {
            bounds.sample(
                nodes,
                &animation,
                clip.name.clone(),
                reference,
                clip.duration as f32,
            )?
        } else {
            ModelImportAnimation {
                name: None,
                clip: reference,
                skeletal_clip: None,
                duration_secs: clip.duration as f32,
                sampled_bounds: None,
                bounds_drift_ratio: None,
                root_motion_displacement: None,
            }
        };
        if let Some((pb_skeleton, cook_cfg, clip_cfg, morph_layout)) = &skeletal_context {
            let mut extracted = extract_prepose_clip(scene, pb_skeleton, id.index(), clip_cfg)
                .map_err(ImportError::adapter)?;
            morph_layout.remap_clip(&mut extracted)?;
            normalize_raw_clip_sampling(&mut extracted.raw)?;
            let diag_report = diagnose_clip(&pb_skeleton.raw, &extracted.raw);
            push_asset_diagnostics(
                id.index(),
                clip.name.as_deref(),
                &diag_report.diagnostics,
                warnings,
            );
            push_clip_diagnostics(clip.name.as_deref(), &extracted.diagnostics, warnings);

            let cook_report = cook_skeletal_clip(&pb_skeleton.raw, &extracted.raw, cook_cfg)
                .map_err(ImportError::adapter)?;
            if cook_report.precision_outcome != PrecisionOutcome::Certified {
                warnings.push(ModelImportWarning::AnimationDiagnostic {
                    clip_index: id.index(),
                    clip_name: clip.name.clone(),
                    code: "nara.model.skeletal_clip_precision_exceeded",
                    message: format!(
                        "skeletal clip {:?} exceeded quantization budget (max {:.3} mm, p99 {:.3} mm, ratio {:.2}x)",
                        clip.name,
                        cook_report.max_bone_error_mm(),
                        cook_report.p99_bone_error_mm(),
                        cook_report.max_normalized_error_ratio,
                    ),
                });
            }
            push_cook_diagnostics(
                id.index(),
                clip.name.as_deref(),
                &cook_report.diagnostics,
                cook_cfg.rebase_extreme_translations,
                warnings,
            );

            let skeletal_key = match name {
                Some(unique) => format!("skeletal_clip:name:{unique}"),
                None => source_index.map_or_else(
                    || format!("skeletal_clip:index:{}", id.index()),
                    |index| format!("skeletal_clip:gltf:{index}"),
                ),
            };
            let skeletal_ref = ctx.named_subproduct(&skeletal_key)?;
            products.push(ImportedProduct::new(
                skeletal_ref,
                NpakEntryKind::SkeletalClip,
                cook_report.bytes,
                Vec::new(),
            ));
            typed_clips.push(ModelTypedClip {
                product: skeletal_ref,
                kind: ModelClipKind::SkeletalClip,
            });
            report_entry.skeletal_clip = Some(skeletal_ref);
        }

        animations.push(report_entry);
    }

    Ok((animations, typed_clips))
}

fn prepose_skeleton_config(lenient: bool) -> PreposeSkeletonConfig {
    let mut cfg = PreposeSkeletonConfig::default();
    if lenient {
        cfg.transform_policy = PreposeTransformPolicy::Lossy {
            max_reconstruction_error: Some(1e-3),
        };
    }
    cfg
}

/// Deterministic per-model morph scalar slot table in `(instance_index, target_index)` order so
/// every `PCLIP` and `PDB0` clip in a model assigns identical Section `[6]` curve indices across
/// multi-mesh morph instances regardless of per-clip channel ordering or omitted channels.
struct CanonicalMorphLayout {
    slot_of: HashMap<(MeshInstanceId, u32), usize>,
    rest_weights: Vec<f32>,
}

impl CanonicalMorphLayout {
    fn from_scene(scene: &Scene) -> Result<Self, ImportError> {
        let mut slot_of = HashMap::new();
        let mut rest_weights = Vec::new();
        for (instance_idx, instance) in scene.mesh_instances.iter().enumerate() {
            let instance_id =
                MeshInstanceId::new(u32::try_from(instance_idx).map_err(ImportError::adapter)?);
            let mesh = &scene[instance.mesh];
            let target_count = mesh
                .morph_targets
                .len()
                .max(mesh.default_morph_weights.len())
                .max(instance.morph_weights.as_ref().map_or(0, Vec::len));
            for target in 0..target_count {
                let target_index = u32::try_from(target).map_err(ImportError::adapter)?;
                let slot = rest_weights.len();
                let rest = instance
                    .morph_weights
                    .as_deref()
                    .and_then(|weights| weights.get(target).copied())
                    .or_else(|| mesh.default_morph_weights.get(target).copied())
                    .unwrap_or(0.0);
                slot_of.insert((instance_id, target_index), slot);
                rest_weights.push(rest);
            }
        }
        let max_scalars = usize::from(PreposeValidationLimits::default().max_scalars);
        if rest_weights.len() > max_scalars {
            return Err(ImportError::adapter(format!(
                "model morph target count {} exceeds PCLIP scalar track limit {max_scalars}",
                rest_weights.len()
            )));
        }
        Ok(Self {
            slot_of,
            rest_weights,
        })
    }

    fn remap_clip(&self, clip: &mut ExtractedClip) -> Result<(), ImportError> {
        if self.rest_weights.is_empty() && clip.scalar_bindings.is_empty() {
            return Ok(());
        }
        if clip.raw.scalars.len() != clip.scalar_bindings.len() {
            return Err(ImportError::adapter(
                "extracted clip scalar track count does not match scalar_bindings length",
            ));
        }
        let mut remapped: Vec<Option<RawScalarTrack>> = vec![None; self.rest_weights.len()];
        let extracted_scalars = std::mem::take(&mut clip.raw.scalars);
        let extracted_bindings = std::mem::take(&mut clip.scalar_bindings);
        for (binding, track) in extracted_bindings.into_iter().zip(extracted_scalars) {
            let ScalarChannelBinding::MorphWeight {
                instance,
                target_index,
            } = binding;
            let &slot = self.slot_of.get(&(instance, target_index)).ok_or_else(|| {
                ImportError::adapter(format!(
                    "morph scalar binding ({instance}, target {target_index}) missing from canonical model morph layout"
                ))
            })?;
            if remapped[slot].replace(track).is_some() {
                return Err(ImportError::adapter(format!(
                    "duplicate morph scalar binding for ({instance}, target {target_index})"
                )));
            }
        }
        clip.raw.scalars = remapped
            .into_iter()
            .zip(&self.rest_weights)
            .map(|(track, &rest)| {
                track.unwrap_or(RawScalarTrack {
                    values: RawKeyframeTrack::Uniform(vec![rest]),
                    error_tolerance: None,
                    per_interval_step: None,
                })
            })
            .collect();
        Ok(())
    }
}

const GRID_SNAP_TOLERANCE_SEC: f64 = 1e-5;

/// Normalizes a `RawClip`'s rational sample rate, snaps `f32`-widened timestamps within `1e-5` s
/// onto exact uniform-grid instants, and ensures the final grid frame covers `>= max_sparse_time`
/// so `prepose-cook`'s uniform resampler never truncates `STEP` final keys or collapses short clips.
fn normalize_raw_clip_sampling(raw: &mut RawClip) -> Result<(), ImportError> {
    let max_sparse = max_sparse_timestamp(raw);
    let max_time = max_sparse.max(raw.duration_sec.unwrap_or(0.0));
    if max_time <= 0.0 {
        return Ok(());
    }

    let (num, den) = choose_sample_rate(max_time, raw.sample_rate_num, raw.sample_rate_den);
    validate_grid(max_time, num, den)?;
    raw.sample_rate_num = num;
    raw.sample_rate_den = den;

    snap_clip_sparse_timestamps(raw, num, den);

    let snapped_max_sparse = max_sparse_timestamp(raw);
    let rate = f64::from(num) / f64::from(den);
    if let Some(duration) = &mut raw.duration_sec {
        let k = (*duration * rate).round();
        let grid_t = exact_frame_time(k, num, den);
        if (*duration - grid_t).abs() <= GRID_SNAP_TOLERANCE_SEC {
            *duration = grid_t;
        }
    }

    if snapped_max_sparse > 0.0 {
        let effective_duration = raw.duration_sec.unwrap_or(0.0).max(snapped_max_sparse);
        let rounded_last = validate_grid(effective_duration, num, den)?.round() as usize;
        if rounded_last == 0 || exact_frame_time(rounded_last as f64, num, den) < snapped_max_sparse
        {
            let mut last = validate_grid(snapped_max_sparse, num, den)?.ceil().max(1.) as usize;
            if exact_frame_time(last as f64, num, den) < snapped_max_sparse {
                last = last
                    .checked_add(1)
                    .ok_or_else(|| ImportError::adapter("animation frame overflow"))?;
            }
            if last >= PreposeValidationLimits::default().max_frames as usize
                || exact_frame_time(last as f64, num, den) < snapped_max_sparse
            {
                return Err(ImportError::adapter("sparse animation exceeds frame limit"));
            }
            raw.duration_sec = Some(exact_frame_time(last as f64, num, den));
        }
    }
    Ok(())
}
fn validate_grid(time: f64, num: u32, den: u32) -> Result<f64, ImportError> {
    let frames = time * (f64::from(num) / f64::from(den));
    let last = f64::from(
        PreposeValidationLimits::default()
            .max_frames
            .saturating_sub(1),
    );
    if !frames.is_finite() || frames < 0. || frames > last {
        return Err(ImportError::adapter("sparse animation exceeds frame limit"));
    }
    Ok(frames)
}
#[test]
fn extreme_sparse_time_rejected_before_integer_conversion() {
    for t in [usize::MAX as f64, f64::MAX, f64::INFINITY] {
        assert!(validate_grid(t, 30, 1).is_err());
    }
}

/// Computes the exact IEEE-754 frame instant matching `prepose-cook::preprocess::frame_time`.
fn exact_frame_time(frame: f64, num: u32, den: u32) -> f64 {
    (frame * f64::from(den)) / f64::from(num)
}

fn choose_sample_rate(max_time: f64, default_num: u32, default_den: u32) -> (u32, u32) {
    let max_last = f64::from(
        PreposeValidationLimits::default()
            .max_frames
            .saturating_sub(1),
    );
    let default_rate = f64::from(default_num) / f64::from(default_den);
    if max_time >= 1.0 / default_rate {
        if aligns_to_grid(max_time, default_num, default_den) {
            return (default_num, default_den);
        }
        for &(num, den) in &[(60_u32, 1_u32), (120_u32, 1_u32)] {
            let rate = f64::from(num) / f64::from(den);
            if max_time * rate <= max_last && aligns_to_grid(max_time, num, den) {
                return (num, den);
            }
        }
        return (default_num, default_den);
    }

    // Short clip (`0 < max_time < 1 / default_rate`): prefer a standard rate if it aligns
    // cleanly with at least 2 frames; otherwise derive an exact rational rate so frame 1 lands
    // directly on `max_time`.
    for &(num, den) in &[(30_u32, 1_u32), (60_u32, 1_u32), (120_u32, 1_u32)] {
        let rate = f64::from(num) / f64::from(den);
        if (max_time * rate).round() >= 1.0 && aligns_to_grid(max_time, num, den) {
            return (num, den);
        }
    }

    let us = (max_time * 1_000_000.0).round();
    if us >= 1.0 && us <= f64::from(u32::MAX) {
        let den_u64 = us as u64;
        let g = gcd_u64(1_000_000, den_u64);
        let num = (1_000_000 / g) as u32;
        let den = (den_u64 / g) as u32;
        if num > 0 && den > 0 {
            return (num, den);
        }
    }

    let num = (1.0 / max_time).ceil().clamp(30.0, 1_000_000.0) as u32;
    (num, 1)
}

fn aligns_to_grid(time: f64, num: u32, den: u32) -> bool {
    let rate = f64::from(num) / f64::from(den);
    let k = (time * rate).round();
    (time - exact_frame_time(k, num, den)).abs() <= GRID_SNAP_TOLERANCE_SEC
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn max_sparse_timestamp(raw: &RawClip) -> f64 {
    fn track_max<T>(track: &RawKeyframeTrack<T>) -> f64 {
        match track {
            RawKeyframeTrack::Sparse { times_sec, .. } => times_sec.last().copied().unwrap_or(0.0),
            RawKeyframeTrack::Uniform(_) => 0.0,
        }
    }
    let mut max_t = 0.0_f64;
    for joint in &raw.joints {
        if let Some(t) = &joint.rotation {
            max_t = max_t.max(track_max(t));
        }
        if let Some(t) = &joint.translation {
            max_t = max_t.max(track_max(t));
        }
        if let Some(t) = &joint.scale {
            max_t = max_t.max(track_max(t));
        }
    }
    if let Some(root) = &raw.root_motion {
        max_t = max_t.max(track_max(&root.translations));
        max_t = max_t.max(track_max(&root.rotations));
    }
    for scalar in &raw.scalars {
        max_t = max_t.max(track_max(&scalar.values));
    }
    max_t
}

fn snap_clip_sparse_timestamps(raw: &mut RawClip, num: u32, den: u32) {
    fn snap_track<T>(track: &mut RawKeyframeTrack<T>, num: u32, den: u32) {
        if let RawKeyframeTrack::Sparse { times_sec, .. } = track {
            let rate = f64::from(num) / f64::from(den);
            let len = times_sec.len();
            for i in 0..len {
                let t = times_sec[i];
                let grid_t = exact_frame_time((t * rate).round(), num, den);
                if (t - grid_t).abs() <= GRID_SNAP_TOLERANCE_SEC {
                    let after_prev = i == 0 || grid_t > times_sec[i - 1];
                    let before_next = i + 1 == len || grid_t < times_sec[i + 1];
                    if after_prev && before_next {
                        times_sec[i] = grid_t;
                    }
                }
            }
        }
    }
    for joint in &mut raw.joints {
        if let Some(t) = &mut joint.rotation {
            snap_track(t, num, den);
        }
        if let Some(t) = &mut joint.translation {
            snap_track(t, num, den);
        }
        if let Some(t) = &mut joint.scale {
            snap_track(t, num, den);
        }
    }
    if let Some(root) = &mut raw.root_motion {
        snap_track(&mut root.translations, num, den);
        snap_track(&mut root.rotations, num, den);
    }
    for scalar in &mut raw.scalars {
        snap_track(&mut scalar.values, num, den);
    }
}

fn skeletal_clip_extract_config() -> ClipExtractConfig {
    ClipExtractConfig {
        // Non-skeletal KHR_animation_pointer channels are handled outside PCLIP.
        pointer_policy: PointerPolicy::Ignore,
        ..ClipExtractConfig::default()
    }
}

fn build_skeletal_cook_config(scene: &Scene, skeleton: &ExtractedSkeleton) -> CookConfig {
    let mut cook_cfg = CookConfig::default();
    let mut assigned = HashSet::new();
    for bone_name in ["hips", "leftFoot", "rightFoot", "leftToes", "rightToes"] {
        if let Some(joint) = skeleton.humanoid_joint(scene, bone_name)
            && assigned.insert(joint)
        {
            cook_cfg
                .per_bone_precision
                .push((joint, BonePrecisionPreset::PrecisionContact));
        }
    }
    if let Some(spring_bone) = scene.vrm.as_ref().and_then(|v| v.spring_bone.as_ref()) {
        for chain in &spring_bone.springs {
            for joint in &chain.joints {
                if let Some(joint_idx) = skeleton.joint_of(joint.node)
                    && assigned.insert(joint_idx)
                {
                    cook_cfg
                        .per_bone_precision
                        .push((joint_idx, BonePrecisionPreset::Cosmetic));
                }
            }
        }
    }
    cook_cfg
}

fn push_asset_diagnostics(
    clip_index: usize,
    clip_name: Option<&str>,
    diagnostics: &[AssetDiagnostic],
    warnings: &mut Vec<ModelImportWarning>,
) {
    for diag in diagnostics {
        let (code, detail) = match diag.kind {
            AssetDiagnosticKind::HemisphereFlip => (
                "nara.model.skeletal_hemisphere_flip",
                format!(
                    "quaternion hemisphere flip on joint {:?} key {:?}",
                    diag.joint, diag.key
                ),
            ),
            AssetDiagnosticKind::NegativeScale => (
                "nara.model.skeletal_negative_scale",
                format!(
                    "negative scale on joint {:?} key {:?}",
                    diag.joint, diag.key
                ),
            ),
            AssetDiagnosticKind::DegenerateBone => (
                "nara.model.skeletal_degenerate_bone",
                format!("degenerate bone at joint {:?}", diag.joint),
            ),
            AssetDiagnosticKind::StaticTail { frames } => (
                "nara.model.skeletal_static_tail",
                format!("static tail of {frames} redundant trailing frames"),
            ),
            AssetDiagnosticKind::RootVelocitySpike { speed, median } => (
                "nara.model.skeletal_root_velocity_spike",
                format!(
                    "root velocity spike at key {:?} ({speed:.3} m/s vs median {median:.3} m/s)",
                    diag.key
                ),
            ),
            AssetDiagnosticKind::NonUnitQuaternion => (
                "nara.model.skeletal_non_unit_quaternion",
                format!(
                    "non-unit quaternion on joint {:?} key {:?}",
                    diag.joint, diag.key
                ),
            ),
            other => (
                "nara.model.skeletal_asset_diagnostic",
                format!("skeletal clip diagnostic {other:?}"),
            ),
        };
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index,
            clip_name: clip_name.map(str::to_owned),
            code,
            message: detail,
        });
    }
}

fn push_clip_diagnostics(
    clip_name: Option<&str>,
    diagnostics: &[ClipDiagnostic],
    warnings: &mut Vec<ModelImportWarning>,
) {
    for diag in diagnostics {
        let (code, message) = match &diag.kind {
            ClipDiagnosticKind::ClockCollisionsCollapsed { channel, removed } => (
                "nara.model.skeletal_clock_collisions_collapsed",
                format!("channel {channel} collapsed {removed} colliding keyframe timestamp(s)"),
            ),
            ClipDiagnosticKind::IgnoredPointerChannel { channel, path } => (
                "nara.model.skeletal_ignored_pointer_channel",
                format!("ignored non-skeletal pointer channel {channel} ({path:?})"),
            ),
            // Quaternion renormalization, hemisphere alignment, and Slerp subdivision are
            // expected routine conditioning steps, not actionable asset warnings.
            ClipDiagnosticKind::QuaternionRenormalized { .. }
            | ClipDiagnosticKind::HemisphereAligned { .. }
            | ClipDiagnosticKind::SlerpSubdivided { .. } => continue,
            other => (
                "nara.model.skeletal_extract_diagnostic",
                format!("skeletal extraction diagnostic {other:?}"),
            ),
        };
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index: diag.clip,
            clip_name: clip_name.map(str::to_owned),
            code,
            message,
        });
    }
}

fn push_cook_diagnostics(
    clip_index: usize,
    clip_name: Option<&str>,
    diagnostics: &[CookDiagnostic],
    rebase_extreme_translations: bool,
    warnings: &mut Vec<ModelImportWarning>,
) {
    for diag in diagnostics {
        let (code, message) = match diag {
            CookDiagnostic::ScaleFloored(joint) => (
                "nara.model.skeletal_scale_floored",
                format!("floored near-zero scale on joint {joint} during PCLIP compression"),
            ),
            CookDiagnostic::ExtremeTranslation {
                joint,
                distance_m,
                origin,
            } => {
                let rebased = rebase_extreme_translations && origin.iter().any(|&v| v != 0.0);
                let message = if rebased {
                    format!(
                        "rebased extreme translation ({distance_m:.2} m from origin {origin:?}) on joint {joint:?}"
                    )
                } else {
                    format!(
                        "detected extreme root translation ({distance_m:.2} m) on joint {joint:?}"
                    )
                };
                ("nara.model.skeletal_extreme_translation", message)
            }
            CookDiagnostic::LoopEndRemoved => continue,
            other => (
                "nara.model.skeletal_cook_diagnostic",
                format!("PCLIP cook diagnostic: {other:?}"),
            ),
        };
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index,
            clip_name: clip_name.map(str::to_owned),
            code,
            message,
        });
    }
}

fn encode_clip(
    clip: &AnimationClip,
    nodes: &[ModelNode],
    node_to_model: &[u32],
    instance_nodes: &[usize],
) -> Result<PropertyAnimationClip, ImportError> {
    let duration = time(clip.duration)?.max(Duration::from_nanos(1));
    let mut tracks = Vec::new();
    let mut keyframe_count = 0_usize;
    for channel in &clip.channels {
        if let AnimationTarget::NodeEulerRotation { node, order } = channel.target {
            return Err(ImportError::adapter(AnimationError::UnbakedEulerRotation {
                node,
                order,
            }));
        }
        let width = match &channel.values {
            AnimationValues::MorphWeights { target_count, .. } => *target_count,
            _ => 1,
        };
        keyframe_count =
            keyframe_count.saturating_add(channel.timestamps.len().saturating_mul(width));
        // Bound scalar expansion before allocating the tracks validated by the NPAN codec.
        for (what, actual, maximum) in [
            (
                "tracks",
                tracks.len().saturating_add(width),
                MAX_PROPERTY_ANIMATION_TRACKS,
            ),
            (
                "clip keyframes",
                keyframe_count,
                MAX_PROPERTY_ANIMATION_KEYFRAMES,
            ),
        ] {
            if actual > maximum {
                return Err(ImportError::adapter(PropertyAnimationClipError::Limit {
                    what,
                    actual,
                    maximum,
                }));
            }
        }
        let timing = ChannelTiming::new(channel, clip.duration)?;
        append_tracks(
            channel,
            &timing,
            nodes,
            node_to_model,
            instance_nodes,
            &mut tracks,
        )?;
    }
    let mut markers = Vec::with_capacity(clip.markers.len());
    for marker in &clip.markers {
        markers.push(PropertyMarker {
            time: time(marker.time)?,
            name: marker.name.clone(),
        });
    }
    // PropertyMarker keeps only (Duration, name), so deduplicate after nanosecond quantization
    // to avoid DuplicateMarker on range/metadata variants or sub-nanosecond collisions.
    markers.sort();
    markers.dedup();
    PropertyAnimationClip::new(duration, PropertyPlaybackMode::Once, tracks, markers)
        .map_err(ImportError::adapter)
}

fn append_tracks(
    channel: &AnimationChannel,
    timing: &ChannelTiming,
    nodes: &[ModelNode],
    node_to_model: &[u32],
    instance_nodes: &[usize],
    tracks: &mut Vec<PropertyTrack>,
) -> Result<(), ImportError> {
    use AnimationTarget::{
        MeshInstanceMorphWeights, NodeEulerRotation, NodeRotation, NodeScale, NodeTranslation,
        Pointer, SparseMorphWeight,
    };

    match (&channel.target, &channel.values) {
        (target @ (NodeTranslation(node) | NodeScale(node)), AnimationValues::Vec3(values)) => {
            let field = match target {
                NodeTranslation(_) => "translation",
                _ => "scale",
            };
            timing.check_samples(1, values.len())?;
            tracks.push(timing.track(
                node_target(nodes, node_to_model, *node)?,
                TrackField::Transform(field),
                |sample, _| Ok(KeyframeValue::Vec3(Vec3::from_array(values[sample]))),
            )?);
        }
        (NodeRotation(node), AnimationValues::Quat(values)) => {
            timing.check_samples(1, values.len())?;
            tracks.push(timing.track(
                node_target(nodes, node_to_model, *node)?,
                TrackField::Transform("rotation"),
                |sample, derivative| {
                    let value = values[sample];
                    if derivative {
                        Ok(KeyframeValue::Vec4(Vec4::from_array(value)))
                    } else {
                        Ok(KeyframeValue::Quat(normalize_rotation(value)?))
                    }
                },
            )?);
        }
        (
            MeshInstanceMorphWeights(instance),
            AnimationValues::MorphWeights {
                target_count,
                values,
            },
        ) => {
            let target = instance_target(nodes, instance_nodes, *instance)?;
            timing.check_samples(*target_count, values.len())?;
            let width = u32::try_from(*target_count).map_err(ImportError::adapter)?;
            for index in 0..width {
                tracks.push(
                    timing.track(target, TrackField::Weight(index), |sample, _| {
                        Ok(KeyframeValue::F32(
                            values[sample * target_count + index as usize],
                        ))
                    })?,
                );
            }
        }
        (
            SparseMorphWeight {
                instance,
                target_index,
            },
            AnimationValues::Scalar(values),
        ) => {
            let target = instance_target(nodes, instance_nodes, *instance)?;
            timing.check_samples(1, values.len())?;
            tracks.push(
                timing.track(target, TrackField::Weight(*target_index), |sample, _| {
                    Ok(KeyframeValue::F32(values[sample]))
                })?,
            );
        }
        (NodeEulerRotation { node, order }, _) => {
            return Err(ImportError::adapter(AnimationError::UnbakedEulerRotation {
                node: *node,
                order: *order,
            }));
        }
        (Pointer(_), _) => {
            return Err(ImportError::adapter(AnimationError::UnsupportedTarget(
                "pointer",
            )));
        }
        (
            NodeTranslation(_)
            | NodeScale(_)
            | NodeRotation(_)
            | MeshInstanceMorphWeights(_)
            | SparseMorphWeight { .. },
            _,
        ) => {
            return Err(ImportError::adapter(AnimationError::InvalidSamples));
        }
        _ => {
            return Err(ImportError::adapter(AnimationError::UnsupportedTarget(
                "unknown",
            )));
        }
    }
    Ok(())
}

fn node_target(
    nodes: &[ModelNode],
    node_to_model: &[u32],
    id: NodeId,
) -> Result<EntityUuid, ImportError> {
    node_to_model
        .get(id.index())
        .and_then(|&model_idx| nodes.get(model_idx as usize))
        .map(|node| node.id)
        .ok_or_else(|| ImportError::adapter(AnimationError::MissingNode(id)))
}

fn instance_target(
    nodes: &[ModelNode],
    instance_nodes: &[usize],
    id: MeshInstanceId,
) -> Result<EntityUuid, ImportError> {
    instance_nodes
        .get(id.index())
        .and_then(|&row| nodes.get(row))
        .map(|node| node.id)
        .ok_or_else(|| ImportError::adapter(AnimationError::MissingInstance(id)))
}

enum TrackField {
    Transform(&'static str),
    Weight(u32),
}

struct ChannelTiming {
    times: Vec<Duration>,
    easing: Easing,
    cubic: bool,
}

impl ChannelTiming {
    fn new(channel: &AnimationChannel, clip_duration: f64) -> Result<Self, ImportError> {
        if channel.extrapolation != AnimationExtrapolation::Clamp
            && (channel.timestamps.first() != Some(&0.0)
                || channel.timestamps.last() != Some(&clip_duration))
        {
            return Err(ImportError::adapter(AnimationError::Extrapolation(
                channel.extrapolation,
            )));
        }
        let (easing, cubic) = match channel.interpolation {
            AnimationInterpolation::Step => (Easing::Step, false),
            AnimationInterpolation::Linear | AnimationInterpolation::Slerp => {
                (Easing::Linear, false)
            }
            AnimationInterpolation::CubicSpline => (Easing::Linear, true),
            AnimationInterpolation::Bezier => {
                return Err(ImportError::adapter(AnimationError::UnloweredBezier));
            }
            mode => return Err(ImportError::adapter(AnimationError::Interpolation(mode))),
        };
        let times = channel
            .timestamps
            .iter()
            .copied()
            .map(time)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            times,
            easing,
            cubic,
        })
    }

    fn stride(&self) -> usize {
        if self.cubic { 3 } else { 1 }
    }

    fn check_samples(&self, width: usize, len: usize) -> Result<(), ImportError> {
        let expected = self
            .times
            .len()
            .checked_mul(self.stride())
            .and_then(|samples| samples.checked_mul(width));
        if width == 0 || expected != Some(len) {
            return Err(ImportError::adapter(AnimationError::InvalidSamples));
        }
        Ok(())
    }

    fn track(
        &self,
        target: EntityUuid,
        field: TrackField,
        sample: impl Fn(usize, bool) -> Result<KeyframeValue, ImportError>,
    ) -> Result<PropertyTrack, ImportError> {
        let (component, field, path) = match field {
            TrackField::Transform(field) => (
                Transform::COMPONENT_ID,
                field,
                ComponentFieldPath::from_fields([field]),
            ),
            TrackField::Weight(index) => (
                MorphWeights3d::COMPONENT_ID,
                "weights",
                ComponentFieldPath::new([
                    ComponentFieldPathSegment::field("weights"),
                    ComponentFieldPathSegment::index(index),
                ]),
            ),
        };
        let stride = self.stride();
        let mut keys = Vec::with_capacity(self.times.len());
        for (index, &at) in self.times.iter().enumerate() {
            let first = index * stride;
            let value = sample(first + stride / 2, false)?;
            let key = PropertyKeyframe::new(at, value, self.easing);
            keys.push(if self.cubic {
                // Baozi stores [incoming, value, outgoing] and derivatives are already per second.
                key.with_tangents(sample(first, true)?, sample(first + 2, true)?)
            } else {
                key
            });
        }
        PropertyTrack::new(Some(target), ComponentTypeId::new(component), path, keys).map_err(
            |error| match error {
                // Baozi has already checked that the source times are strictly increasing.
                PropertyAnimationClipError::KeyframeOrder(index) => {
                    ImportError::adapter(AnimationError::TimestampCollision { field, index })
                }
                error => ImportError::adapter(error),
            },
        )
    }
}

fn normalize_rotation(value: [f32; 4]) -> Result<Quat, ImportError> {
    // Widen before measuring length so the squares of finite f32 values fit in range.
    Vec4::from_array(value)
        .as_dvec4()
        .try_normalize()
        .map(|rotation| Quat::from_vec4(rotation.as_vec4()))
        .ok_or_else(|| ImportError::adapter(AnimationError::InvalidRotation))
}

fn time(seconds: f64) -> Result<Duration, ImportError> {
    Duration::try_from_secs_f64(seconds).map_err(ImportError::adapter)
}

#[cfg(test)]
#[test]
fn zero_animation_rotation_returns_an_import_error() {
    let error = normalize_rotation([0.0; 4]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("animation keyframe rotation must be non-zero")
    );
    assert_eq!(
        normalize_rotation([0.0, 0.0, 0.0, 2.0]).unwrap(),
        Quat::IDENTITY
    );
}

#[cfg(test)]
#[test]
fn animation_rotation_normalization_handles_extreme_finite_magnitudes() {
    for magnitude in [f32::from_bits(1), f32::MAX] {
        assert_eq!(
            normalize_rotation([magnitude; 4]).unwrap(),
            Quat::from_xyzw(0.5, 0.5, 0.5, 0.5),
        );
    }
}

#[cfg(test)]
#[test]
fn cubic_rotation_targets_unified_transform_and_keeps_raw_derivatives() {
    let id = "10000000-0000-0000-0000-000000000001".parse().unwrap();
    let node = ModelNode {
        id,
        name: String::new(),
        parent: None,
        local_transform: nara_core::Affine3A::IDENTITY,
        primitives: Vec::new(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let incoming = [-2.0, 4.0, 0.0, 1.0];
    let outgoing = [3.0, 0.0, -5.0, 2.0];
    let channel = AnimationChannel::new(
        AnimationTarget::NodeRotation(NodeId::new(0)),
        AnimationInterpolation::CubicSpline,
        vec![0.0],
        AnimationValues::Quat(vec![incoming, [0.0, 0.0, 0.0, -1.0], outgoing]),
    );
    let clip = encode_clip(&AnimationClip::new(1.0, vec![channel]), &[node], &[0], &[]).unwrap();
    let [track] = clip.tracks() else {
        panic!("expected one rotation track")
    };
    assert_eq!(track.target_child, Some(id));
    assert_eq!(track.component.as_str(), "nara.Transform");
    assert_eq!(track.path, ComponentFieldPath::from_fields(["rotation"]));
    let key = &track.keyframes()[0];
    assert_eq!(key.value, KeyframeValue::Quat(-Quat::IDENTITY));
    let tangents = key.tangents.as_ref().unwrap();
    assert_eq!(
        tangents.incoming,
        KeyframeValue::Vec4(Vec4::from_array(incoming))
    );
    assert_eq!(
        tangents.outgoing,
        KeyframeValue::Vec4(Vec4::from_array(outgoing))
    );
}

#[cfg(test)]
mod v03_tests {
    use super::*;
    use baozi::scene::{AnimationMarker, MetadataValue, Node};
    use nara_core::Affine3A;

    fn test_node() -> ModelNode {
        ModelNode {
            id: "10000000-0000-0000-0000-000000000001".parse().unwrap(),
            name: "Root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }
    }

    #[test]
    fn animation_markers_map_and_deduplicate_by_quantized_duration_and_name() {
        let node = test_node();
        let channel = AnimationChannel::new(
            AnimationTarget::NodeTranslation(NodeId::new(0)),
            AnimationInterpolation::Linear,
            vec![0.0, 1.0],
            AnimationValues::Vec3(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]),
        );
        let mut range_marker = AnimationMarker::new("Footstep", 0.5);
        range_marker.duration = Some(0.15);
        range_marker
            .metadata
            .insert("foot".into(), MetadataValue::String("left".into()));
        let mut sub_ns_collision = AnimationMarker::new("Footstep", 0.5 + 0.2e-9);
        sub_ns_collision
            .metadata
            .insert("foot".into(), MetadataValue::String("duplicate".into()));

        let mut raw_clip = AnimationClip::new(1.0, vec![channel]);
        raw_clip.markers = vec![
            AnimationMarker::new("Hit", 0.75),
            range_marker,
            AnimationMarker::new("StepB", 0.25),
            AnimationMarker::new("Footstep", 0.5),
            AnimationMarker::new("StepA", 0.25),
            sub_ns_collision,
        ];

        let encoded = encode_clip(&raw_clip, &[node], &[0], &[]).unwrap();
        let cooked = encoded.encode_cooked().unwrap();
        let decoded = PropertyAnimationClip::from_cooked(&cooked).unwrap();
        assert_eq!(
            decoded.markers(),
            [
                PropertyMarker {
                    time: Duration::from_millis(250),
                    name: "StepA".into(),
                },
                PropertyMarker {
                    time: Duration::from_millis(250),
                    name: "StepB".into(),
                },
                PropertyMarker {
                    time: Duration::from_millis(500),
                    name: "Footstep".into(),
                },
                PropertyMarker {
                    time: Duration::from_millis(750),
                    name: "Hit".into(),
                },
            ]
        );
    }

    #[test]
    fn encode_clip_rejects_residual_euler_bezier_and_sub_nanosecond_collisions() {
        let node = test_node();

        // 1. Residual unbaked NodeEulerRotation must return an explicit error.
        let euler_channel = AnimationChannel::new(
            AnimationTarget::NodeEulerRotation {
                node: NodeId::new(0),
                order: EulerOrder::Xyz,
            },
            AnimationInterpolation::Linear,
            vec![0.0, 1.0],
            AnimationValues::Vec3(vec![
                [0.0, 0.0, 0.0],
                [0.0, std::f32::consts::FRAC_PI_2, 0.0],
            ]),
        );
        let euler_err = encode_clip(
            &AnimationClip::new(1.0, vec![euler_channel]),
            std::slice::from_ref(&node),
            &[0],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(
            euler_err.contains("unbaked Euler rotation"),
            "expected explicit Euler error, got: {euler_err}"
        );

        // 2. Residual unlowered Bezier interpolation must return an explicit error.
        let bezier_channel = AnimationChannel::new(
            AnimationTarget::NodeTranslation(NodeId::new(0)),
            AnimationInterpolation::Bezier,
            vec![0.0, 1.0],
            AnimationValues::Vec3(vec![
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0],
                [0.25, 0.0, 0.0],
                [0.75, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
            ]),
        );
        let bezier_err = encode_clip(
            &AnimationClip::new(1.0, vec![bezier_channel]),
            std::slice::from_ref(&node),
            &[0],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(
            bezier_err.contains("unlowered Bezier"),
            "expected explicit Bezier error, got: {bezier_err}"
        );

        // 3. Final Duration quantization still rejects sub-nanosecond collisions directly.
        let colliding = AnimationChannel::new(
            AnimationTarget::NodeTranslation(NodeId::new(0)),
            AnimationInterpolation::Linear,
            vec![0.0, 0.25e-9],
            AnimationValues::Vec3(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]),
        );
        let collision_err = encode_clip(
            &AnimationClip::new(1.0, vec![colliding]),
            &[node],
            &[0],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(
            collision_err.contains("translation keyframe 1 rounds to the same nanosecond"),
            "expected nanosecond collision error, got: {collision_err}"
        );
    }

    #[test]
    fn geometry_prepare_bakes_euler_and_lowers_bezier_and_surfaces_unbaked_linear_euler() {
        let mut scene = Scene::default();
        let mut root_node = Node::default();
        root_node.name = Some("Root".into());
        scene.nodes.push(root_node);
        let root = NodeId::new(0);
        scene.roots.push(root);
        let euler = AnimationChannel::new(
            AnimationTarget::NodeEulerRotation {
                node: root,
                order: EulerOrder::Xyz,
            },
            AnimationInterpolation::Linear,
            vec![0.0, 1.0],
            AnimationValues::Vec3(vec![
                [0.0, 0.0, 0.0],
                [0.0, std::f32::consts::FRAC_PI_2, 0.0],
            ]),
        );
        let bezier = AnimationChannel::new(
            AnimationTarget::NodeTranslation(root),
            AnimationInterpolation::Bezier,
            vec![0.0, 1.0],
            AnimationValues::Vec3(vec![
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0],
                [0.33, 0.0, 0.0],
                [0.66, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
            ]),
        );
        let mut clip = AnimationClip::new(1.0, vec![euler, bezier]);
        clip.markers.push(AnimationMarker::new("Apex", 0.5));
        scene.animations.push(clip);

        let mut warnings = Vec::new();
        let prepared = crate::geometry::prepare(scene, "fbx", &mut warnings).unwrap();
        let conditioned = &prepared.scene.animations[0];
        assert!(
            conditioned
                .channels
                .iter()
                .all(|ch| !matches!(ch.target, AnimationTarget::NodeEulerRotation { .. })),
            "Euler channel should be baked into NodeRotation"
        );
        assert!(
            conditioned
                .channels
                .iter()
                .all(|ch| ch.interpolation != AnimationInterpolation::Bezier),
            "Bezier channel should be lowered to CubicSpline"
        );
        let encoded = encode_clip(conditioned, &[test_node()], &[0], &[]).unwrap();
        assert_eq!(encoded.tracks().len(), 2);
        assert_eq!(encoded.markers().len(), 1);
        assert_eq!(encoded.markers()[0].name, "Apex");

        // Multi-axis Linear-extrapolated Euler channel outside keyed range stays unbaked by
        // BakeEulerRotations::default() with a postprocess warning, and encode_clip rejects it.
        let mut unbaked_scene = Scene::default();
        let mut unbaked_node = Node::default();
        unbaked_node.name = Some("Root".into());
        unbaked_scene.nodes.push(unbaked_node);
        let unbaked_root = NodeId::new(0);
        unbaked_scene.roots.push(unbaked_root);
        let mut linear_extrap_euler = AnimationChannel::new(
            AnimationTarget::NodeEulerRotation {
                node: unbaked_root,
                order: EulerOrder::Xyz,
            },
            AnimationInterpolation::Linear,
            vec![0.25, 0.75],
            AnimationValues::Vec3(vec![[0.0, 0.0, 0.0], [0.5, 0.5, 0.0]]),
        );
        linear_extrap_euler.extrapolation = AnimationExtrapolation::Linear;
        unbaked_scene
            .animations
            .push(AnimationClip::new(1.0, vec![linear_extrap_euler]));
        let mut unbaked_warnings = Vec::new();
        let prepared_unbaked =
            crate::geometry::prepare(unbaked_scene, "fbx", &mut unbaked_warnings).unwrap();
        assert!(
            unbaked_warnings.iter().any(|w| matches!(
                w,
                crate::ModelImportWarning::PostProcess { pass, .. } if *pass == "bake_euler_rotations"
            )),
            "expected BakeEulerRotations warning, got: {unbaked_warnings:?}"
        );
        let err = encode_clip(
            &prepared_unbaked.scene.animations[0],
            &[test_node()],
            &[0],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unbaked Euler rotation"), "{err}");
    }

    fn glb(json: &[u8], mut bin: Vec<u8>) -> Vec<u8> {
        let mut json = json.to_vec();
        json.resize(json.len().next_multiple_of(4), b' ');
        bin.resize(bin.len().next_multiple_of(4), 0);
        let mut out = b"glTF".to_vec();
        out.extend(2_u32.to_le_bytes());
        out.extend(((28 + json.len() + bin.len()) as u32).to_le_bytes());
        for (kind, chunk) in [(b"JSON", json), (b"BIN\0", bin)] {
            out.extend((chunk.len() as u32).to_le_bytes());
            out.extend(kind);
            out.extend(chunk);
        }
        out
    }

    fn test_meta() -> nara_asset::AssetMeta {
        nara_asset::AssetMeta::from_ron(
            r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
        )
        .unwrap()
    }

    /// Builds a skinned + morphed glTF 2.0 GLB whose animated joint moves along glTF `+Z`
    /// (`[0, 0, 2.0]`, which `ConvertSpace::wgpu()` rotates to WGPU `-Z` `[0, 0, -2.0]`) and
    /// animates morph target 0 from `0.0 -> 0.75`.
    fn skinned_morphed_plus_z_glb(two_clips: bool, with_negative_scale: bool) -> Vec<u8> {
        let mut bin = Vec::new();
        // View 0: POSITION (36 B)
        for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 1: NORMAL (36 B)
        for n in [[0.0_f32, 0.0, 1.0]; 3] {
            bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 2: JOINTS_0 (12 B)
        bin.extend([0_u8, 1, 0, 0].repeat(3));
        // View 3: WEIGHTS_0 (48 B)
        for w in [[0.5_f32, 0.5, 0.0, 0.0]; 3] {
            bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 4: Morph delta POSITION (36 B)
        for d in [[0.0_f32, 0.25, 0.0]; 3] {
            bin.extend(d.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 5: Skin IBMs (2 * 64 = 128 B)
        for offset in [[0.0_f32, 0.0, 0.0], [0.0, -1.0, 0.0]] {
            let m = nara_core::Mat4::from_translation(Vec3::from_array(offset));
            bin.extend(m.to_cols_array().into_iter().flat_map(f32::to_le_bytes));
        }
        // View 6: times (3 keys: 0.0, 0.5, 1.0 -> 12 B)
        for t in [0.0_f32, 0.5, 1.0] {
            bin.extend(t.to_le_bytes());
        }
        // View 7: Clip 0 translation along glTF +Z (36 B) -> WGPU [0, 0, -2.0] at t=1.0
        for p in [[0.0_f32, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, 2.0]] {
            bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 8: Clip 0 morph weight (12 B): 0.0 -> 0.375 -> 0.75
        for w in [0.0_f32, 0.375, 0.75] {
            bin.extend(w.to_le_bytes());
        }
        // View 9: Clip 1 translation along glTF +X (36 B) -> WGPU [-1.5, 0, 0] at t=1.0
        for p in [[0.0_f32, 0.0, 0.0], [0.75, 0.0, 0.0], [1.5, 0.0, 0.0]] {
            bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 10: Optional negative scale channel (36 B)
        let s_end = if with_negative_scale { -1.0_f32 } else { 1.0 };
        for s in [[1.0_f32, 1.0, 1.0], [1.0, 1.0, 1.0], [s_end, 1.0, 1.0]] {
            bin.extend(s.into_iter().flat_map(f32::to_le_bytes));
        }
        assert_eq!(bin.len(), 428);

        let scale_sampler = if with_negative_scale {
            r#",{"input":6,"output":10}"#
        } else {
            ""
        };
        let scale_channel = if with_negative_scale {
            r#",{"sampler":2,"target":{"node":1,"path":"scale"}}"#
        } else {
            ""
        };
        let clip_1 = if two_clips {
            r#",{"name":"Strafe","samplers":[{"input":6,"output":9}],"channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}]}"#
        } else {
            ""
        };
        let json = format!(
            r#"{{
              "asset":{{"version":"2.0"}},
              "scene":0,
              "scenes":[{{"nodes":[0,1]}}],
              "nodes":[
                {{"name":"Avatar","mesh":0,"skin":0}},
                {{"name":"RootJoint","children":[2],"translation":[0,0,0]}},
                {{"name":"ChildJoint","translation":[0,1,0]}}
              ],
              "skins":[{{"name":"Rig","joints":[1,2],"inverseBindMatrices":5}}],
              "meshes":[{{
                "name":"Body",
                "weights":[0.0],
                "primitives":[{{
                  "attributes":{{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}},
                  "targets":[{{"POSITION":4}}]
                }}]
              }}],
              "animations":[
                {{
                  "name":"ForwardStep",
                  "samplers":[{{"input":6,"output":7}},{{"input":6,"output":8}}{scale_sampler}],
                  "channels":[
                    {{"sampler":0,"target":{{"node":1,"path":"translation"}}}},
                    {{"sampler":1,"target":{{"node":0,"path":"weights"}}}}{scale_channel}
                  ]
                }}{clip_1}
              ],
              "buffers":[{{"byteLength":428}}],
              "bufferViews":[
                {{"buffer":0,"byteOffset":0,"byteLength":36}},
                {{"buffer":0,"byteOffset":36,"byteLength":36}},
                {{"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4}},
                {{"buffer":0,"byteOffset":84,"byteLength":48}},
                {{"buffer":0,"byteOffset":132,"byteLength":36}},
                {{"buffer":0,"byteOffset":168,"byteLength":128}},
                {{"buffer":0,"byteOffset":296,"byteLength":12}},
                {{"buffer":0,"byteOffset":308,"byteLength":36}},
                {{"buffer":0,"byteOffset":344,"byteLength":12}},
                {{"buffer":0,"byteOffset":356,"byteLength":36}},
                {{"buffer":0,"byteOffset":392,"byteLength":36}}
              ],
              "accessors":[
                {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}},
                {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}},
                {{"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"}},
                {{"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"}},
                {{"bufferView":4,"componentType":5126,"count":3,"type":"VEC3","min":[0,0.25,0],"max":[0,0.25,0]}},
                {{"bufferView":5,"componentType":5126,"count":2,"type":"MAT4"}},
                {{"bufferView":6,"componentType":5126,"count":3,"type":"SCALAR","min":[0],"max":[1]}},
                {{"bufferView":7,"componentType":5126,"count":3,"type":"VEC3"}},
                {{"bufferView":8,"componentType":5126,"count":3,"type":"SCALAR"}},
                {{"bufferView":9,"componentType":5126,"count":3,"type":"VEC3"}},
                {{"bufferView":10,"componentType":5126,"count":3,"type":"VEC3"}}
              ]
            }}"#
        );
        glb(json.as_bytes(), bin)
    }

    #[test]
    fn skinned_gltf_emits_wgpu_minus_z_pclip_and_typed_clips_alongside_npan() {
        use nara_animation::SkeletalClipAsset;
        use nara_asset::{AssetSourcePath, model::ModelAsset};

        let bytes = skinned_morphed_plus_z_glb(false, false);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/runner.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
        let report = crate::import_with_report(&bytes, &ctx).unwrap();

        let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
        assert_eq!(model.animation_clips().len(), 1);
        assert_eq!(model.typed_clips().len(), 1);
        let typed = model.typed_clips()[0];
        assert_eq!(typed.kind, ModelClipKind::SkeletalClip);
        assert_eq!(report.animations[0].skeletal_clip, Some(typed.product));
        assert!(
            report
                .bundle
                .primary()
                .dependencies
                .contains(&typed.product)
        );

        let product = report.bundle.get(typed.product).unwrap();
        assert_eq!(product.kind, NpakEntryKind::SkeletalClip);

        // Decode with both prepose::ClipView and nara_animation::SkeletalClipAsset.
        let view = prepose::ClipView::parse(&product.bytes).unwrap();
        let asset = SkeletalClipAsset::from_bytes(product.bytes.clone()).unwrap();
        assert_eq!(asset.joint_count(), 3); // Avatar, RootJoint, ChildJoint in DFS pre-order
        assert_eq!(asset.scalar_count(), 1); // Morph target 0
        assert!((asset.duration_secs_f64() - 1.0).abs() < 1e-4);

        // Verify WGPU coordinate space (-Z forward, NOT flipped back to +Z!).
        // Build the skeleton bind pose in DFS preorder from the cooked ModelAsset nodes.
        let rest_transforms = [
            prepose::Transform::IDENTITY,
            prepose::Transform::IDENTITY,
            prepose::Transform::new(Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        ];
        let rest_pose = prepose::LocalPose::from_transforms(&rest_transforms);
        let mut posed = vec![afterpose::Transform::IDENTITY; asset.joint_count()];
        let binding = prepose::ClipBinding::Identity {
            joint_count: asset.joint_count(),
        };
        asset
            .sample_into_afterpose(1.0, binding.as_ref(), Some(rest_pose.as_ref()), &mut posed)
            .unwrap();
        assert!(
            (posed[1].translation - Vec3::new(0.0, 0.0, -2.0)).length() < 1e-2,
            "expected RootJoint at WGPU -Z (0, 0, -2), got {:?}",
            posed[1].translation
        );
        // Unkeyed ChildJoint retains its rest translation (0, 1, 0) from SkeletonBindPose.
        assert!(
            (posed[2].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-4,
            "expected ChildJoint to preserve bind pose (0, 1, 0), got {:?}",
            posed[2].translation
        );
        let direct = view
            .sample_joint(asset.sample_time(1.0).unwrap(), 1, Some(rest_transforms[1]))
            .unwrap();
        assert!(
            (direct.translation - Vec3::new(0.0, 0.0, -2.0)).length() < 1e-2,
            "expected direct ClipView sample at WGPU -Z (0, 0, -2), got {:?}",
            direct.translation
        );

        // Verify morph weight scalar track round-tripped into PCLIP Section [6].
        let morph_w = asset.sample_scalar(1.0, 0).unwrap();
        assert!(
            (morph_w - 0.75).abs() < 1e-2,
            "expected morph weight ~0.75 at t=1.0, got {morph_w}"
        );
    }

    #[test]
    fn diagnose_clip_surfaces_negative_scale_warnings_in_import_report() {
        use nara_asset::AssetSourcePath;

        let bytes = skinned_morphed_plus_z_glb(false, true);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/mirrored.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
        let report = crate::import_with_report(&bytes, &ctx).unwrap();

        assert!(
            report.warnings.iter().any(|w| {
                matches!(
                    w,
                    ModelImportWarning::AnimationDiagnostic {
                        code: "nara.model.skeletal_negative_scale",
                        ..
                    }
                )
            }),
            "expected diagnose_clip negative-scale warning in report: {:?}",
            report.warnings
        );
    }

    #[test]
    fn pose_database_cook_and_decode_round_trips_in_wgpu_space() {
        use nara_animation::{
            AfterposePoseWriter, BulkChunkAsset, MountedChunkProvider, PoseDatabaseAsset,
            SkeletalClipAsset,
        };
        use nara_asset::AssetSourcePath;

        let bytes = skinned_morphed_plus_z_glb(true, false);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/bank.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

        let cooked = cook_pose_database(
            &bytes,
            &ctx,
            Some(PoseDatabaseBudget {
                max_resident_bytes: 64 * 1024,
            }),
        )
        .unwrap();
        assert_eq!(cooked.database_product.kind, NpakEntryKind::PoseDatabase);
        assert!(cooked.database_product.bytes.starts_with(b"PDB0"));
        assert!(cooked.plan.is_some());
        assert_eq!(cooked.hot_clip_products.len(), 2);
        assert_eq!(cooked.database_product.dependencies.len(), 2);

        let db = PoseDatabaseAsset::from_bytes(cooked.database_product.bytes.clone()).unwrap();
        assert_eq!(db.clip_count(), 2);
        let hot0 =
            SkeletalClipAsset::from_bytes(cooked.hot_clip_products[0].bytes.clone()).unwrap();
        let hot1 =
            SkeletalClipAsset::from_bytes(cooked.hot_clip_products[1].bytes.clone()).unwrap();
        let mut provider = MountedChunkProvider::new();
        for chunk in &cooked.chunks {
            provider.mount(BulkChunkAsset::from_bytes(chunk.bytes.clone()).unwrap());
        }

        let rest_transforms = [
            prepose::Transform::IDENTITY,
            prepose::Transform::IDENTITY,
            prepose::Transform::new(Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        ];
        let rest_pose = prepose::LocalPose::from_transforms(&rest_transforms);
        let binding = prepose::ClipBinding::Identity {
            joint_count: hot0.joint_count(),
        };
        let mut pose0 = vec![afterpose::Transform::IDENTITY; hot0.joint_count()];
        let mut writer0 = AfterposePoseWriter(&mut pose0);
        db.view()
            .sample_pose_writer(
                0,
                hot0.view(),
                hot0.sample_time(1.0).unwrap(),
                binding.as_ref(),
                Some(rest_pose.as_ref()),
                &provider,
                &mut writer0,
            )
            .unwrap();
        assert!(
            (pose0[1].translation - Vec3::new(0.0, 0.0, -2.0)).length() < 2e-2,
            "expected PDB0 clip 0 RootJoint at WGPU -Z (0, 0, -2), got {:?}",
            pose0[1].translation
        );

        let mut pose1 = vec![afterpose::Transform::IDENTITY; hot1.joint_count()];
        let mut writer1 = AfterposePoseWriter(&mut pose1);
        db.view()
            .sample_pose_writer(
                1,
                hot1.view(),
                hot1.sample_time(1.0).unwrap(),
                binding.as_ref(),
                Some(rest_pose.as_ref()),
                &provider,
                &mut writer1,
            )
            .unwrap();
        assert!(
            (pose1[1].translation - Vec3::new(-1.5, 0.0, 0.0)).length() < 2e-2,
            "expected PDB0 clip 1 RootJoint at WGPU -X (-1.5, 0, 0), got {:?}",
            pose1[1].translation
        );

        // Also verify hot-anchor fallback with zero mounted bulk chunks still decodes cleanly.
        let empty_provider = MountedChunkProvider::new();
        let mut fallback_pose = vec![afterpose::Transform::IDENTITY; hot0.joint_count()];
        let mut fallback_writer = AfterposePoseWriter(&mut fallback_pose);
        db.view()
            .sample_pose_writer(
                0,
                hot0.view(),
                hot0.sample_time(1.0).unwrap(),
                binding.as_ref(),
                Some(rest_pose.as_ref()),
                &empty_provider,
                &mut fallback_writer,
            )
            .unwrap();
        assert!(
            (fallback_pose[1].translation - Vec3::new(0.0, 0.0, -2.0)).length() < 5e-2,
            "expected PDB0 hot fallback RootJoint near WGPU -Z, got {:?}",
            fallback_pose[1].translation
        );

        // Also verify default-config cooking without an explicit budget.
        let unbudgeted = cook_pose_database(&bytes, &ctx, None).unwrap();
        assert!(unbudgeted.plan.is_none());
        assert_eq!(
            PoseDatabaseAsset::from_bytes(unbudgeted.database_product.bytes)
                .unwrap()
                .clip_count(),
            2
        );
    }

    fn two_key_skinned_glb(end_time: f32, interpolation: &str, end_y: f32) -> Vec<u8> {
        let mut bin = Vec::new();
        // View 0: POSITION (36 B)
        for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 1: NORMAL (36 B)
        for n in [[0.0_f32, 0.0, 1.0]; 3] {
            bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 2: JOINTS_0 (12 B)
        bin.extend([0_u8, 0, 0, 0].repeat(3));
        // View 3: WEIGHTS_0 (48 B)
        for w in [[1.0_f32, 0.0, 0.0, 0.0]; 3] {
            bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 4: IBM (64 B)
        bin.extend(
            nara_core::Mat4::IDENTITY
                .to_cols_array()
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
        // View 5: times (8 B)
        for t in [0.0_f32, end_time] {
            bin.extend(t.to_le_bytes());
        }
        // View 6: translations (24 B)
        for p in [[0.0_f32, 0.0, 0.0], [0.0, end_y, 0.0]] {
            bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
        }
        assert_eq!(bin.len(), 228);

        let json = format!(
            r#"{{
              "asset":{{"version":"2.0"}},
              "scene":0,
              "scenes":[{{"nodes":[0,1]}}],
              "nodes":[
                {{"name":"Mesh","mesh":0,"skin":0}},
                {{"name":"Root","translation":[0,0,0]}}
              ],
              "skins":[{{"name":"Rig","joints":[1],"inverseBindMatrices":4}}],
              "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}}}]}}],
              "animations":[{{
                "name":"ShortClip",
                "samplers":[{{"input":5,"output":6,"interpolation":"{interpolation}"}}],
                "channels":[{{"sampler":0,"target":{{"node":1,"path":"translation"}}}}]
              }}],
              "buffers":[{{"byteLength":228}}],
              "bufferViews":[
                {{"buffer":0,"byteOffset":0,"byteLength":36}},
                {{"buffer":0,"byteOffset":36,"byteLength":36}},
                {{"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4}},
                {{"buffer":0,"byteOffset":84,"byteLength":48}},
                {{"buffer":0,"byteOffset":132,"byteLength":64}},
                {{"buffer":0,"byteOffset":196,"byteLength":8}},
                {{"buffer":0,"byteOffset":204,"byteLength":24}}
              ],
              "accessors":[
                {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}},
                {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}},
                {{"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"}},
                {{"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"}},
                {{"bufferView":4,"componentType":5126,"count":1,"type":"MAT4"}},
                {{"bufferView":5,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[{end_time}]}},
                {{"bufferView":6,"componentType":5126,"count":2,"type":"VEC3"}}
              ]
            }}"#
        );
        glb(json.as_bytes(), bin)
    }

    #[test]
    fn step_final_key_at_f32_point_one_sec_is_not_truncated_by_30hz_grid() {
        use nara_animation::{
            AfterposePoseWriter, BulkChunkAsset, MountedChunkProvider, PoseDatabaseAsset,
            SkeletalClipAsset,
        };
        use nara_asset::{AssetSourcePath, model::ModelAsset};

        // glTF FLOAT 0.1_f32 widens to 0.10000000149011612_f64, which exceeds 3/30 = 0.1_f64.
        let bytes = two_key_skinned_glb(0.1_f32, "STEP", 1.0);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/step_0_1.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

        let report = crate::import_with_report(&bytes, &ctx).unwrap();
        let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
        let pclip_ref = model.typed_clips()[0].product;
        let clip =
            SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone())
                .unwrap();
        let rest = prepose::LocalPose::from_transforms(&[
            prepose::Transform::IDENTITY,
            prepose::Transform::IDENTITY,
        ]);
        let binding = prepose::ClipBinding::Identity { joint_count: 2 };
        let mut posed = vec![afterpose::Transform::IDENTITY; 2];
        clip.sample_into_afterpose(
            clip.duration_secs_f64(),
            binding.as_ref(),
            Some(rest.as_ref()),
            &mut posed,
        )
        .unwrap();
        assert!(
            (posed[1].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-3,
            "STEP final key at 0.1_f32 must not be dropped, got {:?}",
            posed[1].translation
        );

        // Verify the same STEP final key survives PDB0 cooking as well.
        let cooked = cook_pose_database(&bytes, &ctx, None).unwrap();
        let db = PoseDatabaseAsset::from_bytes(cooked.database_product.bytes).unwrap();
        let hot = SkeletalClipAsset::from_bytes(cooked.hot_clip_products[0].bytes.clone()).unwrap();
        let mut provider = MountedChunkProvider::new();
        for chunk in &cooked.chunks {
            provider.mount(BulkChunkAsset::from_bytes(chunk.bytes.clone()).unwrap());
        }
        let mut db_posed = vec![afterpose::Transform::IDENTITY; 2];
        let mut writer = AfterposePoseWriter(&mut db_posed);
        db.view()
            .sample_pose_writer(
                0,
                hot.view(),
                hot.sample_time(hot.duration_secs_f64()).unwrap(),
                binding.as_ref(),
                Some(rest.as_ref()),
                &provider,
                &mut writer,
            )
            .unwrap();
        assert!(
            (db_posed[1].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-3,
            "PDB0 STEP final key at 0.1_f32 must not be dropped, got {:?}",
            db_posed[1].translation
        );
    }

    #[test]
    fn short_0_01s_linear_clip_preserves_two_or_more_frames_and_exact_end_pose() {
        use nara_animation::SkeletalClipAsset;
        use nara_asset::{AssetSourcePath, model::ModelAsset};

        let bytes = two_key_skinned_glb(0.01_f32, "LINEAR", 1.0);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/short_10ms.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

        let report = crate::import_with_report(&bytes, &ctx).unwrap();
        let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
        let pclip_ref = model.typed_clips()[0].product;
        let clip =
            SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone())
                .unwrap();
        assert!(
            clip.logical_frames() >= 2,
            "0.01s clip must not collapse to 1 frame, got {}",
            clip.logical_frames()
        );
        assert!(
            (clip.duration_secs_f64() - 0.01).abs() < 1e-5,
            "expected ~0.01s duration, got {}",
            clip.duration_secs_f64()
        );

        let rest = prepose::LocalPose::from_transforms(&[
            prepose::Transform::IDENTITY,
            prepose::Transform::IDENTITY,
        ]);
        let binding = prepose::ClipBinding::Identity { joint_count: 2 };
        let mut posed = vec![afterpose::Transform::IDENTITY; 2];
        clip.sample_into_afterpose(0.01, binding.as_ref(), Some(rest.as_ref()), &mut posed)
            .unwrap();
        assert!(
            (posed[1].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-3,
            "expected exact end pose (0, 1, 0) at t=0.01s, got {:?}",
            posed[1].translation
        );
    }

    #[test]
    fn multi_mesh_morph_clips_share_canonical_scalar_indices_across_pclip_and_pdb0() {
        use nara_animation::{PoseDatabaseAsset, SkeletalClipAsset};
        use nara_asset::{AssetSourcePath, model::ModelAsset};

        // 2 morphed mesh instances:
        //   Instance 0 ("Face"): 2 morph targets (default weights [0.1, 0.2]) -> canonical slots 0, 1
        //   Instance 1 ("Body"): 1 morph target  (default weight  [0.3])      -> canonical slot  2
        // Clip A ("FaceThenBody"): channels [Face, Body]
        // Clip B ("BodyThenFace"): channels [Body, Face] (reversed authoring order!)
        // Clip C ("BodyOnly"):     channels [Body]       (Face omitted -> must hold rest [0.1, 0.2])
        let mut bin = Vec::new();
        // View 0: POSITION (36 B)
        for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 1: NORMAL (36 B)
        for n in [[0.0_f32, 0.0, 1.0]; 3] {
            bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 2: JOINTS_0 (12 B)
        bin.extend([0_u8, 0, 0, 0].repeat(3));
        // View 3: WEIGHTS_0 (48 B)
        for w in [[1.0_f32, 0.0, 0.0, 0.0]; 3] {
            bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 4: Morph delta POSITION (36 B)
        for d in [[0.0_f32, 0.1, 0.0]; 3] {
            bin.extend(d.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 5: IBM (64 B)
        bin.extend(
            nara_core::Mat4::IDENTITY
                .to_cols_array()
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
        // View 6: times [0.0, 1.0] (8 B)
        for t in [0.0_f32, 1.0] {
            bin.extend(t.to_le_bytes());
        }
        // View 7: Face weights (2 targets * 2 keys = 16 B): [0.1, 0.2] -> [0.8, 0.4]
        for w in [0.1_f32, 0.2, 0.8, 0.4] {
            bin.extend(w.to_le_bytes());
        }
        // View 8: Body weights (1 target * 2 keys = 8 B): [0.3] -> [0.9]
        for w in [0.3_f32, 0.9] {
            bin.extend(w.to_le_bytes());
        }
        assert_eq!(bin.len(), 264);

        let json = br#"{
          "asset":{"version":"2.0"},
          "scene":0,
          "scenes":[{"nodes":[0,1,2]}],
          "nodes":[
            {"name":"FaceNode","mesh":0,"skin":0},
            {"name":"BodyNode","mesh":1,"skin":0},
            {"name":"RootJoint"}
          ],
          "skins":[{"name":"Rig","joints":[2],"inverseBindMatrices":5}],
          "meshes":[
            {
              "name":"Face",
              "weights":[0.1,0.2],
              "primitives":[{
                "attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3},
                "targets":[{"POSITION":4},{"POSITION":4}]
              }]
            },
            {
              "name":"Body",
              "weights":[0.3],
              "primitives":[{
                "attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3},
                "targets":[{"POSITION":4}]
              }]
            }
          ],
          "animations":[
            {
              "name":"FaceThenBody",
              "samplers":[{"input":6,"output":7},{"input":6,"output":8}],
              "channels":[
                {"sampler":0,"target":{"node":0,"path":"weights"}},
                {"sampler":1,"target":{"node":1,"path":"weights"}}
              ]
            },
            {
              "name":"BodyThenFace",
              "samplers":[{"input":6,"output":8},{"input":6,"output":7}],
              "channels":[
                {"sampler":0,"target":{"node":1,"path":"weights"}},
                {"sampler":1,"target":{"node":0,"path":"weights"}}
              ]
            },
            {
              "name":"BodyOnly",
              "samplers":[{"input":6,"output":8}],
              "channels":[
                {"sampler":0,"target":{"node":1,"path":"weights"}}
              ]
            }
          ],
          "buffers":[{"byteLength":264}],
          "bufferViews":[
            {"buffer":0,"byteOffset":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":36},
            {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
            {"buffer":0,"byteOffset":84,"byteLength":48},
            {"buffer":0,"byteOffset":132,"byteLength":36},
            {"buffer":0,"byteOffset":168,"byteLength":64},
            {"buffer":0,"byteOffset":232,"byteLength":8},
            {"buffer":0,"byteOffset":240,"byteLength":16},
            {"buffer":0,"byteOffset":256,"byteLength":8}
          ],
          "accessors":[
            {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
            {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
            {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
            {"bufferView":4,"componentType":5126,"count":3,"type":"VEC3","min":[0,0.1,0],"max":[0,0.1,0]},
            {"bufferView":5,"componentType":5126,"count":1,"type":"MAT4"},
            {"bufferView":6,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
            {"bufferView":7,"componentType":5126,"count":4,"type":"SCALAR"},
            {"bufferView":8,"componentType":5126,"count":2,"type":"SCALAR"}
          ]
        }"#;
        let bytes = glb(json, bin);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/multi_morph.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

        let report = crate::import_with_report(&bytes, &ctx).unwrap();
        let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
        assert_eq!(model.typed_clips().len(), 3);

        let expected = [
            ("FaceThenBody", [0.8_f32, 0.4, 0.9]),
            ("BodyThenFace", [0.8_f32, 0.4, 0.9]),
            ("BodyOnly", [0.1_f32, 0.2, 0.9]),
        ];
        for (idx, (label, expected_weights)) in expected.iter().enumerate() {
            let pclip_ref = model.typed_clips()[idx].product;
            let clip =
                SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone())
                    .unwrap();
            assert_eq!(
                clip.scalar_count(),
                3,
                "{label} must expose all 3 canonical morph slots"
            );
            let mut out = [0.0_f32; 3];
            clip.sample_scalars(1.0, &mut out).unwrap();
            for slot in 0..3 {
                assert!(
                    (out[slot] - expected_weights[slot]).abs() < 1e-2,
                    "{label} slot {slot}: expected {}, got {}",
                    expected_weights[slot],
                    out[slot]
                );
            }
        }

        // Verify identical canonical scalar layout across all 3 clips in PDB0 as well.
        let cooked = cook_pose_database(&bytes, &ctx, None).unwrap();
        let db = PoseDatabaseAsset::from_bytes(cooked.database_product.bytes).unwrap();
        assert_eq!(db.clip_count(), 3);
        for (idx, (label, expected_weights)) in expected.iter().enumerate() {
            let hot =
                SkeletalClipAsset::from_bytes(cooked.hot_clip_products[idx].bytes.clone()).unwrap();
            assert_eq!(hot.scalar_count(), 3);
            let mut out = [0.0_f32; 3];
            hot.sample_scalars(1.0, &mut out).unwrap();
            for slot in 0..3 {
                assert!(
                    (out[slot] - expected_weights[slot]).abs() < 1e-2,
                    "PDB0 {label} slot {slot}: expected {}, got {}",
                    expected_weights[slot],
                    out[slot]
                );
            }
        }
    }

    #[test]
    fn extreme_translation_warning_distinguishes_detected_vs_rebased() {
        let diag = CookDiagnostic::ExtremeTranslation {
            joint: Some(0),
            distance_m: 150_000.0,
            origin: [0.0, 0.0, 0.0],
        };
        let mut detected_warnings = Vec::new();
        push_cook_diagnostics(0, Some("FarRun"), &[diag], false, &mut detected_warnings);
        let [
            ModelImportWarning::AnimationDiagnostic {
                code,
                message: detected_msg,
                ..
            },
        ] = detected_warnings.as_slice()
        else {
            panic!("expected one warning: {detected_warnings:?}");
        };
        assert_eq!(*code, "nara.model.skeletal_extreme_translation");
        assert!(
            detected_msg.contains("detected extreme root translation"),
            "expected detected wording when rebase disabled, got: {detected_msg}"
        );
        assert!(!detected_msg.contains("rebased"));

        let rebased_diag = CookDiagnostic::ExtremeTranslation {
            joint: Some(0),
            distance_m: 150_000.0,
            origin: [150_000.0, 0.0, 0.0],
        };
        let mut rebased_warnings = Vec::new();
        push_cook_diagnostics(
            0,
            Some("FarRun"),
            &[rebased_diag],
            true,
            &mut rebased_warnings,
        );
        let [
            ModelImportWarning::AnimationDiagnostic {
                message: rebased_msg,
                ..
            },
        ] = rebased_warnings.as_slice()
        else {
            panic!("expected one warning: {rebased_warnings:?}");
        };
        assert!(
            rebased_msg.contains("rebased extreme translation"),
            "expected rebased wording when rebase enabled with nonzero origin, got: {rebased_msg}"
        );
    }

    #[test]
    fn pclip_joint_indices_align_with_model_asset_dfs_preorder_and_multi_skin_palettes() {
        use nara_animation::SkeletalClipAsset;
        use nara_asset::{AssetSourcePath, model::ModelAsset};

        // Construct a multi-skin scene with non-DFS glTF node ordering AND a non-joint ancestor
        // (`Avatar` -> `Spacer` -> `RootJoint` -> `ChildJoint`, plus second skin on `CapeMesh`
        // referencing `[RootJoint, ChildJoint]`):
        //   glTF node 0: ChildJoint (child of 1, animated translation [0, 2, 0] -> [0, 3, 0])
        //   glTF node 1: RootJoint  (child of 2, animated translation [0, 1, 0] -> [0, 1, 2] -> WGPU [0, 1, -2])
        //   glTF node 2: Spacer     (child of 3, non-joint ancestor!)
        //   glTF node 3: Avatar     (root)
        //   glTF node 4: BodyMesh   (root, skin 0)
        //   glTF node 5: CapeMesh   (root, skin 1)
        let mut bin = Vec::new();
        // View 0: POSITION (36 B)
        for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 1: NORMAL (36 B)
        for n in [[0.0_f32, 0.0, 1.0]; 3] {
            bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 2: JOINTS_0 (12 B)
        bin.extend([0_u8, 1, 0, 0].repeat(3));
        // View 3: WEIGHTS_0 (48 B)
        for w in [[0.5_f32, 0.5, 0.0, 0.0]; 3] {
            bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 4: IBMs (2 * 64 = 128 B)
        for y in [-1.0_f32, -3.0] {
            let m = nara_core::Mat4::from_translation(Vec3::new(0.0, y, 0.0));
            bin.extend(m.to_cols_array().into_iter().flat_map(f32::to_le_bytes));
        }
        // View 5: times [0.0, 1.0] (8 B)
        for t in [0.0_f32, 1.0] {
            bin.extend(t.to_le_bytes());
        }
        // View 6: RootJoint translation (24 B): [0, 1, 0] -> [0, 1, 2] (WGPU [0, 1, -2])
        for p in [[0.0_f32, 1.0, 0.0], [0.0, 1.0, 2.0]] {
            bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
        }
        // View 7: ChildJoint translation (24 B): [0, 2, 0] -> [0, 3, 0]
        for p in [[0.0_f32, 2.0, 0.0], [0.0, 3.0, 0.0]] {
            bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
        }
        assert_eq!(bin.len(), 316);

        let json = br#"{
          "asset":{"version":"2.0"},
          "scene":0,
          "scenes":[{"nodes":[3,4,5]}],
          "nodes":[
            {"name":"ChildJoint","translation":[0,2,0]},
            {"name":"RootJoint","children":[0],"translation":[0,1,0]},
            {"name":"Spacer","children":[1],"translation":[0,0.5,0]},
            {"name":"Avatar","children":[2]},
            {"name":"BodyMesh","mesh":0,"skin":0},
            {"name":"CapeMesh","mesh":0,"skin":1}
          ],
          "skins":[
            {"name":"BodySkin","skeleton":3,"joints":[1,0],"inverseBindMatrices":4},
            {"name":"CapeSkin","joints":[1,0],"inverseBindMatrices":4}
          ],
          "meshes":[{"primitives":[{"attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}]}],
          "animations":[{
            "name":"MultiSkinMove",
            "samplers":[{"input":5,"output":6},{"input":5,"output":7}],
            "channels":[
              {"sampler":0,"target":{"node":1,"path":"translation"}},
              {"sampler":1,"target":{"node":0,"path":"translation"}}
            ]
          }],
          "buffers":[{"byteLength":316}],
          "bufferViews":[
            {"buffer":0,"byteOffset":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":36},
            {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
            {"buffer":0,"byteOffset":84,"byteLength":48},
            {"buffer":0,"byteOffset":132,"byteLength":128},
            {"buffer":0,"byteOffset":260,"byteLength":8},
            {"buffer":0,"byteOffset":268,"byteLength":24},
            {"buffer":0,"byteOffset":292,"byteLength":24}
          ],
          "accessors":[
            {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
            {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
            {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
            {"bufferView":4,"componentType":5126,"count":2,"type":"MAT4"},
            {"bufferView":5,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
            {"bufferView":6,"componentType":5126,"count":2,"type":"VEC3"},
            {"bufferView":7,"componentType":5126,"count":2,"type":"VEC3"}
          ]
        }"#;
        let bytes = glb(json, bin);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/multi_skin.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

        let report = crate::import_with_report(&bytes, &ctx).unwrap();
        let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
        let pclip_ref = model.typed_clips()[0].product;
        let pclip =
            SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone())
                .unwrap();

        // Compute DFS preorder directly from ModelAsset::nodes() (matching scene.nodes_preorder()).
        let nodes = model.nodes();
        let mut children = vec![Vec::<usize>::new(); nodes.len()];
        let mut roots = Vec::<usize>::new();
        for (row, node) in nodes.iter().enumerate() {
            match node.parent {
                Some(parent) => children[parent as usize].push(row),
                None => roots.push(row),
            }
        }
        let mut dfs_preorder = Vec::with_capacity(nodes.len());
        let mut stack = Vec::new();
        for &root in roots.iter().rev() {
            stack.push(root);
        }
        while let Some(row) = stack.pop() {
            dfs_preorder.push(row);
            for &child in children[row].iter().rev() {
                stack.push(child);
            }
        }
        let mut node_to_pclip_joint = HashMap::new();
        for (joint_idx, &node_row) in dfs_preorder.iter().enumerate() {
            node_to_pclip_joint.insert(node_row as u32, joint_idx);
        }

        assert_eq!(pclip.joint_count(), dfs_preorder.len());
        let dfs_names: Vec<&str> = dfs_preorder
            .iter()
            .map(|&row| nodes[row].name.as_str())
            .collect();
        assert_eq!(
            dfs_names,
            [
                "Avatar",
                "Spacer",
                "RootJoint",
                "ChildJoint",
                "BodyMesh",
                "CapeMesh"
            ]
        );

        // Verify every ModelSkin::joints() entry maps unambiguously into PCLIP DFS joint indices.
        let body_skin = nodes
            .iter()
            .find(|n| n.name == "BodyMesh")
            .unwrap()
            .skin
            .as_ref()
            .unwrap();
        let cape_skin = nodes
            .iter()
            .find(|n| n.name == "CapeMesh")
            .unwrap()
            .skin
            .as_ref()
            .unwrap();
        for skin in [body_skin, cape_skin] {
            for &node_row in &skin.joints {
                assert!(node_to_pclip_joint.contains_key(&node_row));
            }
        }
        let root_node_row = nodes.iter().position(|n| n.name == "RootJoint").unwrap() as u32;
        let child_node_row = nodes.iter().position(|n| n.name == "ChildJoint").unwrap() as u32;
        assert!(body_skin.joints.contains(&root_node_row));
        assert!(body_skin.joints.contains(&child_node_row));
        assert!(cape_skin.joints.contains(&root_node_row));
        assert!(cape_skin.joints.contains(&child_node_row));

        // Sample PCLIP using the ModelAsset DFS rest pose and assert exact animated joint values
        // at the mapped PCLIP indices for RootJoint and ChildJoint.
        let rest_transforms: Vec<prepose::Transform> = dfs_preorder
            .iter()
            .map(|&row| {
                let (s, r, t) = nodes[row].local_transform.to_scale_rotation_translation();
                prepose::Transform::new(t, r, s)
            })
            .collect();
        let rest_pose = prepose::LocalPose::from_transforms(&rest_transforms);
        let binding = prepose::ClipBinding::Identity {
            joint_count: pclip.joint_count(),
        };
        let mut posed = vec![afterpose::Transform::IDENTITY; pclip.joint_count()];
        pclip
            .sample_into_afterpose(1.0, binding.as_ref(), Some(rest_pose.as_ref()), &mut posed)
            .unwrap();

        let root_joint = node_to_pclip_joint[&root_node_row];
        let child_joint = node_to_pclip_joint[&child_node_row];
        assert!(
            (posed[root_joint].translation - Vec3::new(0.0, 1.0, -2.0)).length() < 1e-2,
            "expected RootJoint at WGPU (0, 1, -2), got {:?}",
            posed[root_joint].translation
        );
        assert!(
            (posed[child_joint].translation - Vec3::new(0.0, 3.0, 0.0)).length() < 1e-2,
            "expected ChildJoint at (0, 3, 0), got {:?}",
            posed[child_joint].translation
        );
    }

    #[test]
    fn non_ascending_sibling_children_preserve_scene_preorder_in_model_and_pclip() {
        use nara_animation::{CompiledSkinLayout, SkeletalClipAsset, SkinPoseBuffer3d};
        use nara_asset::{AssetSourcePath, model::ModelAsset};

        // Reproduces RiggedSimple.glb's non-ascending child order:
        // node 0: Root -> [1 (Armature)]
        // node 1: Armature -> [3 (Bone), 2 (Mesh)]  (non-ascending!)
        // node 2: Mesh (skinned with joints [3, 4])
        // node 3: Bone -> [4 (Bone.001)]
        // node 4: Bone.001 (ONLY node animated, translating +4m on +Y)
        // `scene.nodes_preorder()` is [0, 1, 3, 4, 2] so PCLIP track 3 is Bone.001 (NOT Bone!).
        let mut bin = Vec::new();
        for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for f in v {
                bin.extend(f.to_le_bytes());
            }
        }
        for n in [[0.0_f32, 0.0, 1.0]; 3] {
            for f in n {
                bin.extend(f.to_le_bytes());
            }
        }
        for j in [[0u8, 1, 0, 0]; 3] {
            bin.extend(j);
        }
        for w in [[0.5_f32, 0.5, 0.0, 0.0]; 3] {
            for f in w {
                bin.extend(f.to_le_bytes());
            }
        }
        let identity_mat: [f32; 16] = [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ];
        for _ in 0..2 {
            for f in identity_mat {
                bin.extend(f.to_le_bytes());
            }
        }
        for t in [0.0_f32, 1.0] {
            bin.extend(t.to_le_bytes());
        }
        for p in [[0.0_f32, 1.0, 0.0], [0.0, 5.0, 0.0]] {
            for f in p {
                bin.extend(f.to_le_bytes());
            }
        }
        assert_eq!(bin.len(), 292);

        let json = br#"{
          "asset":{"version":"2.0"},
          "scene":0,
          "scenes":[{"nodes":[0]}],
          "nodes":[
            {"name":"Root","children":[1]},
            {"name":"Armature","children":[3,2]},
            {"name":"Mesh","mesh":0,"skin":0},
            {"name":"Bone","children":[4],"translation":[0,0.5,0]},
            {"name":"Bone.001","translation":[0,1,0]}
          ],
          "meshes":[{
            "name":"SimpleMesh",
            "primitives":[{"attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}]
          }],
          "skins":[{"joints":[3,4],"inverseBindMatrices":4}],
          "animations":[{
            "name":"LiftTip",
            "samplers":[{"input":5,"interpolation":"LINEAR","output":6}],
            "channels":[{"sampler":0,"target":{"node":4,"path":"translation"}}]
          }],
          "buffers":[{"byteLength":292}],
          "bufferViews":[
            {"buffer":0,"byteOffset":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":36},
            {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
            {"buffer":0,"byteOffset":84,"byteLength":48},
            {"buffer":0,"byteOffset":132,"byteLength":128},
            {"buffer":0,"byteOffset":260,"byteLength":8},
            {"buffer":0,"byteOffset":268,"byteLength":24}
          ],
          "accessors":[
            {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
            {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
            {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
            {"bufferView":4,"componentType":5126,"count":2,"type":"MAT4"},
            {"bufferView":5,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
            {"bufferView":6,"componentType":5126,"count":2,"type":"VEC3"}
          ]
        }"#;
        let bytes = glb(json, bin);
        let meta = test_meta();
        let path = AssetSourcePath::new("characters/non_ascending_siblings.glb").unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

        let report = crate::import_with_report(&bytes, &ctx).unwrap();
        let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
        let names: Vec<&str> = model.nodes().iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["Root", "Armature", "Bone", "Bone.001", "Mesh"]);
        assert_eq!(model.nodes()[2].parent, Some(1));
        assert_eq!(model.nodes()[3].parent, Some(2));
        assert_eq!(model.nodes()[4].parent, Some(1));

        let mesh_skin = model.nodes()[4].skin.as_ref().unwrap();
        assert_eq!(mesh_skin.joints, [2, 3]);
        let skeleton = nara_asset::model::SkeletonAsset::from_cooked(
            &report.bundle.get(mesh_skin.skeleton).unwrap().bytes,
        )
        .unwrap();
        let pclip_ref = model.typed_clips()[0].product;
        let pclip =
            SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone())
                .unwrap();

        let layout = std::sync::Arc::new(
            CompiledSkinLayout::try_from_model_skin(&model, 0, &skeleton).unwrap(),
        );
        assert_eq!(layout.bone_count(), 5);
        for i in 0..5 {
            assert_eq!(layout.scene_node_to_dfs(i).unwrap().index(), i);
        }

        // Sample PCLIP into SkinPoseBuffer3d and verify Bone.001 (NOT Bone) moves.
        let mut buffer = SkinPoseBuffer3d::from_layout(std::sync::Arc::clone(&layout));
        let binding = layout.resolve_clip_binding(pclip.joint_count()).unwrap();
        buffer.sample_pclip(&pclip, 1.0, binding).unwrap();

        let bone_dfs = layout.scene_node_to_dfs(2).unwrap();
        let tip_dfs = layout.scene_node_to_dfs(3).unwrap();
        let bone_pos = buffer.pose().local(bone_dfs).translation;
        let tip_pos = buffer.pose().local(tip_dfs).translation;
        assert!(
            (bone_pos - Vec3::new(0.0, 0.5, 0.0)).length() < 1e-3,
            "Bone must remain at rest (0, 0.5, 0), got {bone_pos:?}"
        );
        assert!(
            (tip_pos - Vec3::new(0.0, 5.0, 0.0)).length() < 1e-2,
            "Bone.001 must receive animated translation (0, 5, 0), got {tip_pos:?}"
        );
    }
}
