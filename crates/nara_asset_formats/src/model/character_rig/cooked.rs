//! NCHR v1 header, skeleton, constraint tables and optional sections.
use super::*;
use nara_core::wire::{BoundedByteWriter, ByteReader, WireError};
use uuid::Uuid;

const NO_PARENT_BONE: u16 = u16::MAX;
const SECTION_SPRING_BONE: u8 = 1 << 0;
const SECTION_LOOK_AT: u8 = 1 << 1;
const SECTION_EXPRESSIONS: u8 = 1 << 2;
const ALLOWED_SECTIONS: u8 = SECTION_SPRING_BONE | SECTION_LOOK_AT | SECTION_EXPRESSIONS;

const LOOK_AT_OFFSET: u8 = 1 << 0;
const LOOK_AT_FIRST_PERSON_BONE: u8 = 1 << 1;
const LOOK_AT_KIND: u8 = 1 << 2;
const LOOK_AT_H_INNER: u8 = 1 << 3;
const LOOK_AT_H_OUTER: u8 = 1 << 4;
const LOOK_AT_V_DOWN: u8 = 1 << 5;
const LOOK_AT_V_UP: u8 = 1 << 6;
const ALLOWED_LOOK_AT_FLAGS: u8 = LOOK_AT_OFFSET
    | LOOK_AT_FIRST_PERSON_BONE
    | LOOK_AT_KIND
    | LOOK_AT_H_INNER
    | LOOK_AT_H_OUTER
    | LOOK_AT_V_DOWN
    | LOOK_AT_V_UP;

const RANGE_INPUT_MAX: u8 = 1 << 0;
const RANGE_OUTPUT_SCALE: u8 = 1 << 1;
const ALLOWED_RANGE_FLAGS: u8 = RANGE_INPUT_MAX | RANGE_OUTPUT_SCALE;

/// Binary encode/decode failure for `NCHR` v1 payloads.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CharacterRigCodecError {
    #[error("invalid NCHR payload: {0}")]
    Invalid(&'static str),
    #[error("unsupported NCHR version {0}")]
    UnsupportedVersion(u16),
    #[error("NCHR wire error: {0}")]
    Wire(#[from] WireError),
    #[error(transparent)]
    Rig(#[from] CharacterRigError),
}

impl CharacterRigAsset {
    /// Encodes this character rig into a deterministic `NCHR` v1 binary payload.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CharacterRigCodecError> {
        encode_character_rig(self)
    }

    /// Decodes and validates a single `NCHR` v1 binary payload.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CharacterRigCodecError> {
        decode_character_rig(bytes)
    }
}

