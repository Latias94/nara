//! Rig topology, model binding, and per-section semantic checks.
use super::super::ModelAsset;
use super::*;
use std::collections::HashSet;

/// Validation failure for a [`CharacterRigAsset`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CharacterRigError {
    #[error("character rig skeleton bone count {0} must be between 1 and {MAX_SKELETON_JOINTS}")]
    InvalidSkeletonCount(usize),
    #[error(
        "character skeleton bone at slot {index} has mismatched bone_index {bone_index} or non-topological parent"
    )]
    InvalidBoneOrder { index: usize, bone_index: u16 },
    #[error("character skeleton contains duplicate entity UUID {0}")]
    DuplicateBoneEntity(EntityUuid),
    #[error("character rig {context} bone index {bone} is out of range ({skeleton_len} bones)")]
    BoneOutOfRange {
        context: &'static str,
        bone: u16,
        skeleton_len: usize,
    },
    #[error("character rig {context} name is empty or exceeds {MAX_NAME_BYTES} bytes")]
    InvalidName { context: &'static str },
    #[error("character rig {context} exceeds its maximum record count ({limit})")]
    TooManyRecords { context: &'static str, limit: usize },
    #[error("character rig {context} has an invalid numeric parameter")]
    InvalidParameter { context: &'static str },
    #[error("spring collider group {group} references out-of-range collider {collider}")]
    ColliderOutOfRange { group: usize, collider: u32 },
    #[error("spring chain {chain} references out-of-range collider group {group}")]
    ColliderGroupOutOfRange { chain: usize, group: u32 },
    #[error("spring chain {chain} must contain at least one joint")]
    EmptySpringChain { chain: usize },
    #[error(
        "character rig bone {bone} references out-of-range model node {node_index} ({model_nodes} nodes)"
    )]
    ModelNodeOutOfRange {
        bone: u16,
        node_index: u32,
        model_nodes: usize,
    },
    #[error(
        "character rig bone {bone} entity {rig_entity} does not match model node {node_index} entity {model_entity}"
    )]
    ModelNodeEntityMismatch {
        bone: u16,
        node_index: u32,
        rig_entity: EntityUuid,
        model_entity: EntityUuid,
    },
    #[error(
        "character rig bone {bone} parent {rig_parent:?} does not match model node {node_index} parent {model_parent:?}"
    )]
    ModelParentMismatch {
        bone: u16,
        node_index: u32,
        rig_parent: Option<u32>,
        model_parent: Option<u32>,
    },
}

impl CharacterRigAsset {
    /// Validates the rig and returns `self` when all topological, index, and numeric invariants hold.
    pub fn validated(self) -> Result<Self, CharacterRigError> {
        self.validate()?;
        Ok(self)
    }

    /// Validates skeleton topological order (`parent < child`), unique entity IDs, bone/collider
    /// index bounds, and finite numeric ranges across all subsystems.
    pub fn validate(&self) -> Result<(), CharacterRigError> {
        let bone_count = self.skeleton.len();
        if !(1..=MAX_SKELETON_JOINTS).contains(&bone_count) {
            return Err(CharacterRigError::InvalidSkeletonCount(bone_count));
        }
        let mut seen_ids = HashSet::with_capacity(bone_count);
        for (index, bone) in self.skeleton.iter().enumerate() {
            if usize::from(bone.bone_index) != index
                || bone
                    .parent_bone
                    .is_some_and(|parent| parent >= bone.bone_index)
            {
                return Err(CharacterRigError::InvalidBoneOrder {
                    index,
                    bone_index: bone.bone_index,
                });
            }
            if bone.name.len() > MAX_NAME_BYTES {
                return Err(CharacterRigError::InvalidName {
                    context: "skeleton bone",
                });
            }
            if !seen_ids.insert(bone.entity_id) {
                return Err(CharacterRigError::DuplicateBoneEntity(bone.entity_id));
            }
        }

        let check_bone = |bone: u16, context: &'static str| -> Result<(), CharacterRigError> {
            if usize::from(bone) >= bone_count {
                return Err(CharacterRigError::BoneOutOfRange {
                    context,
                    bone,
                    skeleton_len: bone_count,
                });
            }
            Ok(())
        };

        if self.humanoid_bones.len() > MAX_HUMANOID_BONES {
            return Err(CharacterRigError::TooManyRecords {
                context: "humanoid bones",
                limit: MAX_HUMANOID_BONES,
            });
        }
        for (name, &bone) in &self.humanoid_bones {
            if name.is_empty() || name.len() > MAX_NAME_BYTES {
                return Err(CharacterRigError::InvalidName {
                    context: "humanoid bone",
                });
            }
            check_bone(bone, "humanoid bone")?;
        }

