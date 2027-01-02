use super::*;
use nara_animation::MeshSkin3d;
use nara_asset::model::{MorphDelta3d, VertexSkin};
use nara_asset::{
    AssetResolver,
    model::{Material3dDescriptor, MeshAsset, MeshTopology, TextureUvSet},
};
use nara_core::{Aabb3d, Affine3A, Mat3};
use nara_render_3d::{Mesh3d, StandardMaterial};
use nara_render_data_3d::{
    MultiMesh3d, SkinnedMesh,
    model_scene::ModelMorphWeights,
    skinning::{SkinWinding, skin_joint_range, write_presentation_palette_with_scratch},
};
use nara_scene::spatial::MorphWeights3d;

impl Source<'_> {
    pub(super) fn meshes(&self, out: &mut FrozenCaptureSnapshot, images: &mut Images) {
        let world = self.world;
        let material = world.get::<StandardMaterial>(self.entity).map(|m| &m.0);
        let single = world.get::<Mesh3d>(self.entity).map(|m| &m.0);
        let multi = world.get::<MultiMesh3d>(self.entity);
        let mut model_scratch = Vec::new();
        let mut joints = Vec::new();
        for (slot, instances) in single
            .map(|m| (m, None))
            .into_iter()
            .chain(multi.map(|m| (&m.mesh, Some(m))))
        {
            let count = instances.map_or(1, |m| m.visible_instances().len());
            if count == 0 {
                continue;
            }
            let layers = instances.map_or_else(RenderLayers::default, |m| m.layers.into());
            let Some(mesh) = AssetResolver::resolve(world, Some(slot))
                .value
                .filter(|m| m.topology() == MeshTopology::TriangleList && Self::valid(self.model))
            else {
                self.skip(out, false, count, layers);
                continue;
            };
            let palette = if mesh.attributes().skin.is_none() {
                &[][..]
            } else if let Some(skin) = world.get::<MeshSkin3d>(self.entity) {
                write_presentation_palette_with_scratch(
                    skin,
                    world,
                    Some(self.entity),
                    self.model.inverse(),
                    &mut model_scratch,
                    &mut joints,
                );
                if joints.is_empty() {
                    self.skip(out, false, count, layers);
                    continue;
                }
                &joints[..]
            } else {
                world
                    .get::<SkinnedMesh>(self.entity)
                    .map(SkinnedMesh::joint_matrices)
                    .unwrap_or_default()
            };
            let weights = world.get::<MorphWeights3d>(self.entity).or_else(|| {
                let source = world.get::<ModelMorphWeights>(self.entity)?;
                world.get::<MorphWeights3d>(source.0)
            });
            let winding = mesh
                .attributes()
                .skin
                .as_deref()
                .map_or(SkinWinding::Positive, |skin| {
                    SkinWinding::from_palette(palette, || skin_joint_range(skin))
                });
            let reflected = matches!(winding, SkinWinding::UniformReflection(_));
            let binding = instances.and_then(|m| m.material.as_ref()).or(material);
            let resolved = AssetResolver::resolve(world, binding);
            let default = Material3dDescriptor::default();
            let mat = resolved.value.map_or(&default, |m| m.descriptor());
            let texture = mat.base_color_texture.as_ref();
            let mut surface = images.surface(
                world,
                texture.map(|t| &t.texture),
                texture.map(|t| t.sampler).unwrap_or_default(),
                mat.alpha_mode,
                !mat.double_sided,
            );
            surface.missing |= binding.is_some() && resolved.value.is_none();
            surface.cull &= winding != SkinWinding::Uncertain;
            let posed = pose(
                mesh,
                mat,
                palette,
                weights.map_or(&[], |w| w.weights.as_slice()),
                reflected,
            );
            let Some(geometry) = Geometry::new(posed, mesh.draw_triangles().collect()) else {
                self.skip(out, false, count, layers);
                continue;
            };
            let emit = |model: Mat4, color: Vec4, kind| {
                if !Self::valid(model) || !color.is_finite() {
                    return None;
                }
                let [lo, hi] = geometry.bounds;
                let aabb = Aabb3d::new(lo, hi)?.transformed(Affine3A::from_mat4(model))?;
                let instance = Geometry {
                    model,
                    color,
                    bounds: [aabb.min(), aabb.max()],
                    reflected: (model.determinant() < 0.) ^ reflected,
                    ..geometry.clone()
                };
                Some(self.draw(kind, instance, surface.clone()))
            };
            if let Some(m) = instances {
                let mut skipped = 0;
                for (index, instance) in m.visible_instances().iter().enumerate() {
                    let Some(mut draw) = emit(
                        self.model * Mat4::from(instance.transform),
                        instance.color,
                        SomDrawKind::MultiMesh3d,
                    ) else {
                        skipped += 1;
                        continue;
                    };
                    if world.get::<RenderLayers>(self.entity).is_none() {
                        draw.layers = m.layers.bits()
                    }
                    if let Some(k) = &mut draw.key {
                        k.instance_index = index as u32;
                        k.instance_revision = m.instances.revision()
                    }
                    out.draws.push(draw);
                }
                if skipped > 0 {
                    self.skip(out, false, skipped, layers);
                }
            } else {
                let kind = if mesh.attributes().skin.is_some() && !palette.is_empty() {
                    SomDrawKind::Mesh3dSkinned
                } else if matches!(mat.alpha_mode, AlphaMode::Mask { .. }) {
                    SomDrawKind::Mesh3dCutout
                } else {
                    SomDrawKind::Mesh3dOpaque
                };
                if let Some(draw) = emit(self.model, Vec4::ONE, kind) {
                    out.draws.push(draw);
                } else {
                    self.skip(out, false, 1, layers);
                }
            }
        }
    }
}

