//! Typed VRM character metadata, cooked `NCHR` v1 character rig emission, and native MToon
//! surface descriptors extracted from Baozi 0.3.1 scenes.

use std::collections::{BTreeMap, HashMap};

use afterpose::BoneId;
use afterpose_baozi::{
    HumanoidExtractConfig, LookAtExtractConfig, SkeletonConfig as AfterposeSkeletonConfig,
    SpringExtractConfig, TransformDecomposePolicy as AfterposeTransformPolicy, VrmDiagnostic,
    VrmDiagnosticKind, extract_humanoid_profile, extract_look_at, extract_node_constraints,
    extract_skeleton as extract_afterpose_skeleton, extract_spring_rig, vrm_bone_name_to_humanoid,
};
use baozi::{
    Scene,
    formats::gltf::material_source_index,
    scene::{
        Material, NodeId, ShadingModel, TextureRole, ToonOutlineWidthMode,
        vrm::{
            VrmAimAxis, VrmColliderShape, VrmConstraintKind, VrmExpression, VrmExpressionOverride,
            VrmHumanoid, VrmLookAtKind, VrmLookAtRange, VrmMaterialColorKind, VrmRollAxis,
            VrmSpecVersion,
        },
    },
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{
        CharacterExpression, CharacterExpressions, CharacterRigAsset, CharacterRigSpecVersion,
        CharacterSkeletonBone, ExpressionMaterialColorBind, ExpressionMaterialColorKind,
        ExpressionMorphTargetBind, ExpressionOverride, ExpressionTextureTransformBind, LookAtKind,
        LookAtRangeMap, LookAtRig, ModelNode, NodeConstraint as NaraNodeConstraint,
        NodeConstraintAimAxis, NodeConstraintKind, NodeConstraintRollAxis, SpringBoneRig,
        SpringChain, SpringCollider, SpringColliderGroup, SpringColliderShape, SpringJoint,
        UvTransform2d, encode_character_rig,
    },
};
use nara_core::EntityUuid;

use crate::{ModelImportWarning, appearance, name_counts};

/// Outline coordinate space authored on a `VRMC_materials_mtoon` material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MToonOutlineWidthMode {
    None,
    WorldCoordinates,
    ScreenCoordinates,
}

/// One typed MToon texture binding in Nara's converted `SceneSpace::WGPU` UV basis.
#[derive(Debug, Clone, PartialEq)]
pub struct MToonTextureBinding {
    pub image_index: usize,
    pub image_source_index: Option<u32>,
    pub uv_set: u32,
    pub uv_transform: UvTransform2d,
    /// Texture scale/strength (for example `shadingShiftTexture.scale`).
    pub scale: f32,
}

/// Typed `VRMC_materials_mtoon` parameters reported on [`crate::ModelImportReport`] alongside
/// native `ShadingModel3d::MToon` `NMAT` v1 cooking.
#[derive(Debug, Clone, PartialEq)]
pub struct MToonMaterialInfo {
    pub material_ordinal: usize,
    pub material_slot: String,
    pub name: String,
    pub shade_color: [f32; 3],
    pub shading_shift: f32,
    pub shading_toony: f32,
    pub gi_equalization: f32,
    pub matcap_color: [f32; 3],
    pub rim_color: [f32; 3],
    pub rim_fresnel_power: f32,
    pub rim_lift: f32,
    pub rim_lighting_mix: f32,
    pub outline_width_mode: MToonOutlineWidthMode,
    pub outline_width: f32,
    pub outline_color: [f32; 3],
    pub outline_lighting_mix: f32,
    pub transparent_with_z_write: bool,
    pub render_queue_offset: i32,
    pub uv_animation_scroll_x: f32,
    pub uv_animation_scroll_y: f32,
    pub uv_animation_rotation: f32,
    pub shade_color_texture: Option<MToonTextureBinding>,
    pub shading_shift_texture: Option<MToonTextureBinding>,
    pub matcap_texture: Option<MToonTextureBinding>,
    pub rim_texture: Option<MToonTextureBinding>,
    pub outline_width_texture: Option<MToonTextureBinding>,
    pub uv_animation_mask_texture: Option<MToonTextureBinding>,
}

/// One bone in the unified `parent < child` character skeleton built from `Scene::nodes_preorder`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VrmSkeletonBone {
    pub bone_index: u16,
    pub node_index: u32,
    pub entity_id: EntityUuid,
    pub name: String,
    pub parent_bone: Option<u16>,
}

/// Active or fallback collider volume in collider-node local coordinates (`SceneSpace::WGPU`).
#[derive(Debug, Clone, PartialEq)]
pub enum VrmColliderShapeMetadata {
    Sphere {
        offset: [f32; 3],
        radius: f32,
        inside: bool,
    },
    Capsule {
        offset: [f32; 3],
        tail: [f32; 3],
        radius: f32,
        inside: bool,
    },
    Plane {
        offset: [f32; 3],
        normal: [f32; 3],
    },
}