        if self.node_constraints.len() > MAX_NODE_CONSTRAINTS {
            return Err(CharacterRigError::TooManyRecords {
                context: "node constraints",
                limit: MAX_NODE_CONSTRAINTS,
            });
        }
        for constraint in &self.node_constraints {
            check_bone(constraint.bone, "node constraint target")?;
            check_bone(constraint.source_bone, "node constraint source")?;
            if !(0.0..=1.0).contains(&constraint.weight) {
                return Err(CharacterRigError::InvalidParameter {
                    context: "node constraint weight",
                });
            }
        }

        if let Some(spring_bone) = &self.spring_bone {
            validate_spring_bone(spring_bone, &check_bone)?;
        }

        if let Some(look_at) = &self.look_at {
            validate_look_at(look_at, &check_bone)?;
        }

        if let Some(expressions) = &self.expressions {
            validate_expressions(expressions, &check_bone)?;
        }

        Ok(())
    }

    /// Validates that every bone in this character rig binds to an in-bounds node of `model` with
    /// matching [`EntityUuid`] and parent hierarchy.
    pub fn validate_against_model(&self, model: &ModelAsset) -> Result<(), CharacterRigError> {
        self.validate()?;
        let nodes = model.nodes();
        for bone in &self.skeleton {
            let Some(model_node) = nodes.get(bone.node_index as usize) else {
                return Err(CharacterRigError::ModelNodeOutOfRange {
                    bone: bone.bone_index,
                    node_index: bone.node_index,
                    model_nodes: nodes.len(),
                });
            };
            if model_node.id != bone.entity_id {
                return Err(CharacterRigError::ModelNodeEntityMismatch {
                    bone: bone.bone_index,
                    node_index: bone.node_index,
                    rig_entity: bone.entity_id,
                    model_entity: model_node.id,
                });
            }
            let expected_parent = bone
                .parent_bone
                .map(|parent_bone| self.skeleton[usize::from(parent_bone)].node_index);
            if model_node.parent != expected_parent {
                return Err(CharacterRigError::ModelParentMismatch {
                    bone: bone.bone_index,
                    node_index: bone.node_index,
                    rig_parent: expected_parent,
                    model_parent: model_node.parent,
                });
            }
        }
        Ok(())
    }
}

fn validate_spring_bone(
    spring_bone: &SpringBoneRig,
    check_bone: &impl Fn(u16, &'static str) -> Result<(), CharacterRigError>,
) -> Result<(), CharacterRigError> {
    if spring_bone.spec_version.len() > MAX_NAME_BYTES {
        return Err(CharacterRigError::InvalidName {
            context: "spring bone spec version",
        });
    }
    if spring_bone.colliders.len() > MAX_COLLIDERS {
        return Err(CharacterRigError::TooManyRecords {
            context: "spring colliders",
            limit: MAX_COLLIDERS,
        });
    }
    for collider in &spring_bone.colliders {
        check_bone(collider.bone, "spring collider")?;
        validate_collider_shape(collider.shape)?;
        if let Some(fallback) = collider.extended_fallback {
            validate_collider_shape(fallback)?;
        }
    }
    if spring_bone.collider_groups.len() > MAX_COLLIDER_GROUPS {
        return Err(CharacterRigError::TooManyRecords {
            context: "spring collider groups",
            limit: MAX_COLLIDER_GROUPS,
        });
    }
    for (group_index, group) in spring_bone.collider_groups.iter().enumerate() {
        if group
            .name
            .as_ref()
            .is_some_and(|n| n.len() > MAX_NAME_BYTES)
        {
            return Err(CharacterRigError::InvalidName {
                context: "spring collider group",
            });
        }
        if group.colliders.len() > MAX_GROUP_COLLIDERS {
            return Err(CharacterRigError::TooManyRecords {
                context: "spring collider group entries",
                limit: MAX_GROUP_COLLIDERS,
            });
        }
        for &collider in &group.colliders {
            if collider as usize >= spring_bone.colliders.len() {
                return Err(CharacterRigError::ColliderOutOfRange {
                    group: group_index,
                    collider,
                });
            }
        }
    }
    if spring_bone.springs.len() > MAX_SPRINGS {
        return Err(CharacterRigError::TooManyRecords {
            context: "spring chains",
            limit: MAX_SPRINGS,
        });
    }
    for (chain_index, chain) in spring_bone.springs.iter().enumerate() {
        if chain
            .name
            .as_ref()
            .is_some_and(|n| n.len() > MAX_NAME_BYTES)
        {
            return Err(CharacterRigError::InvalidName {
                context: "spring chain",
            });
        }
        if let Some(center) = chain.center_bone {
            check_bone(center, "spring chain center")?;
        }
        if chain.collider_groups.len() > MAX_COLLIDER_GROUPS {
            return Err(CharacterRigError::TooManyRecords {
                context: "spring chain collider groups",
                limit: MAX_COLLIDER_GROUPS,
            });
        }
        for &group in &chain.collider_groups {
            if group as usize >= spring_bone.collider_groups.len() {
                return Err(CharacterRigError::ColliderGroupOutOfRange {
                    chain: chain_index,
                    group,
                });
            }
        }
        if chain.joints.is_empty() {
            return Err(CharacterRigError::EmptySpringChain { chain: chain_index });
        }
        if chain.joints.len() > MAX_SPRING_JOINTS {
            return Err(CharacterRigError::TooManyRecords {
                context: "spring chain joints",
                limit: MAX_SPRING_JOINTS,
            });
        }
        for joint in &chain.joints {
            check_bone(joint.bone, "spring joint")?;
            if !nonnegative_finite(joint.hit_radius)
                || !nonnegative_finite(joint.stiffness)
                || !nonnegative_finite(joint.gravity_power)
                || !all_finite(joint.gravity_dir)
                || !(0.0..=1.0).contains(&joint.drag_force)
            {
                return Err(CharacterRigError::InvalidParameter {
                    context: "spring joint",
                });
            }
        }
    }
    Ok(())
}

fn validate_collider_shape(shape: SpringColliderShape) -> Result<(), CharacterRigError> {
    let valid = match shape {
        SpringColliderShape::Sphere { offset, radius }
        | SpringColliderShape::SphereInside { offset, radius } => {
            all_finite(offset) && nonnegative_finite(radius)
        }
        SpringColliderShape::Capsule {
            offset,
            tail,
            radius,
        }
        | SpringColliderShape::CapsuleInside {
            offset,
            tail,
            radius,
        } => all_finite(offset) && all_finite(tail) && nonnegative_finite(radius),
        SpringColliderShape::Plane { offset, normal } => {
            let len_sq = normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2];
            all_finite(offset) && all_finite(normal) && len_sq.is_finite() && len_sq > 0.0
        }
    };
    if !valid {
        return Err(CharacterRigError::InvalidParameter {
            context: "spring collider shape",
        });
    }
    Ok(())
}