/// Deterministically encodes a validated [`CharacterRigAsset`] as `NCHR` v1.
pub fn encode_character_rig(rig: &CharacterRigAsset) -> Result<Vec<u8>, CharacterRigCodecError> {
    rig.validate()?;
    let mut writer = BoundedByteWriter::new(MAX_CHARACTER_RIG_BYTES);
    writer.put_bytes(CHARACTER_RIG_MAGIC)?;
    writer.put_u16(CHARACTER_RIG_VERSION)?;
    writer.put_u8(match rig.spec_version {
        CharacterRigSpecVersion::Vrm0 => 0,
        CharacterRigSpecVersion::Vrm1 => 1,
        CharacterRigSpecVersion::Generic => 2,
    })?;
    let sections = (u8::from(rig.spring_bone.is_some()) * SECTION_SPRING_BONE)
        | (u8::from(rig.look_at.is_some()) * SECTION_LOOK_AT)
        | (u8::from(rig.expressions.is_some()) * SECTION_EXPRESSIONS);
    writer.put_u8(sections)?;

    writer.put_len_u32(rig.skeleton.len())?;
    for bone in &rig.skeleton {
        writer.put_u32(bone.node_index)?;
        writer.put_bytes(bone.entity_id.as_uuid().as_bytes())?;
        writer.put_u16(bone.parent_bone.unwrap_or(NO_PARENT_BONE))?;
        writer.put_str_u16(&bone.name, MAX_NAME_BYTES)?;
    }

    writer.put_len_u32(rig.humanoid_bones.len())?;
    for (name, &bone) in &rig.humanoid_bones {
        writer.put_str_u16(name, MAX_NAME_BYTES)?;
        writer.put_u16(bone)?;
    }

    writer.put_len_u32(rig.node_constraints.len())?;
    for constraint in &rig.node_constraints {
        writer.put_u16(constraint.bone)?;
        writer.put_u16(constraint.source_bone)?;
        writer.put_f32_finite(constraint.weight)?;
        match constraint.kind {
            NodeConstraintKind::Roll(axis) => {
                writer.put_u8(0)?;
                writer.put_u8(match axis {
                    NodeConstraintRollAxis::X => 0,
                    NodeConstraintRollAxis::Y => 1,
                    NodeConstraintRollAxis::Z => 2,
                })?;
            }
            NodeConstraintKind::Aim(axis) => {
                writer.put_u8(1)?;
                writer.put_u8(match axis {
                    NodeConstraintAimAxis::PositiveX => 0,
                    NodeConstraintAimAxis::NegativeX => 1,
                    NodeConstraintAimAxis::PositiveY => 2,
                    NodeConstraintAimAxis::NegativeY => 3,
                    NodeConstraintAimAxis::PositiveZ => 4,
                    NodeConstraintAimAxis::NegativeZ => 5,
                })?;
            }
            NodeConstraintKind::Rotation => {
                writer.put_u8(2)?;
            }
        }
    }

    if let Some(spring_bone) = &rig.spring_bone {
        write_spring_bone(&mut writer, spring_bone)?;
    }
    if let Some(look_at) = &rig.look_at {
        write_look_at(&mut writer, look_at)?;
    }
    if let Some(expressions) = &rig.expressions {
        write_expressions(&mut writer, expressions)?;
    }

    Ok(writer.into_bytes())
}

