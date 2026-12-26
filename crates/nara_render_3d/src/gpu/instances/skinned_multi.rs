use std::{ops::Range, sync::Arc};

use nara_asset::model::{MeshAsset, MeshTopology};
use nara_core::{Aabb3d, Affine3A, Mat4};
use nara_render_data_3d::{
    SkinnedMultiMesh3d,
    skinning::{SkinWinding, skin_joint_range, skinned_bounds},
};

use super::{Deformation, InstanceTable, MeshKey, multi::ResolvedLod, pad_vertex_bounds};

const SKIN_CAPACITY: &str = "3D skin palette";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SkinnedMultiFingerprint {
    pub(super) present: bool,
    pub(super) active: bool,
    pub(super) base_skin_offset: u32,
    pub(super) joints_per_instance: u32,
    pub(super) palette_count: usize,
}

/// Prepared per-host GPU palette upload and per-palette conservative bounds / winding metadata
/// for a [`nara_render_data_3d::MultiMesh3d`] host carrying a companion [`SkinnedMultiMesh3d`].
pub(super) struct PreparedSkinnedMulti {
    fingerprint: SkinnedMultiFingerprint,
    palette_revision: u64,
    combined_lod_bounds: Aabb3d,
    palette_slots: Arc<[u32]>,
    instance_bounds: Arc<[Option<Aabb3d>]>,
    per_palette_winding: Vec<SkinWinding>,
    per_palette_bounds: Vec<Option<Aabb3d>>,
}

impl PreparedSkinnedMulti {
    /// Prepares a companion [`SkinnedMultiMesh3d`] host by appending its deduplicated palette table
    /// to `table.joints` and precomputing winding and conservative deformed bounds across ALL
    /// drawable LODs once per distinct palette slot.
    pub(super) fn prepare(
        table: &mut InstanceTable,
        mesh: &Arc<MeshAsset>,
        levels: &[Option<ResolvedLod>; 2],
        skinned: &SkinnedMultiMesh3d,
        visible_count: usize,
        total_instances: usize,
        combined_lod_bounds: Aabb3d,
    ) -> Result<Self, &'static str> {
        let buf = &skinned.palettes;
        let joints_per_instance = buf.joints_per_instance();
        let palette_count = buf.palette_count();
        let slots = buf.instance_palette_slots();
        // Accept either a full N-instance palette table (indexed over visible prefix 0..K)
        // or an exact K-instance visible-prefix table.
        let slots_match = slots.len() == total_instances || slots.len() == visible_count;
        let active = joints_per_instance > 0
            && palette_count > 0
            && visible_count > 0
            && slots_match
            && slots.len() >= visible_count
            && buf.matrices().len() == palette_count * joints_per_instance as usize;

        if !active {
            return Ok(Self {
                fingerprint: SkinnedMultiFingerprint {
                    present: true,
                    active: false,
                    base_skin_offset: 0,
                    joints_per_instance: skinned.active_joints_per_instance(),
                    palette_count: 0,
                },
                palette_revision: buf.revision(),
                combined_lod_bounds,
                palette_slots: Arc::from([]),
                instance_bounds: Arc::from([]),
                per_palette_winding: Vec::new(),
                per_palette_bounds: Vec::new(),
            });
        }

        let matrices = buf.matrices();
        let base_skin_offset = u32::try_from(table.joints.len()).map_err(|_| SKIN_CAPACITY)?;
        let matrix_count = u32::try_from(matrices.len()).map_err(|_| SKIN_CAPACITY)?;
        base_skin_offset
            .checked_add(matrix_count)
            .ok_or(SKIN_CAPACITY)?;
        table
            .joints
            .try_reserve(matrices.len())
            .map_err(|_| SKIN_CAPACITY)?;
        table
            .joints
            .extend(matrices.iter().map(Mat4::to_cols_array_2d));

        let joint_range = combined_skin_joint_range(table, mesh, levels);
        let has_unskinned_lod = levels
            .iter()
            .flatten()
            .any(|lod| lod.mesh.0.attributes().skin.is_none());
        let triangles = mesh.topology() == MeshTopology::TriangleList;
        let joints_usize = joints_per_instance as usize;