fn validate_look_at(
    look_at: &LookAtRig,
    check_bone: &impl Fn(u16, &'static str) -> Result<(), CharacterRigError>,
) -> Result<(), CharacterRigError> {
    if let Some(offset) = look_at.offset_from_head_bone
        && !all_finite(offset)
    {
        return Err(CharacterRigError::InvalidParameter {
            context: "look-at offset",
        });
    }
    if let Some(bone) = look_at.first_person_bone {
        check_bone(bone, "look-at first-person bone")?;
    }
    for range in [
        look_at.range_map_horizontal_inner,
        look_at.range_map_horizontal_outer,
        look_at.range_map_vertical_down,
        look_at.range_map_vertical_up,
    ]
    .into_iter()
    .flatten()
    {
        if range
            .input_max_value
            .is_some_and(|v| !nonnegative_finite(v))
            || range.output_scale.is_some_and(|v| !v.is_finite())
        {
            return Err(CharacterRigError::InvalidParameter {
                context: "look-at range map",
            });
        }
    }
    Ok(())
}

fn validate_expressions(
    expressions: &CharacterExpressions,
    check_bone: &impl Fn(u16, &'static str) -> Result<(), CharacterRigError>,
) -> Result<(), CharacterRigError> {
    for (map, context) in [
        (&expressions.preset, "preset expression"),
        (&expressions.custom, "custom expression"),
    ] {
        if map.len() > MAX_EXPRESSIONS {
            return Err(CharacterRigError::TooManyRecords {
                context,
                limit: MAX_EXPRESSIONS,
            });
        }
        for (name, expression) in map {
            if name.is_empty() || name.len() > MAX_NAME_BYTES {
                return Err(CharacterRigError::InvalidName { context });
            }
            if expression.morph_target_binds.len() > MAX_EXPRESSION_BINDS
                || expression.material_color_binds.len() > MAX_EXPRESSION_BINDS
                || expression.texture_transform_binds.len() > MAX_EXPRESSION_BINDS
            {
                return Err(CharacterRigError::TooManyRecords {
                    context: "expression binds",
                    limit: MAX_EXPRESSION_BINDS,
                });
            }
            for bind in &expression.morph_target_binds {
                check_bone(bind.bone, "expression morph bind")?;
                if !bind.weight.is_finite() {
                    return Err(CharacterRigError::InvalidParameter {
                        context: "expression morph weight",
                    });
                }
            }
            for bind in &expression.material_color_binds {
                if !all_finite(bind.target_value) {
                    return Err(CharacterRigError::InvalidParameter {
                        context: "expression material color",
                    });
                }
            }
            for bind in &expression.texture_transform_binds {
                if !all_finite(bind.scale) || !all_finite(bind.offset) {
                    return Err(CharacterRigError::InvalidParameter {
                        context: "expression texture transform",
                    });
                }
            }
        }
    }
    Ok(())
}

fn nonnegative_finite(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

fn all_finite<const N: usize>(values: [f32; N]) -> bool {
    values.into_iter().all(f32::is_finite)
}