/// Decodes and validates a single `NCHR` v1 binary payload.
pub fn decode_character_rig(bytes: &[u8]) -> Result<CharacterRigAsset, CharacterRigCodecError> {
    let mut reader = ByteReader::bounded(bytes, MAX_CHARACTER_RIG_BYTES)?;
    reader
        .expect_header(CHARACTER_RIG_MAGIC, CHARACTER_RIG_VERSION)
        .map_err(|error| match error {
            WireError::UnsupportedVersion(version) => {
                CharacterRigCodecError::UnsupportedVersion(version)
            }
            WireError::InvalidMagic => CharacterRigCodecError::Invalid("incorrect NCHR magic"),
            other => CharacterRigCodecError::Wire(other),
        })?;
    let spec_version = match reader.u8()? {
        0 => CharacterRigSpecVersion::Vrm0,
        1 => CharacterRigSpecVersion::Vrm1,
        2 => CharacterRigSpecVersion::Generic,
        _ => {
            return Err(CharacterRigCodecError::Invalid(
                "unknown character rig spec version",
            ));
        }
    };
    let sections = reader.u8()?;
    if sections & !ALLOWED_SECTIONS != 0 {
        return Err(CharacterRigCodecError::Invalid(
            "unknown character rig section flags",
        ));
    }

    // Skeleton: node_index (4) + uuid (16) + parent (2) + name_len (2) = 24 bytes minimum per bone.
    let bone_count = reader.checked_count(MAX_SKELETON_JOINTS, 24)?;
    let mut skeleton =
        reader.reserve_vec::<CharacterSkeletonBone>(bone_count, MAX_SKELETON_JOINTS, 24)?;
    for idx in 0..bone_count {
        let bone_index = u16::try_from(idx)
            .map_err(|_| CharacterRigCodecError::Invalid("skeleton exceeds u16 bone index"))?;
        let node_index = reader.u32()?;
        let entity_id = EntityUuid::try_from_uuid(Uuid::from_bytes(reader.array()?))
            .map_err(|_| CharacterRigCodecError::Invalid("nil character skeleton bone UUID"))?;
        let raw_parent = reader.u16()?;
        let parent_bone = (raw_parent != NO_PARENT_BONE).then_some(raw_parent);
        let name = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
        skeleton.push(CharacterSkeletonBone {
            bone_index,
            node_index,
            entity_id,
            name,
            parent_bone,
        });
    }

    // Humanoid map: name_len (2) + >=1 byte name + bone (2) = 5 bytes minimum per entry.
    let humanoid_count = reader.checked_count(MAX_HUMANOID_BONES, 5)?;
    let mut humanoid_bones = BTreeMap::new();
    for _ in 0..humanoid_count {
        let name = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
        let bone = reader.u16()?;
        if humanoid_bones.insert(name, bone).is_some() {
            return Err(CharacterRigCodecError::Invalid(
                "duplicate humanoid bone entry",
            ));
        }
    }

    // Node constraints: bone (2) + source_bone (2) + weight (4) + kind (1) = 9 bytes min.
    let constraint_count = reader.checked_count(MAX_NODE_CONSTRAINTS, 9)?;
    let mut node_constraints =
        reader.reserve_vec::<NodeConstraint>(constraint_count, MAX_NODE_CONSTRAINTS, 9)?;
    for _ in 0..constraint_count {
        let bone = reader.u16()?;
        let source_bone = reader.u16()?;
        let weight = reader.f32_finite()?;
        let kind = match reader.u8()? {
            0 => {
                let axis = match reader.u8()? {
                    0 => NodeConstraintRollAxis::X,
                    1 => NodeConstraintRollAxis::Y,
                    2 => NodeConstraintRollAxis::Z,
                    _ => {
                        return Err(CharacterRigCodecError::Invalid(
                            "unknown node constraint roll axis",
                        ));
                    }
                };
                NodeConstraintKind::Roll(axis)
            }
            1 => {
                let axis = match reader.u8()? {
                    0 => NodeConstraintAimAxis::PositiveX,
                    1 => NodeConstraintAimAxis::NegativeX,
                    2 => NodeConstraintAimAxis::PositiveY,
                    3 => NodeConstraintAimAxis::NegativeY,
                    4 => NodeConstraintAimAxis::PositiveZ,
                    5 => NodeConstraintAimAxis::NegativeZ,
                    _ => {
                        return Err(CharacterRigCodecError::Invalid(
                            "unknown node constraint aim axis",
                        ));
                    }
                };
                NodeConstraintKind::Aim(axis)
            }
            2 => NodeConstraintKind::Rotation,
            _ => {
                return Err(CharacterRigCodecError::Invalid(
                    "unknown node constraint kind",
                ));
            }
        };
        node_constraints.push(NodeConstraint {
            bone,
            source_bone,
            weight,
            kind,
        });
    }

    let spring_bone = if sections & SECTION_SPRING_BONE != 0 {
        Some(read_spring_bone(&mut reader)?)
    } else {
        None
    };
    let look_at = if sections & SECTION_LOOK_AT != 0 {
        Some(read_look_at(&mut reader)?)
    } else {
        None
    };
    let expressions = if sections & SECTION_EXPRESSIONS != 0 {
        Some(read_expressions(&mut reader)?)
    } else {
        None
    };

    reader.finish()?;
    CharacterRigAsset {
        spec_version,
        skeleton,
        humanoid_bones,
        spring_bone,
        node_constraints,
        look_at,
        expressions,
    }
    .validated()
    .map_err(CharacterRigCodecError::from)
}

fn write_spring_bone(
    writer: &mut BoundedByteWriter,
    spring_bone: &SpringBoneRig,
) -> Result<(), CharacterRigCodecError> {
    writer.put_str_u16(&spring_bone.spec_version, MAX_NAME_BYTES)?;
    writer.put_len_u32(spring_bone.colliders.len())?;
    for collider in &spring_bone.colliders {
        writer.put_u16(collider.bone)?;
        write_collider_shape(writer, collider.shape)?;
        writer.put_bool(collider.extended_fallback.is_some())?;
        if let Some(fallback) = collider.extended_fallback {
            write_collider_shape(writer, fallback)?;
        }
    }
    writer.put_len_u32(spring_bone.collider_groups.len())?;
    for group in &spring_bone.collider_groups {
        write_optional_str(writer, group.name.as_deref())?;
        writer.put_len_u32(group.colliders.len())?;
        for &collider in &group.colliders {
            writer.put_u32(collider)?;
        }
    }
    writer.put_len_u32(spring_bone.springs.len())?;
    for chain in &spring_bone.springs {
        write_optional_str(writer, chain.name.as_deref())?;
        writer.put_bool(chain.center_bone.is_some())?;
        if let Some(center) = chain.center_bone {
            writer.put_u16(center)?;
        }
        writer.put_len_u32(chain.collider_groups.len())?;
        for &group in &chain.collider_groups {
            writer.put_u32(group)?;
        }
        writer.put_len_u32(chain.joints.len())?;
        for joint in &chain.joints {
            writer.put_u16(joint.bone)?;
            writer.put_f32_finite(joint.hit_radius)?;
            writer.put_f32_finite(joint.stiffness)?;
            writer.put_f32_finite(joint.gravity_power)?;
            writer.put_floats(joint.gravity_dir)?;
            writer.put_f32_finite(joint.drag_force)?;
        }
    }
    Ok(())
}

