//! Typed VRM character metadata and MToon surface descriptors extracted from Baozi 0.3 scenes.

use std::collections::{BTreeMap, HashMap};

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
    ImportError,
    model::{ModelNode, UvTransform2d},
};
use nara_core::EntityUuid;

use crate::{appearance, name_counts};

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

/// Typed `VRMC_materials_mtoon` parameters preserved on [`crate::ModelImportReport`] before
/// optional PBR fallback degradation.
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

/// Extracts typed MToon material descriptors and texture bindings after `ConvertSpace::wgpu()`
/// and before optional PBR fallback degradation strips `material.toon` and MToon bindings.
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

/// Builds a unified `parent < child` character skeleton from `Scene::nodes_preorder()` and aligns
/// all normalized VRM 1.0 avatar, SpringBone, constraint, LookAt, and expression metadata to it.
pub(crate) fn extract_character_metadata(
    scene: &Scene,
    nodes: &[ModelNode],
) -> Result<Option<VrmCharacterMetadata>, ImportError> {
    let Some(vrm) = &scene.vrm else {
        return Ok(None);
    };

    let order = scene.nodes_preorder();
    let mut bone_of_node = HashMap::with_capacity(order.len());
    let mut skeleton = Vec::with_capacity(order.len());
    for (idx, &node_id) in order.iter().enumerate() {
        let bone_index = u16::try_from(idx).map_err(|_| {
            ImportError::adapter(format!(
                "VRM character skeleton exceeds u16 bone limit ({})",
                order.len()
            ))
        })?;
        let scene_node = &scene[node_id];
        let parent_bone = scene_node
            .parent
            .and_then(|parent| bone_of_node.get(&parent).copied());
        debug_assert!(parent_bone.is_none_or(|p| p < bone_index));
        let model_node = nodes.get(node_id.index()).ok_or_else(|| {
            ImportError::adapter(format!(
                "VRM node {node_id} missing from cooked model nodes"
            ))
        })?;
        bone_of_node.insert(node_id, bone_index);
        skeleton.push(VrmSkeletonBone {
            bone_index,
            node_index: node_id.0,
            entity_id: model_node.id,
            name: scene_node.name.clone().unwrap_or_default(),
            parent_bone,
        });
    }

    let lookup_bone = |node_id: NodeId, context: &str| -> Result<u16, ImportError> {
        bone_of_node.get(&node_id).copied().ok_or_else(|| {
            ImportError::adapter(format!(
                "VRM {context} references node {node_id} outside the scene hierarchy"
            ))
        })
    };

    let mut humanoid_bones = BTreeMap::new();
    for &bone_name in VrmHumanoid::STANDARD_V1_BONES {
        if let Some(node_id) = vrm.human_bone(bone_name) {
            humanoid_bones.insert(bone_name.to_owned(), lookup_bone(node_id, "humanoid bone")?);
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

    Ok(Some(VrmCharacterMetadata {
        spec_version: vrm.spec_version,
        skeleton,
        humanoid_bones,
        spring_bone,
        node_constraints,
        look_at,
        expressions,
    }))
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