/// One SpringBone collider attached to a bone in the unified character skeleton.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmColliderMetadata {
    pub bone: u16,
    pub shape: VrmColliderShapeMetadata,
    pub extended_fallback: Option<VrmColliderShapeMetadata>,
}

/// Named group of collider indices referenced by SpringBone chains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VrmColliderGroupMetadata {
    pub name: Option<String>,
    pub colliders: Vec<u32>,
}

/// Simulation settings for one joint along a VRM SpringBone chain.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmSpringJointMetadata {
    pub bone: u16,
    pub hit_radius: f32,
    pub stiffness: f32,
    pub gravity_power: f32,
    pub gravity_dir: [f32; 3],
    pub drag_force: f32,
}

/// One normalized VRM 1.0 SpringBone chain (`N` joints -> `N - 1` segments, including synthesized
/// VRM 0.x `_vrm_tail` leaves).
#[derive(Debug, Clone, PartialEq)]
pub struct VrmSpringChainMetadata {
    pub name: Option<String>,
    pub center_bone: Option<u16>,
    pub collider_groups: Vec<u32>,
    pub joints: Vec<VrmSpringJointMetadata>,
}

/// SpringBone chains, colliders (including `VRMC_springBone_extended_collider`), and groups.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VrmSpringBoneMetadata {
    pub spec_version: String,
    pub colliders: Vec<VrmColliderMetadata>,
    pub collider_groups: Vec<VrmColliderGroupMetadata>,
    pub springs: Vec<VrmSpringChainMetadata>,
}

/// Rotation constraint kind in converted `SceneSpace::WGPU` local axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VrmConstraintKindMetadata {
    Roll(VrmRollAxis),
    Aim(VrmAimAxis),
    Rotation,
}

/// One `VRMC_node_constraint` binding aligned to the unified skeleton.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmNodeConstraintMetadata {
    pub bone: u16,
    pub source_bone: u16,
    pub weight: f32,
    pub kind: VrmConstraintKindMetadata,
}

/// Range mapping for VRM LookAt yaw/pitch saturation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VrmLookAtRangeMetadata {
    pub input_max_value: Option<f32>,
    pub output_scale: Option<f32>,
}

/// Normalized VRM LookAt settings in `SceneSpace::WGPU`.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmLookAtMetadata {
    pub offset_from_head_bone: Option<[f32; 3]>,
    pub first_person_bone: Option<u16>,
    pub kind: Option<VrmLookAtKind>,
    pub range_map_horizontal_inner: Option<VrmLookAtRangeMetadata>,
    pub range_map_horizontal_outer: Option<VrmLookAtRangeMetadata>,
    pub range_map_vertical_down: Option<VrmLookAtRangeMetadata>,
    pub range_map_vertical_up: Option<VrmLookAtRangeMetadata>,
}

/// Morph target weight bind driven by a VRM expression.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmMorphTargetBindMetadata {
    pub bone: u16,
    pub morph_index: u32,
    pub weight: f32,
}

/// Material color bind driven by a VRM expression.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmMaterialColorBindMetadata {
    pub material_ordinal: usize,
    pub kind: VrmMaterialColorKind,
    pub target_value: [f32; 4],
}

/// UV transform bind driven by a VRM expression (already UV-converted to `SceneSpace::WGPU`).
#[derive(Debug, Clone, PartialEq)]
pub struct VrmTextureTransformBindMetadata {
    pub material_ordinal: usize,
    pub scale: [f32; 2],
    pub offset: [f32; 2],
}

/// One preset or custom VRM expression definition.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmExpressionMetadata {
    pub morph_target_binds: Vec<VrmMorphTargetBindMetadata>,
    pub material_color_binds: Vec<VrmMaterialColorBindMetadata>,
    pub texture_transform_binds: Vec<VrmTextureTransformBindMetadata>,
    pub is_binary: bool,
    pub override_blink: VrmExpressionOverride,
    pub override_look_at: VrmExpressionOverride,
    pub override_mouth: VrmExpressionOverride,
}

/// Preset and custom VRM expression maps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VrmExpressionsMetadata {
    pub preset: BTreeMap<String, VrmExpressionMetadata>,
    pub custom: BTreeMap<String, VrmExpressionMetadata>,
}

/// Unified VRM character metadata aligned to a single `parent < child` skeleton built from
/// `Scene::nodes_preorder()`.
#[derive(Debug, Clone, PartialEq)]
pub struct VrmCharacterMetadata {
    pub spec_version: VrmSpecVersion,
    pub skeleton: Vec<VrmSkeletonBone>,
    /// VRM 1.0 humanoid bone names (from `VrmHumanoid::STANDARD_V1_BONES` and authored entries)
    /// mapped to indices in [`Self::skeleton`].
    pub humanoid_bones: BTreeMap<String, u16>,
    pub spring_bone: Option<VrmSpringBoneMetadata>,
    pub node_constraints: Vec<VrmNodeConstraintMetadata>,
    pub look_at: Option<VrmLookAtMetadata>,
    pub expressions: Option<VrmExpressionsMetadata>,
}