fn read_spring_bone(reader: &mut ByteReader<'_>) -> Result<SpringBoneRig, CharacterRigCodecError> {
    let spec_version = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
    // Collider minimum size: bone (2) + sphere tag (1) + offset (12) + radius (4) + fallback flag (1) = 20.
    let collider_count = reader.checked_count(MAX_COLLIDERS, 20)?;
    let mut colliders = reader.reserve_vec::<SpringCollider>(collider_count, MAX_COLLIDERS, 20)?;
    for _ in 0..collider_count {
        let bone = reader.u16()?;
        let shape = read_collider_shape(reader)?;
        let extended_fallback = if reader.bool()? {
            Some(read_collider_shape(reader)?)
        } else {
            None
        };
        colliders.push(SpringCollider {
            bone,
            shape,
            extended_fallback,
        });
    }
    // Group minimum size: has_name (1) + collider_count (4) = 5.
    let group_count = reader.checked_count(MAX_COLLIDER_GROUPS, 5)?;
    let mut collider_groups =
        reader.reserve_vec::<SpringColliderGroup>(group_count, MAX_COLLIDER_GROUPS, 5)?;
    for _ in 0..group_count {
        let name = read_optional_str(reader)?;
        let count = reader.checked_count(MAX_GROUP_COLLIDERS, 4)?;
        let mut indices = reader.reserve_vec::<u32>(count, MAX_GROUP_COLLIDERS, 4)?;
        for _ in 0..count {
            indices.push(reader.u32()?);
        }
        collider_groups.push(SpringColliderGroup {
            name,
            colliders: indices,
        });
    }
    // Chain minimum size: has_name (1) + has_center (1) + groups_len (4) + joints_len (4) + 1 joint (30) = 40.
    let spring_count = reader.checked_count(MAX_SPRINGS, 40)?;
    let mut springs = reader.reserve_vec::<SpringChain>(spring_count, MAX_SPRINGS, 40)?;
    for _ in 0..spring_count {
        let name = read_optional_str(reader)?;
        let center_bone = if reader.bool()? {
            Some(reader.u16()?)
        } else {
            None
        };
        let groups_count = reader.checked_count(MAX_COLLIDER_GROUPS, 4)?;
        let mut groups = reader.reserve_vec::<u32>(groups_count, MAX_COLLIDER_GROUPS, 4)?;
        for _ in 0..groups_count {
            groups.push(reader.u32()?);
        }
        // Joint size: bone (2) + 7 floats (28) = 30.
        let joints_count = reader.checked_count(MAX_SPRING_JOINTS, 30)?;
        let mut joints = reader.reserve_vec::<SpringJoint>(joints_count, MAX_SPRING_JOINTS, 30)?;
        for _ in 0..joints_count {
            joints.push(SpringJoint {
                bone: reader.u16()?,
                hit_radius: reader.f32_finite()?,
                stiffness: reader.f32_finite()?,
                gravity_power: reader.f32_finite()?,
                gravity_dir: reader.floats_finite()?,
                drag_force: reader.f32_finite()?,
            });
        }
        springs.push(SpringChain {
            name,
            center_bone,
            collider_groups: groups,
            joints,
        });
    }
    Ok(SpringBoneRig {
        spec_version,
        colliders,
        collider_groups,
        springs,
    })
}