fn blend_matrix(skin: &VertexSkin, palette: &[Mat4]) -> Mat4 {
    let mut sum = 0.;
    let mut blend = Mat4::ZERO;
    for (joint, weight) in skin.joints.into_iter().zip(skin.weights) {
        if weight > 0.
            && let Some(matrix) = palette.get(usize::from(joint))
        {
            blend += *matrix * weight;
            sum += weight;
        }
    }
    if sum > 0. {
        blend * sum.recip()
    } else {
        Mat4::IDENTITY
    }
}

fn delta(stream: &Option<MorphDelta3d>, i: usize) -> Vec3 {
    match stream {
        Some(MorphDelta3d::Dense(values)) => values[i],
        Some(MorphDelta3d::Sparse { indices, values }) => indices
            .binary_search(&(i as u32))
            .map_or(Vec3::ZERO, |slot| values[slot]),
        None => Vec3::ZERO,
    }
}

fn pose(
    mesh: &MeshAsset,
    mat: &Material3dDescriptor,
    palette: &[Mat4],
    weights: &[f32],
    reflected: bool,
) -> Vec<Vertex> {
    let attr = mesh.attributes();
    let texture = mat.base_color_texture.as_ref();
    let coords = if texture.is_some_and(|t| t.uv_set == TextureUvSet::Uv1) {
        &attr.tex_coords_1
    } else {
        &attr.tex_coords_0
    };
    mesh.positions()
        .iter()
        .enumerate()
        .map(|(i, &position)| {
            let mut point = position;
            let mut normal = attr.normals.as_ref().map_or(Vec3::ZERO, |n| n[i]);
            for (index, target) in mesh.morph_targets().iter().enumerate() {
                let weight = weights
                    .get(index)
                    .copied()
                    .filter(|w| w.is_finite())
                    .unwrap_or(mesh.default_morph_weights()[index]);
                if weight != 0. {
                    point += delta(&target.positions, i) * weight;
                    normal += delta(&target.normals, i) * weight;
                }
            }
            if let Some(skin) = &attr.skin
                && !palette.is_empty()
            {
                let blend = blend_matrix(&skin[i], palette);
                point = blend.transform_point3(point);
                let [x, y, z] =
                    [blend.x_axis, blend.y_axis, blend.z_axis].map(|axis| axis.truncate());
                let cofactor = Mat3::from_cols(y.cross(z), z.cross(x), x.cross(y));
                normal = cofactor * normal * if reflected { -1. } else { 1. };
            }
            let uv = coords.as_ref().map_or(Vec2::ZERO, |uv| uv[i]);
            let uv = texture.map_or(uv, |t| t.uv_transform.apply(uv));
            let mut tint = rgba(mat.base_color);
            if mat.use_vertex_colors
                && let Some(colors) = &attr.colors
            {
                tint *= colors[i];
            }
            Vertex {
                point,
                normal,
                uv,
                tint,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::model::{Indices, MeshAttributes, MeshMorphTarget};
    use nara_render_data::CameraPresentationPoses;
    use nara_render_data_3d::{MultiMesh3dInstance, MultiMesh3dInstances};
    #[test]
    fn valid_influences_renormalize_and_empty_influences_keep_bind_pose() {
        let joint = Mat4::from_translation(Vec3::X);
        let blend = |joints, weights| blend_matrix(&VertexSkin { joints, weights }, &[joint]);
        assert_eq!(blend([0, 7, 0, 0], [0.25, 0.75, 0., 0.]), joint);
        assert_eq!(blend([7; 4], [0.25; 4]), Mat4::IDENTITY);
        assert_eq!(blend([0; 4], [0.; 4]), Mat4::IDENTITY);
    }
    #[test]
    fn capture_follows_a_mesh_local_buffer_without_joint_globals() {
        use nara_animation::SkinPoseBuffer3d;
        use nara_asset::model::{SkeletonAsset, SkeletonJoint};

        let mut world = World::new();
        let joint = world.spawn_empty().id();
        let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
            name: "root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap();
        let skin = MeshSkin3d::new(Arc::new(skeleton), [joint]).unwrap();
        let mut buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();
        buffer.clear_ecs_sync_joints();
        let mesh = MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes {
                skin: Some(vec![
                    VertexSkin {
                        joints: [0; 4],
                        weights: [1., 0., 0., 0.],
                    };
                    3
                ]),
                ..Default::default()
            },
        )
        .unwrap();
        let host = world
            .spawn((
                Mesh3d::from_mesh(mesh),
                GlobalTransform::from_affine(Affine3A::from_translation(Vec3::X)),
                skin,
                buffer,
            ))
            .id();
        for offset in [Vec3::Y, Vec3::Z] {
            world
                .get_mut::<SkinPoseBuffer3d>(host)
                .unwrap()
                .pose_mut()
                .mutate_locals_all(|locals| locals[0].translation = offset);
            let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
            let draw = &snapshot.draws[0];
            assert_eq!(draw.kind, SomDrawKind::Mesh3dSkinned);
            let [a, _, _] = draw.geometry.triangles().next().unwrap();
            assert_eq!(a.point, Vec3::X + offset);
        }
    }

    #[test]
    fn presentation_and_morph_precede_reflected_direct_skin_and_host_normal_matrix() {
        let mesh = MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 3]),
                skin: Some(vec![
                    VertexSkin {
                        joints: [0; 4],
                        weights: [1., 0., 0., 0.]
                    };
                    3
                ]),
                ..Default::default()
            },
        )
        .unwrap()
        .with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(MorphDelta3d::Dense(vec![Vec3::X; 3])),
                normals: Some(MorphDelta3d::Sparse {
                    indices: vec![0],
                    values: vec![Vec3::X],
                }),
                ..Default::default()
            }],
            vec![0.5],
        )
        .unwrap();
        let mut world = World::new();
        let entity = world
            .spawn((
                Mesh3d::from_mesh(mesh),
                GlobalTransform::default(),
                SkinnedMesh::new(vec![Mat4::from_scale(Vec3::new(-2., 1., 1.))]).unwrap(),
            ))
            .id();
        let mut poses = CameraPresentationPoses::default();
        poses.insert_pose(
            entity,
            Affine3A::from_translation(Vec3::X * 10.) * Affine3A::from_scale(Vec3::new(1., 1., 2.)),
        );
        world.insert_resource(poses);
        for weight in [0.5, 1.] {
            if weight == 1. {
                world.entity_mut(entity).insert(MorphWeights3d {
                    weights: vec![weight],
                });
            }
            let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
            let draw = &snapshot.draws[0];
            assert_eq!(draw.kind, SomDrawKind::Mesh3dSkinned);
            let [a, b, c] = draw.geometry.triangles().next().unwrap();
            assert_eq!(a.point, Vec3::X * (10. - 2. * weight));
            assert!((b.point - a.point).cross(c.point - a.point).z > 0.);
            assert!(
                a.normal
                    .abs_diff_eq(Vec3::new(-weight, 0., 1.).normalize(), 1e-5)
            );
        }
    }
    #[test]
    fn mixed_joint_reflections_disable_culling() {
        let mut world = World::new();
        let skin = [0, 0, 1]
            .map(|joint| VertexSkin {
                joints: [joint; 4],
                weights: [1., 0., 0., 0.],
            })
            .to_vec();
        let geometry = MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes {
                skin: Some(skin),
                ..Default::default()
            },
        )
        .unwrap();
        let pose = SkinnedMesh::new(vec![
            Mat4::IDENTITY,
            Mat4::from_scale(Vec3::new(1., -1., 1.)),
        ])
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(geometry),
            GlobalTransform::default(),
            pose,
        ));
        let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
        assert!(!snapshot.draws[0].surface.cull);
    }
    #[test]
    fn rejected_geometry_is_counted_and_instances_share_indexed_storage() {
        let mut world = World::new();
        for topology in [MeshTopology::LineList, MeshTopology::PointList] {
            let mesh = MeshAsset::from_streams(
                vec![Vec3::ZERO, Vec3::X],
                Indices::U32(vec![0, 1]),
                Default::default(),
                topology,
                vec![],
            )
            .unwrap();
            world.spawn((Mesh3d::from_mesh(mesh), GlobalTransform::default()));
        }
        let cube = nara_render_3d::geometry::cuboid(Vec3::ONE).unwrap();
        world.spawn((
            Mesh3d::from_mesh(cube.clone()),
            GlobalTransform::from_affine(Affine3A::from_scale(Vec3::ZERO)),
        ));
        let instances =
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 128]).unwrap();
        world.spawn((
            MultiMesh3d::from_mesh(cube, instances),
            GlobalTransform::default(),
        ));
        let snap = FrozenCaptureSnapshot::extract(&world, 1);
        let stats = snap.coverage(false, u64::MAX);
        assert_eq!((stats.skipped_draws, stats.skipped_instances), (3, 3));
        assert_eq!(snap.draws.len(), 128);
        let first = &snap.draws[0].geometry;
        for draw in &snap.draws {
            assert!(Arc::ptr_eq(&first.vertices, &draw.geometry.vertices));
            assert!(Arc::ptr_eq(&first.indices, &draw.geometry.indices));
        }
    }
}