/// Extracts typed MToon material descriptors and texture bindings in converted `SceneSpace::WGPU`
/// UV space alongside native MToon `NMAT` v1 cooking.
pub(crate) fn extract_mtoon_materials(scene: &Scene, format: &str) -> Vec<MToonMaterialInfo> {
    let names = if format == "gltf" {
        name_counts(scene.materials_iter().filter_map(|(id, material)| {
            material_source_index(scene, id).and(material.name.as_deref())
        }))
    } else {
        HashMap::new()
    };

    let mut result = Vec::new();
    for (id, material) in scene.materials_iter() {
        if material.shading_model != ShadingModel::Toon && material.toon.is_none() {
            continue;
        }
        let Some(toon) = material.toon else {
            continue;
        };
        let source_index = material_source_index(scene, id);
        let material_ordinal = source_index.map_or(id.index(), |source| source as usize);
        let key = match (format, source_index) {
            ("gltf", Some(ordinal)) => {
                appearance::gltf_material_key(ordinal, material.name.as_deref(), &names)
            }
            ("gltf", None) => "material:gltf:default".into(),
            _ => format!("material:{format}:{material_ordinal}"),
        };
        let material_slot = appearance::material_slot_key(&key, source_index);

        let outline_width_mode = match toon.outline_width_mode {
            ToonOutlineWidthMode::WorldCoordinates => MToonOutlineWidthMode::WorldCoordinates,
            ToonOutlineWidthMode::ScreenCoordinates => MToonOutlineWidthMode::ScreenCoordinates,
            _ => MToonOutlineWidthMode::None,
        };

        result.push(MToonMaterialInfo {
            material_ordinal,
            material_slot,
            name: material.name.clone().unwrap_or_default(),
            shade_color: toon.shade_color,
            shading_shift: toon.shading_shift,
            shading_toony: toon.shading_toony,
            gi_equalization: toon.gi_equalization,
            matcap_color: toon.matcap_color,
            rim_color: toon.rim_color,
            rim_fresnel_power: toon.rim_fresnel_power,
            rim_lift: toon.rim_lift,
            rim_lighting_mix: toon.rim_lighting_mix,
            outline_width_mode,
            outline_width: toon.outline_width,
            outline_color: toon.outline_color,
            outline_lighting_mix: toon.outline_lighting_mix,
            transparent_with_z_write: toon.transparent_with_z_write,
            render_queue_offset: toon.render_queue_offset,
            uv_animation_scroll_x: toon.uv_animation_scroll_x,
            uv_animation_scroll_y: toon.uv_animation_scroll_y,
            uv_animation_rotation: toon.uv_animation_rotation,
            shade_color_texture: toon_texture(scene, material, TextureRole::ShadeColor),
            shading_shift_texture: toon_texture(scene, material, TextureRole::ShadingShift),
            matcap_texture: toon_texture(scene, material, TextureRole::Matcap),
            rim_texture: toon_texture(scene, material, TextureRole::Rim),
            outline_width_texture: toon_texture(scene, material, TextureRole::OutlineWidth),
            uv_animation_mask_texture: toon_texture(scene, material, TextureRole::UvAnimationMask),
        });
    }
    result
}

fn toon_texture(
    scene: &Scene,
    material: &Material,
    role: TextureRole,
) -> Option<MToonTextureBinding> {
    let binding = material
        .bindings
        .iter()
        .find(|binding| binding.role == role)?;
    let texture = &scene[binding.texture];
    let image = &scene[texture.image];
    Some(MToonTextureBinding {
        image_index: texture.image.index(),
        image_source_index: image.source_index,
        uv_set: binding.uv_set,
        uv_transform: appearance::uv_transform_from_baozi(binding.transform),
        scale: binding.strength,
    })
}

