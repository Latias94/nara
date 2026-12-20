use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Affine2, EntityUuid, Vec2};
use nara_ecs::{Component, Entity};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::spatial::Transform2d;

/// An authored scene-local UUID or a live entity binding supplied by game code.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SkeletonEntity2d {
    pub scene: Option<EntityUuid>,
    /// Runtime bindings are omitted from scene serialization.
    #[schema(skip)]
    #[cfg_attr(feature = "serde", serde(skip))]
    pub live: Option<Entity>,
}

impl From<EntityUuid> for SkeletonEntity2d {
    fn from(scene: EntityUuid) -> Self {
        Self {
            scene: Some(scene),
            live: None,
        }
    }
}

impl From<Entity> for SkeletonEntity2d {
    fn from(live: Entity) -> Self {
        Self {
            scene: None,
            live: Some(live),
        }
    }
}

/// Ordered joints of a 2D rig. Vertex joint indices address this list.
#[derive(Debug, Default, Clone, PartialEq, Component, Schema)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[schema(
    id = "nara.Skeleton2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct Skeleton2d {
    #[schema(default)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub joints: Vec<SkeletonEntity2d>,
}

/// A joint's inverse bind transform from mesh-local bind space to joint space.
/// Animate the joint's ordinary [`Transform2d`] to pose the rig.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[cfg_attr(
    any(feature = "authoring", feature = "serde"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[schema(
    id = "nara.Bone2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct Bone2d {
    #[schema(default = Vec2::X)]
    pub inverse_bind_x: Vec2,
    #[schema(default = Vec2::Y)]
    pub inverse_bind_y: Vec2,
    #[schema(default)]
    pub inverse_bind_translation: Vec2,
}

impl Bone2d {
    pub fn new(inverse_bind: Affine2) -> Self {
        Self {
            inverse_bind_x: inverse_bind.matrix2.x_axis,
            inverse_bind_y: inverse_bind.matrix2.y_axis,
            inverse_bind_translation: inverse_bind.translation,
        }
    }

    pub fn inverse_bind(self) -> Affine2 {
        Affine2::from_cols(
            self.inverse_bind_x,
            self.inverse_bind_y,
            self.inverse_bind_translation,
        )
    }
}

impl Default for Bone2d {
    fn default() -> Self {
        Self::new(Affine2::IDENTITY)
    }
}

/// Binds a weighted mesh to a rig. With no reference the rig is on the mesh entity.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.MeshSkin2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct MeshSkin2d {
    pub skeleton: Option<SkeletonEntity2d>,
    pub normal_map: Option<AssetSlot<ImageAsset>>,
    #[schema(default = 1.0)]
    pub normal_scale: f32,
}

impl Default for MeshSkin2d {
    fn default() -> Self {
        Self {
            skeleton: None,
            normal_map: None,
            normal_scale: 1.0,
        }
    }
}

/// Four influences of a mesh vertex. Lanes with zero weight may use any joint index.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    any(feature = "authoring", feature = "serde"),
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SkinWeight2d {
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

impl SkinWeight2d {
    pub const fn rigid(joint: u16) -> Self {
        Self {
            joints: [joint, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }
    }
}

/// Authored independently of the joint list so attachments can share a joint.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "authoring", feature = "serde"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct Skeleton2dSocket {
    pub name: String,
    pub bone: usize,
    pub local_offset: Vec2,
    /// Counterclockwise radians in the inherited bone frame.
    pub local_rotation: f32,
    pub inherit_scale: bool,
    pub inherit_flip: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Skeleton2dError {
    #[error("expected one pose per skeleton joint")]
    JointCount,
    #[error("mesh rest transform must be invertible")]
    InvalidMesh,
    #[error("missing or non-invertible bone transform at joint {0}")]
    InvalidBone(usize),
    #[error("non-finite socket transform")]
    InvalidSocket,
}

fn invertible(transform: Affine2) -> bool {
    let wide = transform.as_daffine2();
    wide.is_finite() && wide.matrix2.determinant() != 0.0 && wide.inverse().as_affine2().is_finite()
}

impl Skeleton2dSocket {
    /// Uses posed joint globals before inverse bind. Removing flips assigns reflections
    /// to local X. Removing scale also removes shear and preserves the Y direction.
    pub fn evaluate_socket_world_transform(
        &self,
        joint_world: &[Affine2],
    ) -> Result<Affine2, Skeleton2dError> {
        let mut frame = joint_world
            .get(self.bone)
            .copied()
            .filter(|pose| invertible(*pose))
            .ok_or(Skeleton2dError::InvalidBone(self.bone))?;
        let mirrored = frame.as_daffine2().matrix2.determinant() < 0.0;
        if !self.inherit_scale {
            let y = frame.matrix2.y_axis.as_dvec2().normalize().as_vec2();
            frame.matrix2.y_axis = y;
            frame.matrix2.x_axis = if mirrored { y.perp() } else { -y.perp() };
        }
        if mirrored && !self.inherit_flip {
            frame.matrix2.x_axis = -frame.matrix2.x_axis;
        }
        let world = frame * Affine2::from_angle_translation(self.local_rotation, self.local_offset);
        world
            .is_finite()
            .then_some(world)
            .ok_or(Skeleton2dError::InvalidSocket)
    }
}

/// Multiple faults on a vertex share one overlay marker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VertexWeightIssue {
    pub vertex: usize,
    pub sum: f32,
    pub invalid_weight: bool,
    pub zero_weight: bool,
    pub unnormalized: bool,
    pub out_of_range_bone: Option<u16>,
    pub too_many_influences: bool,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Skeleton2dInspectionReport {
    pub joint_count_mismatch: bool,
    pub invalid_bind_poses: Vec<usize>,
    pub invalid_parents: Vec<usize>,
    pub unordered_parents: Vec<usize>,
    /// One representative joint per cycle, including self-parenting joints.
    pub parent_cycles: Vec<usize>,
    pub max_influences: usize,
    pub weight_issues: Vec<VertexWeightIssue>,
}

impl Skeleton2dInspectionReport {
    pub fn is_valid(&self) -> bool {
        !self.joint_count_mismatch
            && self.invalid_bind_poses.is_empty()
            && self.invalid_parents.is_empty()
            && self.unordered_parents.is_empty()
            && self.parent_cycles.is_empty()
            && self.weight_issues.is_empty()
    }
}

impl Skeleton2d {
    pub fn socket(name: impl Into<String>, bone: usize) -> Skeleton2dSocket {
        Skeleton2dSocket {
            name: name.into(),
            bone,
            local_offset: Vec2::ZERO,
            local_rotation: 0.0,
            inherit_scale: true,
            inherit_flip: true,
        }
    }

    /// Returns a complete replacement in joint order. A failed rebind leaves the rig intact.
    pub fn rebind_rest_pose(
        &self,
        mesh_world: Affine2,
        joint_world: &[Affine2],
    ) -> Result<Vec<Bone2d>, Skeleton2dError> {
        if self.joints.len() != joint_world.len() {
            return Err(Skeleton2dError::JointCount);
        }
        if !invertible(mesh_world) {
            return Err(Skeleton2dError::InvalidMesh);
        }
        joint_world
            .iter()
            .enumerate()
            .map(|(index, &joint)| {
                if !invertible(joint) {
                    return Err(Skeleton2dError::InvalidBone(index));
                }
                let bind = (joint.as_daffine2().inverse() * mesh_world.as_daffine2()).as_affine2();
                invertible(bind)
                    .then(|| Bone2d::new(bind))
                    .ok_or(Skeleton2dError::InvalidBone(index))
            })
            .collect()
    }

    pub fn inspect_bind_pose_and_weights(
        &self,
        bones: &[Bone2d],
        parents: &[Option<usize>],
        weights: &[SkinWeight2d],
    ) -> Skeleton2dInspectionReport {
        self.inspect_influences(
            bones,
            parents,
            weights
                .iter()
                .map(|skin| skin.joints.into_iter().zip(skin.weights)),
        )
    }

    /// Inspect importer rows before reducing them to the four lanes of a SkinWeight2d.
    pub fn inspect_influences(
        &self,
        bones: &[Bone2d],
        parents: &[Option<usize>],
        rows: impl IntoIterator<Item = impl IntoIterator<Item = (u16, f32)>>,
    ) -> Skeleton2dInspectionReport {
        let count = self.joints.len();
        let mut report = Skeleton2dInspectionReport {
            joint_count_mismatch: bones.len() != count || parents.len() != count,
            ..Default::default()
        };
        for (index, bone) in bones.iter().enumerate() {
            if !invertible(bone.inverse_bind()) {
                report.invalid_bind_poses.push(index);
            }
        }
        // A repeat within the same walk is a cycle. Walk each joint at most once.
        let mut visited = vec![None; count];
        for start in 0..count {
            let mut current = start;
            while visited[current].is_none() {
                visited[current] = Some(start);
                let Some(&Some(parent)) = parents.get(current) else {
                    break;
                };
                if parent >= count {
                    report.invalid_parents.push(current);
                    break;
                }
                if parent >= current {
                    report.unordered_parents.push(current);
                }
                if visited[parent] == Some(start) {
                    report.parent_cycles.push(parent);
                }
                current = parent;
            }
        }
        for (vertex, row) in rows.into_iter().enumerate() {
            let mut sum = 0.0;
            let mut influences = 0;
            let mut invalid_weight = false;
            let mut out_of_range_bone = None;
            for (joint, weight) in row {
                invalid_weight |= !weight.is_finite() || weight < 0.0;
                sum += weight;
                if weight > 0.0 {
                    influences += 1;
                    if usize::from(joint) >= count {
                        out_of_range_bone.get_or_insert(joint);
                    }
                }
            }
            report.max_influences = report.max_influences.max(influences);
            let unnormalized = !sum.is_finite() || (sum - 1.0).abs() > 1e-4;
            if invalid_weight || unnormalized || out_of_range_bone.is_some() || influences > 4 {
                report.weight_issues.push(VertexWeightIssue {
                    vertex,
                    sum,
                    invalid_weight,
                    zero_weight: influences == 0,
                    unnormalized,
                    out_of_range_bone,
                    too_many_influences: influences > 4,
                });
            }
        }
        report
    }
}