        let mut per_palette_winding = Vec::with_capacity(palette_count);
        let mut per_palette_bounds = Vec::with_capacity(palette_count);
        for p in 0..palette_count {
            let slice = &matrices[p * joints_usize..(p + 1) * joints_usize];
            let mut winding = if triangles {
                SkinWinding::from_palette(slice, || joint_range.clone())
            } else {
                SkinWinding::Positive
            };
            // Mixed skinned + rigid LODs cannot share `REFLECTED_SKIN` because `pbr/skin.wesl`
            // bypasses vertex weights on that fast path and would falsely reflect rigid LODs.
            // Downgrade to `Uncertain` so skinned LODs blend normally, rigid LODs stay at bind
            // pose, and double-sided raster keeps both windings visible.
            if has_unskinned_lod && matches!(winding, SkinWinding::UniformReflection(_)) {
                winding = SkinWinding::Uncertain;
            }
            let deformed = skinned_bounds(combined_lod_bounds, Affine3A::IDENTITY, slice);
            per_palette_winding.push(winding);
            per_palette_bounds.push(deformed);
        }

        let visible_bounds = if buf.instance_bounds().len() >= visible_count {
            Arc::from(&buf.instance_bounds()[..visible_count])
        } else {
            Arc::from([])
        };

        Ok(Self {
            fingerprint: SkinnedMultiFingerprint {
                present: true,
                active: true,
                base_skin_offset,
                joints_per_instance,
                palette_count,
            },
            palette_revision: buf.revision(),
            combined_lod_bounds,
            palette_slots: Arc::from(&slots[..visible_count]),
            instance_bounds: visible_bounds,
            per_palette_winding,
            per_palette_bounds,
        })
    }

    #[inline]
    pub(super) fn fingerprint(&self) -> SkinnedMultiFingerprint {
        self.fingerprint
    }

    #[inline]
    pub(super) fn palette_revision(&self) -> u64 {
        self.palette_revision
    }

    /// Computes per-instance [`Deformation`] and conservative local bounds merging all drawable
    /// LOD deformed bounds, explicit palette bounds, explicit instance bounds, and displacement
    /// margin.
    pub(super) fn instance_deformation(
        &self,
        ordinal: usize,
        record_bounds: Option<Aabb3d>,
        displacement_margin: f32,
    ) -> (Deformation, Option<Aabb3d>) {
        if !self.fingerprint.active {
            let mut merged = self.combined_lod_bounds;
            if let Some(custom) = record_bounds {
                merged = merged.union(custom);
            }
            let padded = pad_vertex_bounds(merged, displacement_margin);
            return (
                Deformation {
                    skin_offset: 0,
                    skin_count: 0,
                    winding: SkinWinding::Positive,
                    morph: [0; 4],
                    bounds: padded,
                },
                padded,
            );
        }

        let slot = self.palette_slots[ordinal] as usize;
        let winding = self.per_palette_winding[slot];
        let base = self.fingerprint.base_skin_offset
            + (slot as u32) * self.fingerprint.joints_per_instance;
        // Match `pbr/skin.wesl`: when `REFLECTED_SKIN` is set, the vertex shader reads
        // `joints[draw.skin_offset]` directly as the uniform reflected joint matrix.
        let (skin_offset, skin_count) = match winding {
            SkinWinding::UniformReflection(joint) => (base + joint as u32, 1),
            SkinWinding::Positive | SkinWinding::Uncertain => {
                (base, self.fingerprint.joints_per_instance)
            }
        };

        let explicit_palette_bounds = self.instance_bounds.get(ordinal).copied().flatten();
        let local_bounds = self.per_palette_bounds[slot].and_then(|deformed| {
            let mut combined = self.combined_lod_bounds.union(deformed);
            if let Some(explicit) = explicit_palette_bounds {
                combined = combined.union(explicit);
            }
            if let Some(custom) = record_bounds {
                combined = combined.union(custom);
            }
            pad_vertex_bounds(combined, displacement_margin)
        });

        (
            Deformation {
                skin_offset,
                skin_count,
                winding,
                morph: [0; 4],
                bounds: local_bounds,
            },
            local_bounds,
        )
    }
}

/// Computes the union of referenced skin joint ranges across the base mesh and all drawable LODs.
fn combined_skin_joint_range(
    table: &mut InstanceTable,
    base_mesh: &Arc<MeshAsset>,
    levels: &[Option<ResolvedLod>; 2],
) -> Range<usize> {
    let mut first = usize::MAX;
    let mut end = 0usize;
    let mut include = |mesh: &Arc<MeshAsset>| {
        let Some(skin) = mesh.attributes().skin.as_deref() else {
            return;
        };
        let key = MeshKey(Arc::clone(mesh));
        table.deformed_meshes.insert(key.clone());
        let range = table
            .skin_joint_ranges
            .entry(key)
            .or_insert_with(|| skin_joint_range(skin))
            .clone();
        if !range.is_empty() {
            first = first.min(range.start);
            end = end.max(range.end);
        }
    };
    include(base_mesh);
    for lod in levels.iter().flatten() {
        include(&lod.mesh.0);
    }
    first.min(end)..end
}