/// Builds a unified `parent < child` character skeleton via `afterpose-baozi`, validates VRM 1.0
/// Humanoid, SpringBone, NodeConstraint, and LookAt data against `afterpose`, encodes the cooked
/// `NCHR` v1 [`CharacterRigAsset`] product, and returns both metadata and the emitted product ref.
///
/// `scene` must already be conditioned into `SceneSpace::WGPU` (never re-conditioned here).
pub(crate) fn encode_character_rig_product(
    scene: &Scene,
    nodes: &[ModelNode],
    node_to_model: &[u32],
    ctx: &ImportContext<'_>,
    lenient: bool,
    products: &mut Vec<ImportedProduct>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<Option<(VrmCharacterMetadata, AssetProductRef)>, ImportError> {
    let Some(vrm) = &scene.vrm else {
        return Ok(None);
    };

    let mut skel_cfg = AfterposeSkeletonConfig::default();
    if lenient {
        skel_cfg.transform_policy = AfterposeTransformPolicy::Lossy {
            max_reconstruction_error: Some(1e-3),
        };
    }
    let ab_skel = extract_afterpose_skeleton(scene, &skel_cfg).map_err(ImportError::adapter)?;
    for lossy in &ab_skel.lossy_transforms {
        warnings.push(ModelImportWarning::CharacterRigDiagnostic {
            code: "nara.model.character_rig_lossy_transform",
            message: format!(
                "character rig bone {} ({:?}) required lossy TRS decomposition (max error {:.4e})",
                lossy.bone.0, lossy.name, lossy.max_matrix_error
            ),
        });
    }

    // Run `afterpose-baozi` runtime-simulation checks as diagnostics only so Baozi-valid VRM
    // rigs (for example, SpringBone chains skipping helper nodes or using `center == first_joint`)
    // always emit their `NCHR` v1 asset alongside structured warnings instead of aborting import.
    let mut vrm_diags = Vec::new();
    let humanoid_profile = match extract_humanoid_profile(
        scene,
        &ab_skel,
        &HumanoidExtractConfig {
            fallback_to_name_heuristics: false,
            require_vrm1: true,
        },
        &mut vrm_diags,
    ) {
        Ok(profile) => Some(profile),
        Err(error) => {
            warnings.push(ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_humanoid_diagnostic",
                message: format!("afterpose-baozi humanoid extraction warning: {error}"),
            });
            None
        }
    };

    if let Err(error) = extract_spring_rig(
        scene,
        &ab_skel,
        &SpringExtractConfig::default(),
        &mut vrm_diags,
    ) {
        warnings.push(ModelImportWarning::CharacterRigDiagnostic {
            code: "nara.model.character_rig_spring_diagnostic",
            message: format!("afterpose-baozi SpringBone extraction warning: {error}"),
        });
    }

    if let Err(error) = extract_node_constraints(scene, &ab_skel) {
        warnings.push(ModelImportWarning::CharacterRigDiagnostic {
            code: "nara.model.character_rig_constraint_diagnostic",
            message: format!("afterpose-baozi node constraint extraction warning: {error}"),
        });
    }

    if let Some(profile) = &humanoid_profile
        && let Err(error) = extract_look_at(
            scene,
            &ab_skel,
            profile,
            &LookAtExtractConfig::default(),
            &mut vrm_diags,
        )
    {
        warnings.push(ModelImportWarning::CharacterRigDiagnostic {
            code: "nara.model.character_rig_look_at_diagnostic",
            message: format!("afterpose-baozi LookAt extraction warning: {error}"),
        });
    }

    for diag in vrm_diags {
        warnings.push(vrm_diagnostic_warning(diag));
    }

    let mut skeleton = Vec::with_capacity(ab_skel.bone_to_node.len());
    for (idx, &node_id) in ab_skel.bone_to_node.iter().enumerate() {
        let bone_index = u16::try_from(idx).map_err(|_| {
            ImportError::adapter(format!(
                "VRM character skeleton exceeds u16 bone limit ({})",
                ab_skel.bone_to_node.len()
            ))
        })?;
        let scene_node = &scene[node_id];
        let parent_bone = ab_skel
            .skeleton
            .parent(BoneId(bone_index))
            .map(|parent| parent.0);
        debug_assert!(parent_bone.is_none_or(|p| p < bone_index));
        let model_node_index = *node_to_model.get(node_id.index()).ok_or_else(|| {
            ImportError::adapter(format!(
                "VRM node {node_id} missing from model node remapping table"
            ))
        })?;
        let model_node = nodes.get(model_node_index as usize).ok_or_else(|| {
            ImportError::adapter(format!(
                "VRM node {node_id} (model index {model_node_index}) missing from cooked model nodes"
            ))
        })?;
        skeleton.push(VrmSkeletonBone {
            bone_index,
            node_index: model_node_index,
            entity_id: model_node.id,
            name: scene_node.name.clone().unwrap_or_default(),
            parent_bone,
        });
    }

    let lookup_bone = |node_id: NodeId, context: &str| -> Result<u16, ImportError> {
        ab_skel.bone_of(node_id).map(|b| b.0).ok_or_else(|| {
            ImportError::adapter(format!(
                "VRM {context} references node {node_id} outside the scene hierarchy"
            ))
        })
    };

    let mut humanoid_bones = BTreeMap::new();
    for &bone_name in VrmHumanoid::STANDARD_V1_BONES {
        if let Some(node_id) = vrm.human_bone(bone_name) {
            let bone = lookup_bone(node_id, "humanoid bone")?;
            if let Some(profile) = &humanoid_profile
                && let Some(ap_bone) = vrm_bone_name_to_humanoid(bone_name)
            {
                debug_assert_eq!(profile.get(ap_bone), Some(BoneId(bone)));
            }
            humanoid_bones.insert(bone_name.to_owned(), bone);
        }
    }
    if let Some(humanoid) = vrm.avatar.as_ref().and_then(|a| a.humanoid.as_ref()) {
        for (name, bone) in &humanoid.human_bones {
            if !humanoid_bones.contains_key(name) {
                humanoid_bones.insert(name.clone(), lookup_bone(bone.node, "humanoid bone")?);
            }
        }
    }

    let spring_bone = vrm
        .spring_bone
        .as_ref()
        .map(|spring_bone| {
            let mut colliders = Vec::with_capacity(spring_bone.colliders.len());
            for collider in &spring_bone.colliders {
                let Some(shape) = convert_collider_shape(&collider.shape) else {
                    return Err(ImportError::adapter(format!(
                        "VRM collider on node {} has no supported shape",
                        collider.node
                    )));
                };
                colliders.push(VrmColliderMetadata {
                    bone: lookup_bone(collider.node, "spring collider")?,
                    shape,
                    extended_fallback: collider
                        .extended_fallback
                        .as_ref()
                        .and_then(convert_collider_shape),
                });
            }
            let collider_groups = spring_bone
                .collider_groups
                .iter()
                .map(|group| VrmColliderGroupMetadata {
                    name: group.name.clone(),
                    colliders: group.colliders.clone(),
                })
                .collect();
            let mut springs = Vec::with_capacity(spring_bone.springs.len());
            for spring in &spring_bone.springs {
                let center_bone = spring
                    .center
                    .map(|node_id| lookup_bone(node_id, "spring center"))
                    .transpose()?;
                let mut joints = Vec::with_capacity(spring.joints.len());
                for joint in &spring.joints {
                    joints.push(VrmSpringJointMetadata {
                        bone: lookup_bone(joint.node, "spring joint")?,
                        hit_radius: joint.hit_radius,
                        stiffness: joint.stiffness,
                        gravity_power: joint.gravity_power,
                        gravity_dir: joint.gravity_dir,
                        drag_force: joint.drag_force,
                    });
                }
                springs.push(VrmSpringChainMetadata {
                    name: spring.name.clone(),
                    center_bone,
                    collider_groups: spring.collider_groups.clone(),
                    joints,
                });
            }
            Ok::<_, ImportError>(VrmSpringBoneMetadata {
                spec_version: spring_bone.spec_version.clone(),
                colliders,
                collider_groups,
                springs,
            })
        })
        .transpose()?;

    let mut node_constraints = Vec::with_capacity(vrm.node_constraints.len());
    for binding in &vrm.node_constraints {
        let kind = match binding.constraint.kind {
            VrmConstraintKind::Roll(axis) => VrmConstraintKindMetadata::Roll(axis),
            VrmConstraintKind::Aim(axis) => VrmConstraintKindMetadata::Aim(axis),
            VrmConstraintKind::Rotation => VrmConstraintKindMetadata::Rotation,
            other => {
                return Err(ImportError::adapter(format!(
                    "unsupported VRM node constraint kind {other:?}"
                )));
            }
        };
        node_constraints.push(VrmNodeConstraintMetadata {
            bone: lookup_bone(binding.node, "node constraint target")?,
            source_bone: lookup_bone(binding.constraint.source, "node constraint source")?,
            weight: binding.constraint.weight,
            kind,
        });
    }

    let first_person_bone = vrm
        .avatar
        .as_ref()
        .and_then(|avatar| avatar.first_person.as_ref())
        .and_then(|fp| fp.first_person_bone)
        .map(|node_id| lookup_bone(node_id, "first-person bone"))
        .transpose()?;
    let look_at = vrm
        .avatar
        .as_ref()
        .and_then(|avatar| avatar.look_at.as_ref())
        .map(|look_at| VrmLookAtMetadata {
            offset_from_head_bone: look_at.offset_from_head_bone,
            first_person_bone,
            kind: look_at.kind,
            range_map_horizontal_inner: look_at.range_map_horizontal_inner.as_ref().map(range_map),
            range_map_horizontal_outer: look_at.range_map_horizontal_outer.as_ref().map(range_map),
            range_map_vertical_down: look_at.range_map_vertical_down.as_ref().map(range_map),
            range_map_vertical_up: look_at.range_map_vertical_up.as_ref().map(range_map),
        });

    let expressions = vrm
        .avatar
        .as_ref()
        .and_then(|avatar| avatar.expressions.as_ref())
        .map(|expressions| {
            let mut preset = BTreeMap::new();
            for (name, expression) in &expressions.preset {
                preset.insert(
                    name.clone(),
                    convert_expression(scene, expression, &lookup_bone)?,
                );
            }
            let mut custom = BTreeMap::new();
            for (name, expression) in &expressions.custom {
                custom.insert(
                    name.clone(),
                    convert_expression(scene, expression, &lookup_bone)?,
                );
            }
            Ok::<_, ImportError>(VrmExpressionsMetadata { preset, custom })
        })
        .transpose()?;

    let metadata = VrmCharacterMetadata {
        spec_version: vrm.spec_version,
        skeleton,
        humanoid_bones,
        spring_bone,
        node_constraints,
        look_at,
        expressions,
    };

    let rig_asset = build_character_rig_asset(&metadata, lenient, warnings)?;
    let nchr_bytes = encode_character_rig(&rig_asset).map_err(ImportError::adapter)?;
    let rig_ref = ctx.named_subproduct("character_rig:vrm")?;
    products.push(ImportedProduct::new(
        rig_ref,
        NpakEntryKind::CharacterRig,
        nchr_bytes,
        Vec::new(),
    ));

    Ok(Some((metadata, rig_ref)))
}