fn write_collider_shape(
    writer: &mut BoundedByteWriter,
    shape: SpringColliderShape,
) -> Result<(), CharacterRigCodecError> {
    match shape {
        SpringColliderShape::Sphere { offset, radius } => {
            writer.put_u8(0)?;
            writer.put_floats(offset)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::Capsule {
            offset,
            tail,
            radius,
        } => {
            writer.put_u8(1)?;
            writer.put_floats(offset)?;
            writer.put_floats(tail)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::SphereInside { offset, radius } => {
            writer.put_u8(2)?;
            writer.put_floats(offset)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::CapsuleInside {
            offset,
            tail,
            radius,
        } => {
            writer.put_u8(3)?;
            writer.put_floats(offset)?;
            writer.put_floats(tail)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::Plane { offset, normal } => {
            writer.put_u8(4)?;
            writer.put_floats(offset)?;
            writer.put_floats(normal)?;
        }
    }
    Ok(())
}

fn read_collider_shape(
    reader: &mut ByteReader<'_>,
) -> Result<SpringColliderShape, CharacterRigCodecError> {
    match reader.u8()? {
        0 => Ok(SpringColliderShape::Sphere {
            offset: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        1 => Ok(SpringColliderShape::Capsule {
            offset: reader.floats_finite()?,
            tail: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        2 => Ok(SpringColliderShape::SphereInside {
            offset: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        3 => Ok(SpringColliderShape::CapsuleInside {
            offset: reader.floats_finite()?,
            tail: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        4 => Ok(SpringColliderShape::Plane {
            offset: reader.floats_finite()?,
            normal: reader.floats_finite()?,
        }),
        _ => Err(CharacterRigCodecError::Invalid(
            "unknown spring collider shape tag",
        )),
    }
}

fn write_look_at(
    writer: &mut BoundedByteWriter,
    look_at: &LookAtRig,
) -> Result<(), CharacterRigCodecError> {
    let flags = (u8::from(look_at.offset_from_head_bone.is_some()) * LOOK_AT_OFFSET)
        | (u8::from(look_at.first_person_bone.is_some()) * LOOK_AT_FIRST_PERSON_BONE)
        | (u8::from(look_at.kind.is_some()) * LOOK_AT_KIND)
        | (u8::from(look_at.range_map_horizontal_inner.is_some()) * LOOK_AT_H_INNER)
        | (u8::from(look_at.range_map_horizontal_outer.is_some()) * LOOK_AT_H_OUTER)
        | (u8::from(look_at.range_map_vertical_down.is_some()) * LOOK_AT_V_DOWN)
        | (u8::from(look_at.range_map_vertical_up.is_some()) * LOOK_AT_V_UP);
    writer.put_u8(flags)?;
    if let Some(offset) = look_at.offset_from_head_bone {
        writer.put_floats(offset)?;
    }
    if let Some(bone) = look_at.first_person_bone {
        writer.put_u16(bone)?;
    }
    if let Some(kind) = look_at.kind {
        writer.put_u8(match kind {
            LookAtKind::Bone => 0,
            LookAtKind::Expression => 1,
        })?;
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
        write_range_map(writer, range)?;
    }
    Ok(())
}

fn read_look_at(reader: &mut ByteReader<'_>) -> Result<LookAtRig, CharacterRigCodecError> {
    let flags = reader.u8()?;
    if flags & !ALLOWED_LOOK_AT_FLAGS != 0 {
        return Err(CharacterRigCodecError::Invalid("unknown look-at flags"));
    }
    let offset_from_head_bone = if flags & LOOK_AT_OFFSET != 0 {
        Some(reader.floats_finite()?)
    } else {
        None
    };
    let first_person_bone = if flags & LOOK_AT_FIRST_PERSON_BONE != 0 {
        Some(reader.u16()?)
    } else {
        None
    };
    let kind = if flags & LOOK_AT_KIND != 0 {
        Some(match reader.u8()? {
            0 => LookAtKind::Bone,
            1 => LookAtKind::Expression,
            _ => return Err(CharacterRigCodecError::Invalid("unknown look-at kind")),
        })
    } else {
        None
    };
    let range_map_horizontal_inner = if flags & LOOK_AT_H_INNER != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    let range_map_horizontal_outer = if flags & LOOK_AT_H_OUTER != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    let range_map_vertical_down = if flags & LOOK_AT_V_DOWN != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    let range_map_vertical_up = if flags & LOOK_AT_V_UP != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    Ok(LookAtRig {
        offset_from_head_bone,
        first_person_bone,
        kind,
        range_map_horizontal_inner,
        range_map_horizontal_outer,
        range_map_vertical_down,
        range_map_vertical_up,
    })
}

fn write_range_map(
    writer: &mut BoundedByteWriter,
    range: LookAtRangeMap,
) -> Result<(), CharacterRigCodecError> {
    let flags = (u8::from(range.input_max_value.is_some()) * RANGE_INPUT_MAX)
        | (u8::from(range.output_scale.is_some()) * RANGE_OUTPUT_SCALE);
    writer.put_u8(flags)?;
    if let Some(value) = range.input_max_value {
        writer.put_f32_finite(value)?;
    }
    if let Some(value) = range.output_scale {
        writer.put_f32_finite(value)?;
    }
    Ok(())
}

fn read_range_map(reader: &mut ByteReader<'_>) -> Result<LookAtRangeMap, CharacterRigCodecError> {
    let flags = reader.u8()?;
    if flags & !ALLOWED_RANGE_FLAGS != 0 {
        return Err(CharacterRigCodecError::Invalid(
            "unknown look-at range flags",
        ));
    }
    let input_max_value = if flags & RANGE_INPUT_MAX != 0 {
        Some(reader.f32_finite()?)
    } else {
        None
    };
    let output_scale = if flags & RANGE_OUTPUT_SCALE != 0 {
        Some(reader.f32_finite()?)
    } else {
        None
    };
    Ok(LookAtRangeMap {
        input_max_value,
        output_scale,
    })
}

fn write_expressions(
    writer: &mut BoundedByteWriter,
    expressions: &CharacterExpressions,
) -> Result<(), CharacterRigCodecError> {
    write_expression_map(writer, &expressions.preset)?;
    write_expression_map(writer, &expressions.custom)?;
    Ok(())
}

fn write_expression_map(
    writer: &mut BoundedByteWriter,
    map: &BTreeMap<String, CharacterExpression>,
) -> Result<(), CharacterRigCodecError> {
    writer.put_len_u32(map.len())?;
    for (name, expression) in map {
        writer.put_str_u16(name, MAX_NAME_BYTES)?;
        writer.put_bool(expression.is_binary)?;
        writer.put_u8(override_tag(expression.override_blink))?;
        writer.put_u8(override_tag(expression.override_look_at))?;
        writer.put_u8(override_tag(expression.override_mouth))?;
        writer.put_len_u32(expression.morph_target_binds.len())?;
        for bind in &expression.morph_target_binds {
            writer.put_u16(bind.bone)?;
            writer.put_u32(bind.morph_index)?;
            writer.put_f32_finite(bind.weight)?;
        }
        writer.put_len_u32(expression.material_color_binds.len())?;
        for bind in &expression.material_color_binds {
            writer.put_u32(bind.material_ordinal)?;
            writer.put_u8(match bind.kind {
                ExpressionMaterialColorKind::Color => 0,
                ExpressionMaterialColorKind::EmissionColor => 1,
                ExpressionMaterialColorKind::ShadeColor => 2,
                ExpressionMaterialColorKind::MatcapColor => 3,
                ExpressionMaterialColorKind::RimColor => 4,
                ExpressionMaterialColorKind::OutlineColor => 5,
            })?;
            writer.put_floats(bind.target_value)?;
        }
        writer.put_len_u32(expression.texture_transform_binds.len())?;
        for bind in &expression.texture_transform_binds {
            writer.put_u32(bind.material_ordinal)?;
            writer.put_floats(bind.scale)?;
            writer.put_floats(bind.offset)?;
        }
    }
    Ok(())
}

fn read_expressions(
    reader: &mut ByteReader<'_>,
) -> Result<CharacterExpressions, CharacterRigCodecError> {
    Ok(CharacterExpressions {
        preset: read_expression_map(reader)?,
        custom: read_expression_map(reader)?,
    })
}

fn read_expression_map(
    reader: &mut ByteReader<'_>,
) -> Result<BTreeMap<String, CharacterExpression>, CharacterRigCodecError> {
    // Min size: name_len (2) + 1 byte + 4 flags + 3 * u32 counts (12) = 19 bytes.
    let count = reader.checked_count(MAX_EXPRESSIONS, 19)?;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        let name = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
        let is_binary = reader.bool()?;
        let override_blink = read_override(reader.u8()?)?;
        let override_look_at = read_override(reader.u8()?)?;
        let override_mouth = read_override(reader.u8()?)?;
        let morph_count = reader.checked_count(MAX_EXPRESSION_BINDS, 10)?;
        let mut morph_target_binds = reader.reserve_vec::<ExpressionMorphTargetBind>(
            morph_count,
            MAX_EXPRESSION_BINDS,
            10,
        )?;
        for _ in 0..morph_count {
            morph_target_binds.push(ExpressionMorphTargetBind {
                bone: reader.u16()?,
                morph_index: reader.u32()?,
                weight: reader.f32_finite()?,
            });
        }
        let color_count = reader.checked_count(MAX_EXPRESSION_BINDS, 21)?;
        let mut material_color_binds = reader.reserve_vec::<ExpressionMaterialColorBind>(
            color_count,
            MAX_EXPRESSION_BINDS,
            21,
        )?;
        for _ in 0..color_count {
            let material_ordinal = reader.u32()?;
            let kind = match reader.u8()? {
                0 => ExpressionMaterialColorKind::Color,
                1 => ExpressionMaterialColorKind::EmissionColor,
                2 => ExpressionMaterialColorKind::ShadeColor,
                3 => ExpressionMaterialColorKind::MatcapColor,
                4 => ExpressionMaterialColorKind::RimColor,
                5 => ExpressionMaterialColorKind::OutlineColor,
                _ => {
                    return Err(CharacterRigCodecError::Invalid(
                        "unknown expression material color kind",
                    ));
                }
            };
            let target_value = reader.floats_finite()?;
            material_color_binds.push(ExpressionMaterialColorBind {
                material_ordinal,
                kind,
                target_value,
            });
        }
        let uv_count = reader.checked_count(MAX_EXPRESSION_BINDS, 20)?;
        let mut texture_transform_binds = reader.reserve_vec::<ExpressionTextureTransformBind>(
            uv_count,
            MAX_EXPRESSION_BINDS,
            20,
        )?;
        for _ in 0..uv_count {
            texture_transform_binds.push(ExpressionTextureTransformBind {
                material_ordinal: reader.u32()?,
                scale: reader.floats_finite()?,
                offset: reader.floats_finite()?,
            });
        }
        let expression = CharacterExpression {
            morph_target_binds,
            material_color_binds,
            texture_transform_binds,
            is_binary,
            override_blink,
            override_look_at,
            override_mouth,
        };
        if map.insert(name, expression).is_some() {
            return Err(CharacterRigCodecError::Invalid(
                "duplicate character expression name",
            ));
        }
    }
    Ok(map)
}

fn override_tag(value: ExpressionOverride) -> u8 {
    match value {
        ExpressionOverride::None => 0,
        ExpressionOverride::Block => 1,
        ExpressionOverride::Blend => 2,
    }
}

fn read_override(tag: u8) -> Result<ExpressionOverride, CharacterRigCodecError> {
    match tag {
        0 => Ok(ExpressionOverride::None),
        1 => Ok(ExpressionOverride::Block),
        2 => Ok(ExpressionOverride::Blend),
        _ => Err(CharacterRigCodecError::Invalid(
            "unknown expression override mode",
        )),
    }
}

fn write_optional_str(
    writer: &mut BoundedByteWriter,
    value: Option<&str>,
) -> Result<(), CharacterRigCodecError> {
    writer.put_bool(value.is_some())?;
    if let Some(text) = value {
        writer.put_str_u16(text, MAX_NAME_BYTES)?;
    }
    Ok(())
}

fn read_optional_str(
    reader: &mut ByteReader<'_>,
) -> Result<Option<String>, CharacterRigCodecError> {
    if reader.bool()? {
        Ok(Some(reader.str_u16(MAX_NAME_BYTES)?.to_owned()))
    } else {
        Ok(None)
    }
}
