use super::{
    diagnostics::{diagnose, push_cook_diagnostics},
    sampling::normalize_raw_clip_sampling,
};
use crate::ModelImportWarning;
use baozi::{Scene, scene::MeshInstanceId};
use nara_asset::ImportError;
use prepose::ValidationLimits as PreposeValidationLimits;
use prepose_baozi::{
    ClipExtractConfig, ExtractedClip, ExtractedSkeleton, PointerPolicy, ScalarChannelBinding,
    SkeletonConfig as PreposeSkeletonConfig, TransformDecomposePolicy as PreposeTransformPolicy,
    extract_clip as extract_prepose_clip, extract_clips as extract_prepose_clips,
    extract_skeleton as extract_prepose_skeleton,
};
use prepose_cook::{
    BonePrecisionPreset, CookConfig, PrecisionOutcome, RawKeyframeTrack, RawScalarTrack,
    cook as cook_skeletal_clip,
};
use std::collections::{HashMap, HashSet};

pub(super) fn extract_skeleton(
    scene: &Scene,
    lenient: bool,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<ExtractedSkeleton, ImportError> {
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
    Ok(pb_skeleton)
}

pub(super) fn extract_clips(
    scene: &Scene,
    pb_skeleton: &ExtractedSkeleton,
) -> Result<Vec<ExtractedClip>, ImportError> {
    let clip_cfg = skeletal_clip_extract_config();
    let mut extracted_clips =
        extract_prepose_clips(scene, pb_skeleton, &clip_cfg).map_err(ImportError::adapter)?;
    let morph_layout = CanonicalMorphLayout::from_scene(scene)?;
    for clip in &mut extracted_clips {
        morph_layout.prepare(clip)?;
    }
    Ok(extracted_clips)
}

pub(super) struct SkeletalCook {
    skeleton: ExtractedSkeleton,
    config: CookConfig,
    extraction: ClipExtractConfig,
    morph_layout: CanonicalMorphLayout,
}

impl SkeletalCook {
    pub(super) fn new(
        scene: &Scene,
        lenient: bool,
        warnings: &mut Vec<ModelImportWarning>,
    ) -> Result<Self, ImportError> {
        let skeleton = extract_skeleton(scene, lenient, warnings)?;
        Ok(Self {
            config: build_skeletal_cook_config(scene, &skeleton),
            skeleton,
            extraction: skeletal_clip_extract_config(),
            morph_layout: CanonicalMorphLayout::from_scene(scene)?,
        })
    }

    pub(super) fn cook(
        &self,
        scene: &Scene,
        index: usize,
        warnings: &mut Vec<ModelImportWarning>,
    ) -> Result<Vec<u8>, ImportError> {
        let mut extracted = extract_prepose_clip(scene, &self.skeleton, index, &self.extraction)
            .map_err(ImportError::adapter)?;
        self.morph_layout.prepare(&mut extracted)?;
        diagnose(&self.skeleton, &extracted, warnings);
        let cook_report = cook_skeletal_clip(&self.skeleton.raw, &extracted.raw, &self.config)
            .map_err(ImportError::adapter)?;
        if cook_report.precision_outcome != PrecisionOutcome::Certified {
            warnings.push(ModelImportWarning::AnimationDiagnostic {
                clip_index: index,
                clip_name: extracted.name.clone(),
                code: "nara.model.skeletal_clip_precision_exceeded",
                message: format!(
                    "skeletal clip {:?} exceeded quantization budget (max {:.3} mm, p99 {:.3} mm, ratio {:.2}x)",
                    extracted.name,
                    cook_report.max_bone_error_mm(),
                    cook_report.p99_bone_error_mm(),
                    cook_report.max_normalized_error_ratio,
                ),
            });
        }
        push_cook_diagnostics(
            index,
            extracted.name.as_deref(),
            &cook_report.diagnostics,
            self.config.rebase_extreme_translations,
            warnings,
        );
        Ok(cook_report.bytes)
    }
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
        // A mesh can be instanced many times. Bound the expanded layout before
        // allocating a scalar entry per instance and morph target.
        let target_count = |instance: &baozi::scene::MeshInstance| {
            let mesh = &scene[instance.mesh];
            mesh.morph_targets
                .len()
                .max(mesh.default_morph_weights.len())
                .max(instance.morph_weights.as_ref().map_or(0, Vec::len))
        };
        let total = scene
            .mesh_instances
            .iter()
            .map(target_count)
            .fold(0, usize::saturating_add);
        let max_scalars = usize::from(PreposeValidationLimits::default().max_scalars);
        if total > max_scalars {
            return Err(ImportError::adapter(format!(
                "model morph target count {total} exceeds PCLIP scalar track limit {max_scalars}"
            )));
        }
        let mut slot_of = HashMap::with_capacity(total);
        let mut rest_weights = Vec::with_capacity(total);
        for (instance_idx, instance) in scene.mesh_instances.iter().enumerate() {
            let instance_id =
                MeshInstanceId::new(u32::try_from(instance_idx).map_err(ImportError::adapter)?);
            let mesh = &scene[instance.mesh];
            for target in 0..target_count(instance) {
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
        Ok(Self {
            slot_of,
            rest_weights,
        })
    }

    fn prepare(&self, clip: &mut ExtractedClip) -> Result<(), ImportError> {
        self.remap_clip(clip)?;
        normalize_raw_clip_sampling(&mut clip.raw)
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

fn skeletal_clip_extract_config() -> ClipExtractConfig {
    ClipExtractConfig {
        // Non-skeletal KHR_animation_pointer channels are handled outside PCLIP.
        pointer_policy: PointerPolicy::Ignore,
        ..ClipExtractConfig::default()
    }
}

pub(super) fn build_skeletal_cook_config(
    scene: &Scene,
    skeleton: &ExtractedSkeleton,
) -> CookConfig {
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

#[test]
fn repeated_mesh_instances_share_the_model_scalar_budget() {
    use baozi::scene::{LogicalMesh, Node};
    let mut scene = Scene::new();
    let node = scene.add_root_node(Node::new());
    let mut mesh = LogicalMesh::default();
    let max = usize::from(PreposeValidationLimits::default().max_scalars);
    mesh.default_morph_weights.resize(max / 2 + 1, 0.0);
    let mesh = scene.add_mesh(mesh);
    scene.add_mesh_instance(node, mesh).unwrap();
    assert!(CanonicalMorphLayout::from_scene(&scene).is_ok());
    scene.add_mesh_instance(node, mesh).unwrap();
    let Err(error) = CanonicalMorphLayout::from_scene(&scene) else {
        panic!("expected a scalar limit error")
    };
    assert!(
        error
            .to_string()
            .contains("exceeds PCLIP scalar track limit")
    );
}