fn vrm_diagnostic_warning(diag: VrmDiagnostic) -> ModelImportWarning {
    match diag.kind {
        VrmDiagnosticKind::UnknownHumanoidBoneName(name) => {
            ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_unknown_humanoid_bone",
                message: format!("unknown VRM humanoid bone name {name:?}"),
            }
        }
        VrmDiagnosticKind::SkippedShortSpringChain {
            spring,
            name,
            joint_count,
        } => ModelImportWarning::CharacterRigDiagnostic {
            code: "nara.model.character_rig_short_spring_chain",
            message: format!(
                "skipped SpringBone chain {spring} ({name:?}) with only {joint_count} joint(s)"
            ),
        },
        VrmDiagnosticKind::LookAtUsingFirstPersonFallback(bone) => {
            ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_look_at_fallback",
                message: format!(
                    "VRM LookAt using first-person bone {} instead of humanoid head",
                    bone.0
                ),
            }
        }
        VrmDiagnosticKind::LookAtMissingReferenceBone => {
            ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_look_at_missing_reference",
                message: "VRM LookAt has neither humanoid head nor first-person bone".into(),
            }
        }
        other => ModelImportWarning::CharacterRigDiagnostic {
            code: "nara.model.character_rig_diagnostic",
            message: format!("afterpose-baozi VRM diagnostic: {other:?}"),
        },
    }
}