/// Merges two sorted, disjoint span lists into a single sorted, disjoint span list.
pub(super) fn merge_sorted_spans(a: Vec<Range<usize>>, b: Vec<Range<usize>>) -> Vec<Range<usize>> {
    if a.is_empty() {
        return b;
    }
    if b.is_empty() {
        return a;
    }
    let mut out: Vec<Range<usize>> = Vec::with_capacity(a.len() + b.len());
    let mut ia = a.into_iter().peekable();
    let mut ib = b.into_iter().peekable();
    let mut push = |span: Range<usize>| {
        if span.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
        } else {
            out.push(span);
        }
    };
    loop {
        match (ia.peek(), ib.peek()) {
            (Some(sa), Some(sb)) => {
                if sa.start <= sb.start {
                    push(ia.next().unwrap());
                } else {
                    push(ib.next().unwrap());
                }
            }
            (Some(_), None) => {
                for span in ia {
                    push(span);
                }
                break;
            }
            (None, Some(_)) => {
                for span in ib {
                    push(span);
                }
                break;
            }
            (None, None) => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, geometry,
        gpu::{instances::REFLECTED_SKIN, lod::LodViews},
    };
    use nara_asset::model::{MeshAsset, MeshAttributes, VertexSkin};
    use nara_core::Vec3;
    use nara_ecs::{Schedule, World};
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    fn make_skinned_mesh() -> Arc<MeshAsset> {
        let base = geometry::cuboid(Vec3::ONE).unwrap();
        let count = base.positions().len();
        Arc::new(
            MeshAsset::new(
                base.positions().to_vec(),
                base.indices().iter().collect::<Vec<u32>>(),
                MeshAttributes {
                    normals: base.attributes().normals.clone(),
                    skin: Some(vec![
                        VertexSkin {
                            joints: [0, 0, 0, 0],
                            weights: [1.0, 0.0, 0.0, 0.0],
                        };
                        count
                    ]),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }

    fn propagate(world: &mut World) {
        register_spatial(world);
        let mut schedule = Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(world);
    }

    #[test]
    fn merge_sorted_spans_coalesces_adjacent_and_overlapping_ranges() {
        assert_eq!(
            merge_sorted_spans(vec![0..3, 6..8, 12..15], vec![2..6, 10..11, 15..20]),
            vec![0..8, 10..11, 12..20]
        );
        let span = 1..4;
        assert_eq!(
            merge_sorted_spans(Vec::new(), vec![span.clone()]),
            vec![span.clone()]
        );
        assert_eq!(
            merge_sorted_spans(vec![span.clone()], Vec::new()),
            vec![span]
        );
    }

    #[test]
    fn visible_prefix_keeps_full_palette_active_across_n_to_k_to_n() {
        let mut world = World::new();
        let mesh = make_skinned_mesh();
        let instances = MultiMesh3dInstances::new(
            (0..4)
                .map(|i| MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(i as f32 * 4.0, 0.0, 0.0)),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();

        // Palette 0: reflected joint (-X scale) shifted +3 Y; Palette 1: shifted +6 X.
        let reflected = Mat4::from_translation(Vec3::new(0.0, 3.0, 0.0))
            * Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        let shifted = Mat4::from_translation(Vec3::new(6.0, 0.0, 0.0));
        let explicit_bounds = vec![
            Aabb3d::new(Vec3::new(-2.0, 0.0, -2.0), Vec3::new(2.0, 5.0, 2.0)),
            Aabb3d::new(Vec3::new(4.0, -1.0, -1.0), Vec3::new(8.0, 1.0, 1.0)),
            None,
            None,
        ];
        let mut skinned = SkinnedMultiMesh3d::new(2).unwrap();
        skinned
            .palettes
            .set_shared_palettes(
                2,
                vec![reflected, reflected, shifted, shifted],
                vec![0, 1, 0, 1],
                explicit_bounds,
            )
            .unwrap();
        let host = world
            .spawn((
                MultiMesh3d::from_mesh(mesh, instances),
                skinned,
                Transform::IDENTITY,
            ))
            .id();
        propagate(&mut world);

        let mut table = InstanceTable::default();
        for visible in [None, Some(2u32), None] {
            world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = visible;
            table.begin_extraction();
            assert!(table.sync(&world, &LodViews::default()));
            let expected = visible.map_or(4, |v| v as usize);
            assert_eq!(table.order.len(), expected);

            // Instance 0 uses reflected palette 0 (UniformReflection fast path -> skin_count=1, reflected=true).
            let slot0 = table.order[0];
            assert_eq!(table.data[slot0].skin_count, 1);
            assert_ne!(table.data[slot0].flags & REFLECTED_SKIN, 0);
            assert!(table.draws[slot0].reflected);
            assert!(
                table.draws[slot0].bounds.unwrap().max().y >= 4.9,
                "explicit + deformed bounds must remain active for visible prefix={visible:?}"
            );

            // Instance 1 uses positive palette 1 -> skin_count=2, bounds reach >= 11.9 X (4.0 host + 8.0 local).
            let slot1 = table.order[1];
            assert_eq!(table.data[slot1].skin_count, 2);
            assert_eq!(table.data[slot1].flags & REFLECTED_SKIN, 0);
            assert!(!table.draws[slot1].reflected);
            assert!(
                table.draws[slot1].bounds.unwrap().max().x >= 11.9,
                "instance 1 deformed+explicit bounds must remain active for visible prefix={visible:?}"
            );
        }
    }

    #[test]
    fn mixed_skinned_base_and_rigid_lod_disables_uniform_reflection_fast_path() {
        let base_skinned = make_skinned_mesh();
        let lod_skinned = make_skinned_mesh();
        let lod_rigid = geometry::cuboid(Vec3::splat(0.8)).unwrap();
        assert!(lod_rigid.attributes().skin.is_none());

        let reflected_palette = vec![
            Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0)),
            Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0)),
        ];

        // Case 1: Skinned base + skinned LOD -> UniformReflection fast path is safe and enabled.
        let mut world_all_skinned = World::new();
        let mut sk1 = SkinnedMultiMesh3d::new(2).unwrap();
        sk1.palettes
            .set_shared_palettes(2, reflected_palette.clone(), vec![0], Vec::new())
            .unwrap();
        world_all_skinned.spawn((
            MultiMesh3d::from_mesh(
                Arc::clone(&base_skinned),
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
            )
            .with_lods([MultiMeshLod3d {
                mesh: lod_skinned.into(),
                min_distance: 10.0,
                max_screen_fraction: None,
            }]),
            sk1,
            Transform::IDENTITY,
        ));
        propagate(&mut world_all_skinned);
        let mut table1 = InstanceTable::default();
        table1.begin_extraction();
        assert!(table1.sync(&world_all_skinned, &LodViews::default()));
        let s1 = table1.order[0];
        assert_ne!(table1.data[s1].flags & REFLECTED_SKIN, 0);
        assert_eq!(table1.data[s1].skin_count, 1);
        assert!(table1.draws[s1].reflected);

        // Case 2: Skinned base + unskinned rigid LOD -> UniformReflection MUST be disabled so
        // `pbr/skin.wesl` never falsely reflects rigid LOD vertices, and winding becomes Uncertain
        // (double_sided = true, full joint palette bound).
        let mut world_mixed = World::new();
        let mut sk2 = SkinnedMultiMesh3d::new(2).unwrap();
        sk2.palettes
            .set_shared_palettes(2, reflected_palette, vec![0], Vec::new())
            .unwrap();
        world_mixed.spawn((
            MultiMesh3d::from_mesh(
                base_skinned,
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
            )
            .with_lods([MultiMeshLod3d {
                mesh: lod_rigid.into(),
                min_distance: 10.0,
                max_screen_fraction: None,
            }]),
            sk2,
            Transform::IDENTITY,
        ));
        propagate(&mut world_mixed);
        let mut table2 = InstanceTable::default();
        table2.begin_extraction();
        assert!(table2.sync(&world_mixed, &LodViews::default()));
        let s2 = table2.order[0];
        assert_eq!(
            table2.data[s2].flags & REFLECTED_SKIN,
            0,
            "mixed skinned+rigid LOD must NOT set REFLECTED_SKIN"
        );
        assert_eq!(
            table2.data[s2].skin_count, 2,
            "mixed skinned+rigid LOD must bind full joint count for per-vertex weight blending"
        );
        assert!(
            table2.draws[s2].double_sided,
            "mixed skinned+rigid LOD with reflected palette must mark double_sided for safe winding"
        );
        assert!(!table2.draws[s2].reflected);
    }
}
