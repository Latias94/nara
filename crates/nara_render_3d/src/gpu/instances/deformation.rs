//! Resolve skin palettes, morph weights and deformed bounds during extraction.

use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Deformation {
    pub(super) skin_offset: u32,
    pub(super) skin_count: u32,
    pub(super) winding: SkinWinding,
    pub(super) morph: [u32; 4],
    pub(super) bounds: Option<Aabb3d>,
}

pub(super) fn has_deformation(mesh: &MeshAsset) -> bool {
    mesh.attributes().skin.is_some() || !mesh.default_morph_weights().is_empty()
}

impl InstanceTable {
    pub(super) fn prepare_deformation(
        &mut self,
        world: &World,
        entity: EntityRef<'_>,
        mesh: &MeshKey,
        world_from_host: Affine3A,
    ) -> Result<Deformation, &'static str> {
        const CAPACITY: &str = "3D skin palette";
        if !self.deformed_meshes.contains(mesh) {
            self.deformed_meshes.insert(mesh.clone());
        }
        let skin = mesh.0.attributes().skin.as_deref();
        let palette = if skin.is_none() {
            &[][..]
        } else if let Some(binding) = entity.get::<MeshSkin3d>() {
            if let Some(host_from_world) = Mat4::from(world_from_host).try_inverse() {
                nara_render_data_3d::skinning::write_presentation_palette_with_scratch(
                    binding,
                    world,
                    Some(entity.id()),
                    host_from_world,
                    &mut self.skin_model_scratch,
                    &mut self.skin_palette,
                );
                self.skin_palette.as_slice()
            } else {
                &[]
            }
        } else {
            entity
                .get::<SkinnedMesh>()
                .map(SkinnedMesh::joint_matrices)
                .unwrap_or_default()
        };
        let weights = entity.get::<MorphWeights3d>().or_else(|| {
            let source = entity.get::<ModelMorphWeights>()?;
            world.get::<MorphWeights3d>(source.0)
        });
        let (morph, local_bounds) = self.morph.append(
            mesh,
            weights.map_or(&[], |weights| weights.weights.as_slice()),
        );
        let winding = match skin {
            Some(skin) if mesh.0.topology() == MeshTopology::TriangleList => {
                SkinWinding::from_palette(palette, || {
                    self.skin_joint_ranges
                        .entry(mesh.clone())
                        .or_insert_with(|| skin_joint_range(skin))
                        .clone()
                })
            }
            _ => SkinWinding::Positive,
        };
        let palette = match winding {
            SkinWinding::UniformReflection(joint) => std::slice::from_ref(&palette[joint]),
            _ => palette,
        };
        let skin_offset = if palette.is_empty() {
            0
        } else {
            u32::try_from(self.joints.len()).map_err(|_| CAPACITY)?
        };
        let skin_count = u32::try_from(palette.len()).map_err(|_| CAPACITY)?;
        skin_offset.checked_add(skin_count).ok_or(CAPACITY)?;
        self.joints
            .try_reserve(palette.len())
            .map_err(|_| CAPACITY)?;
        self.joints
            .extend(palette.iter().map(Mat4::to_cols_array_2d));
        let bounds = if palette.is_empty() {
            local_bounds
        } else {
            local_bounds.and_then(|bounds| skinned_bounds(bounds, Affine3A::IDENTITY, palette))
        };
        Ok(Deformation {
            skin_offset,
            skin_count,
            winding,
            morph,
            bounds,
        })
    }
}

#[test]
fn buffered_pose_refreshes_joint_upload_without_spatial_writes() {
    use nara_animation::SkinPoseBuffer3d;
    use nara_asset::model::{MeshAttributes, SkeletonAsset, SkeletonJoint, VertexSkin};
    use nara_scene::spatial::Transform;

    let mut world = World::new();
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [1, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let owner = world
        .spawn(GlobalTransform::from_transform(Transform::from_xyz(
            4.0, 0.0, 0.0,
        )))
        .id();
    let joints = [world.spawn_empty().id(), world.spawn_empty().id()];
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "Tip".into(),
            parent: Some(0),
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
    ])
    .unwrap();
    let skin = MeshSkin3d::new(Arc::new(skeleton), joints)
        .unwrap()
        .with_pose_owner(owner);
    let mut buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();
    buffer.clear_ecs_sync_joints();
    world.entity_mut(owner).insert(buffer);
    let mesh = world
        .spawn((Mesh3d::from_mesh(Arc::new(mesh)), skin, Transform::IDENTITY))
        .id();
    let mut poses = CameraPresentationPoses::default();
    poses.insert_pose(mesh, Affine3A::from_translation(Vec3::X));
    world.insert_resource(poses);
    let mut table = InstanceTable::default();
    for y in [1.0, 3.0] {
        world.increment_change_tick();
        world
            .get_mut::<SkinPoseBuffer3d>(owner)
            .unwrap()
            .pose_mut()
            .mutate_locals_all(|locals| locals[1].translation.y = y);
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        assert_eq!(table.joints.len(), 2);
        assert_eq!(table.joints[1][3], [3.0, y, 0.0, 1.0]);
        #[cfg(feature = "debug-draw")]
        {
            let mut draw = nara_render_core::DebugDraw3d::default();
            crate::debug_draw::skeletons(&mut draw, &world);
            assert_eq!(draw.lines().len(), 1);
            assert_eq!(
                draw.lines()[0].points,
                [Vec3::X * 4.0, Vec3::new(4.0, y, 0.0)]
            );
        }
    }
}