fn build_character_rig_asset(
    metadata: &VrmCharacterMetadata,
    lenient: bool,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<CharacterRigAsset, ImportError> {
    let spec_version = match metadata.spec_version {
        VrmSpecVersion::V0 => CharacterRigSpecVersion::Vrm0,
        VrmSpecVersion::V1 => CharacterRigSpecVersion::Vrm1,
        _ => CharacterRigSpecVersion::Generic,
    };

    let skeleton = metadata
        .skeleton
        .iter()
        .map(|bone| CharacterSkeletonBone {
            bone_index: bone.bone_index,
            node_index: bone.node_index,
            entity_id: bone.entity_id,
            name: bone.name.clone(),
            parent_bone: bone.parent_bone,
        })
        .collect();

    let spring_bone = metadata.spring_bone.as_ref().map(|spring| {
        let colliders = spring
            .colliders
            .iter()
            .map(|c| SpringCollider {
                bone: c.bone,
                shape: to_nchr_collider_shape(&c.shape),
                extended_fallback: c.extended_fallback.as_ref().map(to_nchr_collider_shape),
            })
            .collect();
        let collider_groups = spring
            .collider_groups
            .iter()
            .map(|g| SpringColliderGroup {
                name: g.name.clone(),
                colliders: g.colliders.clone(),
            })
            .collect();
        let springs = spring
            .springs
            .iter()
            .map(|chain| SpringChain {
                name: chain.name.clone(),
                center_bone: chain.center_bone,
                collider_groups: chain.collider_groups.clone(),
                joints: chain
                    .joints
                    .iter()
                    .map(|j| {
                        let drag_force = if lenient && !(0.0..=1.0).contains(&j.drag_force) {
                            let clamped = j.drag_force.clamp(0.0, 1.0);
                            warnings.push(ModelImportWarning::CharacterRigDiagnostic {
                                code: "nara.model.character_rig_clamped_drag_force",
                                message: format!(
                                    "clamped SpringBone joint {} dragForce from {} to {}",
                                    j.bone, j.drag_force, clamped
                                ),
                            });
                            clamped
                        } else {
                            j.drag_force
                        };
                        SpringJoint {
                            bone: j.bone,
                            hit_radius: j.hit_radius,
                            stiffness: j.stiffness,
                            gravity_power: j.gravity_power,
                            gravity_dir: j.gravity_dir,
                            drag_force,
                        }
                    })
                    .collect(),
            })
            .collect();
        SpringBoneRig {
            spec_version: spring.spec_version.clone(),
            colliders,
            collider_groups,
            springs,
        }
    });

    let mut node_constraints = Vec::with_capacity(metadata.node_constraints.len());
    for c in &metadata.node_constraints {
        let kind = match c.kind {
            VrmConstraintKindMetadata::Roll(axis) => NodeConstraintKind::Roll(match axis {
                VrmRollAxis::X => NodeConstraintRollAxis::X,
                VrmRollAxis::Y => NodeConstraintRollAxis::Y,
                VrmRollAxis::Z => NodeConstraintRollAxis::Z,
                other => {
                    return Err(ImportError::adapter(format!(
                        "unsupported VRM roll constraint axis {other:?}"
                    )));
                }
            }),
            VrmConstraintKindMetadata::Aim(axis) => NodeConstraintKind::Aim(match axis {
                VrmAimAxis::PositiveX => NodeConstraintAimAxis::PositiveX,
                VrmAimAxis::NegativeX => NodeConstraintAimAxis::NegativeX,
                VrmAimAxis::PositiveY => NodeConstraintAimAxis::PositiveY,
                VrmAimAxis::NegativeY => NodeConstraintAimAxis::NegativeY,
                VrmAimAxis::PositiveZ => NodeConstraintAimAxis::PositiveZ,
                VrmAimAxis::NegativeZ => NodeConstraintAimAxis::NegativeZ,
                other => {
                    return Err(ImportError::adapter(format!(
                        "unsupported VRM aim constraint axis {other:?}"
                    )));
                }
            }),
            VrmConstraintKindMetadata::Rotation => NodeConstraintKind::Rotation,
        };
        node_constraints.push(NaraNodeConstraint {
            bone: c.bone,
            source_bone: c.source_bone,
            weight: c.weight,
            kind,
        });
    }

    let look_at = metadata
        .look_at
        .as_ref()
        .map(|la| -> Result<LookAtRig, ImportError> {
            let kind = la
                .kind
                .map(|kind| match kind {
                    VrmLookAtKind::Bone => Ok(LookAtKind::Bone),
                    VrmLookAtKind::Expression => Ok(LookAtKind::Expression),
                    other => Err(ImportError::adapter(format!(
                        "unsupported VRM LookAt kind {other:?}"
                    ))),
                })
                .transpose()?;
            Ok(LookAtRig {
                offset_from_head_bone: la.offset_from_head_bone,
                first_person_bone: la.first_person_bone,
                kind,
                range_map_horizontal_inner: la.range_map_horizontal_inner.map(to_nchr_range_map),
                range_map_horizontal_outer: la.range_map_horizontal_outer.map(to_nchr_range_map),
                range_map_vertical_down: la.range_map_vertical_down.map(to_nchr_range_map),
                range_map_vertical_up: la.range_map_vertical_up.map(to_nchr_range_map),
            })
        })
        .transpose()?;

    let expressions = metadata
        .expressions
        .as_ref()
        .map(|exprs| -> Result<CharacterExpressions, ImportError> {
            let mut preset = BTreeMap::new();
            for (name, expr) in &exprs.preset {
                preset.insert(name.clone(), to_nchr_expression(expr)?);
            }
            let mut custom = BTreeMap::new();
            for (name, expr) in &exprs.custom {
                custom.insert(name.clone(), to_nchr_expression(expr)?);
            }
            Ok(CharacterExpressions { preset, custom })
        })
        .transpose()?;

    CharacterRigAsset {
        spec_version,
        skeleton,
        humanoid_bones: metadata.humanoid_bones.clone(),
        spring_bone,
        node_constraints,
        look_at,
        expressions,
    }
    .validated()
    .map_err(ImportError::adapter)
}

fn to_nchr_collider_shape(shape: &VrmColliderShapeMetadata) -> SpringColliderShape {
    match *shape {
        VrmColliderShapeMetadata::Sphere {
            offset,
            radius,
            inside: false,
        } => SpringColliderShape::Sphere { offset, radius },
        VrmColliderShapeMetadata::Sphere {
            offset,
            radius,
            inside: true,
        } => SpringColliderShape::SphereInside { offset, radius },
        VrmColliderShapeMetadata::Capsule {
            offset,
            tail,
            radius,
            inside: false,
        } => SpringColliderShape::Capsule {
            offset,
            tail,
            radius,
        },
        VrmColliderShapeMetadata::Capsule {
            offset,
            tail,
            radius,
            inside: true,
        } => SpringColliderShape::CapsuleInside {
            offset,
            tail,
            radius,
        },
        VrmColliderShapeMetadata::Plane { offset, normal } => {
            SpringColliderShape::Plane { offset, normal }
        }
    }
}

fn to_nchr_range_map(range: VrmLookAtRangeMetadata) -> LookAtRangeMap {
    LookAtRangeMap {
        input_max_value: range.input_max_value,
        output_scale: range.output_scale,
    }
}

fn to_nchr_override(value: VrmExpressionOverride) -> Result<ExpressionOverride, ImportError> {
    match value {
        VrmExpressionOverride::None => Ok(ExpressionOverride::None),
        VrmExpressionOverride::Block => Ok(ExpressionOverride::Block),
        VrmExpressionOverride::Blend => Ok(ExpressionOverride::Blend),
        other => Err(ImportError::adapter(format!(
            "unsupported VRM expression override mode {other:?}"
        ))),
    }
}

fn to_nchr_expression(expr: &VrmExpressionMetadata) -> Result<CharacterExpression, ImportError> {
    let morph_target_binds = expr
        .morph_target_binds
        .iter()
        .map(|b| ExpressionMorphTargetBind {
            bone: b.bone,
            morph_index: b.morph_index,
            weight: b.weight,
        })
        .collect();
    let mut material_color_binds = Vec::with_capacity(expr.material_color_binds.len());
    for bind in &expr.material_color_binds {
        let material_ordinal =
            u32::try_from(bind.material_ordinal).map_err(ImportError::adapter)?;
        let kind = match bind.kind {
            VrmMaterialColorKind::Color => ExpressionMaterialColorKind::Color,
            VrmMaterialColorKind::EmissionColor => ExpressionMaterialColorKind::EmissionColor,
            VrmMaterialColorKind::ShadeColor => ExpressionMaterialColorKind::ShadeColor,
            VrmMaterialColorKind::MatcapColor => ExpressionMaterialColorKind::MatcapColor,
            VrmMaterialColorKind::RimColor => ExpressionMaterialColorKind::RimColor,
            VrmMaterialColorKind::OutlineColor => ExpressionMaterialColorKind::OutlineColor,
            other => {
                return Err(ImportError::adapter(format!(
                    "unsupported VRM expression material color kind {other:?}"
                )));
            }
        };
        material_color_binds.push(ExpressionMaterialColorBind {
            material_ordinal,
            kind,
            target_value: bind.target_value,
        });
    }
    let mut texture_transform_binds = Vec::with_capacity(expr.texture_transform_binds.len());
    for bind in &expr.texture_transform_binds {
        let material_ordinal =
            u32::try_from(bind.material_ordinal).map_err(ImportError::adapter)?;
        texture_transform_binds.push(ExpressionTextureTransformBind {
            material_ordinal,
            scale: bind.scale,
            offset: bind.offset,
        });
    }
    Ok(CharacterExpression {
        morph_target_binds,
        material_color_binds,
        texture_transform_binds,
        is_binary: expr.is_binary,
        override_blink: to_nchr_override(expr.override_blink)?,
        override_look_at: to_nchr_override(expr.override_look_at)?,
        override_mouth: to_nchr_override(expr.override_mouth)?,
    })
}

fn convert_collider_shape(shape: &VrmColliderShape) -> Option<VrmColliderShapeMetadata> {
    if let Some(sphere) = &shape.sphere {
        Some(VrmColliderShapeMetadata::Sphere {
            offset: sphere.offset,
            radius: sphere.radius,
            inside: sphere.inside,
        })
    } else if let Some(capsule) = &shape.capsule {
        Some(VrmColliderShapeMetadata::Capsule {
            offset: capsule.offset,
            tail: capsule.tail,
            radius: capsule.radius,
            inside: capsule.inside,
        })
    } else {
        shape
            .plane
            .as_ref()
            .map(|plane| VrmColliderShapeMetadata::Plane {
                offset: plane.offset,
                normal: plane.normal,
            })
    }
}

fn range_map(range: &VrmLookAtRange) -> VrmLookAtRangeMetadata {
    VrmLookAtRangeMetadata {
        input_max_value: range.input_max_value,
        output_scale: range.output_scale,
    }
}

fn convert_expression(
    scene: &Scene,
    expression: &VrmExpression,
    lookup_bone: &impl Fn(NodeId, &str) -> Result<u16, ImportError>,
) -> Result<VrmExpressionMetadata, ImportError> {
    let mut morph_target_binds = Vec::with_capacity(expression.morph_target_binds.len());
    for bind in &expression.morph_target_binds {
        morph_target_binds.push(VrmMorphTargetBindMetadata {
            bone: lookup_bone(bind.node, "expression morph bind")?,
            morph_index: bind.index,
            weight: bind.weight,
        });
    }
    let material_color_binds = expression
        .material_color_binds
        .iter()
        .map(|bind| VrmMaterialColorBindMetadata {
            material_ordinal: material_source_index(scene, bind.material)
                .map_or(bind.material.index(), |ordinal| ordinal as usize),
            kind: bind.kind,
            target_value: bind.target_value,
        })
        .collect();
    let texture_transform_binds = expression
        .texture_transform_binds
        .iter()
        .map(|bind| VrmTextureTransformBindMetadata {
            material_ordinal: material_source_index(scene, bind.material)
                .map_or(bind.material.index(), |ordinal| ordinal as usize),
            scale: bind.scale,
            offset: bind.offset,
        })
        .collect();
    Ok(VrmExpressionMetadata {
        morph_target_binds,
        material_color_binds,
        texture_transform_binds,
        is_binary: expression.is_binary,
        override_blink: expression.override_blink,
        override_look_at: expression.override_look_at,
        override_mouth: expression.override_mouth,
    })
}

#[cfg(test)]
mod tests;
