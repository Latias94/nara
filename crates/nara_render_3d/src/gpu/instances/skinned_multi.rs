use std::{
    ops::{Deref, Range},
    sync::Arc,
};

use nara_asset::model::{MeshAsset, MeshTopology};
use nara_core::{Aabb3d, Mat4};
use nara_render_data_3d::{
    SkinnedMultiMesh3d,
    skinning::{SkinWinding, animation_palette_bounds, skin_joint_range},
};

use super::{Deformation, InstanceTable, MeshKey, multi::ResolvedMultiLod, pad_vertex_bounds};

const SKIN_CAPACITY: &str = "3D skin palette";

type PackedJoint = [[f32; 4]; 4];

/// Retain initialized GPU words between extractions. Only the live prefix is
/// visible to consumers. Ordinary skins append in order and overwrite their
/// whole range. A crowd can reuse a range only at the same absolute offset.
#[derive(Default, Debug)]
pub(in crate::gpu) struct JointStream {
    storage: Vec<PackedJoint>,
    live: usize,
}

impl Deref for JointStream {
    type Target = [PackedJoint];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[cfg(test)]
impl<const N: usize> PartialEq<[PackedJoint; N]> for JointStream {
    fn eq(&self, other: &[PackedJoint; N]) -> bool {
        self.as_slice() == other
    }
}

impl JointStream {
    pub(in crate::gpu) fn as_slice(&self) -> &[PackedJoint] {
        &self.storage[..self.live]
    }
    pub(super) fn begin(&mut self) {
        self.live = 0;
    }
    pub(super) fn try_reserve(
        &mut self,
        count: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        self.storage
            .try_reserve(count.saturating_sub(self.storage.len() - self.live))
    }
    pub(super) fn extend(&mut self, joints: impl Iterator<Item = PackedJoint>) {
        for joint in joints {
            if self.live < self.storage.len() {
                self.storage[self.live] = joint;
            } else {
                self.storage.push(joint);
            }
            self.live += 1;
        }
    }
    fn publish(
        &mut self,
        matrices: &[Mat4],
        width: usize,
        spans: &[Range<usize>],
        stable: bool,
    ) -> Result<(), &'static str> {
        let end = self.live + matrices.len();
        self.try_reserve(matrices.len())
            .map_err(|_| SKIN_CAPACITY)?;
        if !stable {
            self.extend(matrices.iter().map(Mat4::to_cols_array_2d));
        } else {
            // Newly exposed slots always occur in the publication's edit ranges.
            if end > self.storage.len() {
                self.storage.resize(end, [[0.; 4]; 4]);
            }
            let target = &mut self.storage[self.live..end];
            for span in spans {
                let range = span.start * width..span.end * width;
                for (out, matrix) in target[range.clone()].iter_mut().zip(&matrices[range]) {
                    *out = matrix.to_cols_array_2d();
                }
            }
            self.live = end;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SkinnedMultiFingerprint {
    pub(super) present: bool,
    pub(super) active: bool,
    pub(super) base_skin_offset: u32,
    pub(super) joints_per_instance: u32,
}

#[derive(Default)]
pub(super) struct PaletteCache {
    base: u32,
    content: u64,
    mapping: u64,
    bounds: u64,
    envelope: Option<Aabb3d>,
    slots: Vec<PaletteSlot>,
}

#[derive(Clone, Copy, PartialEq)]
struct PaletteSlot {
    winding: SkinWinding,
    bounds: Option<Aabb3d>,
}

/// References the validated publication directly, including for a visible prefix.
pub(super) struct PreparedSkinnedMulti<'a> {
    fingerprint: SkinnedMultiFingerprint,
    combined_lod_bounds: Aabb3d,
    palette_slots: &'a [u32],
    instance_bounds: &'a [Option<Aabb3d>],
    pub(super) cache: PaletteCache,
    dirty: Vec<Range<usize>>,
}

impl<'a> PreparedSkinnedMulti<'a> {
    /// Prepares a companion [`SkinnedMultiMesh3d`] host by appending its deduplicated palette table
    /// to `table.joints` and precomputing winding and conservative deformed bounds across ALL
    /// drawable LODs once per distinct palette slot.
    pub(super) fn prepare(
        table: &mut InstanceTable,
        mesh: &Arc<MeshAsset>,
        levels: &[Option<ResolvedMultiLod>; 3],
        skinned: &'a SkinnedMultiMesh3d,
        (visible_count, total_instances): (usize, usize),
        mut cache: PaletteCache,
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
                },
                combined_lod_bounds,
                palette_slots: &[],
                instance_bounds: &[],
                cache: PaletteCache::default(),
                dirty: Vec::new(),
            });
        }

        let matrices = buf.matrices();
        let base_skin_offset = u32::try_from(table.joints.len()).map_err(|_| SKIN_CAPACITY)?;
        let matrix_count = u32::try_from(matrices.len()).map_err(|_| SKIN_CAPACITY)?;
        base_skin_offset
            .checked_add(matrix_count)
            .ok_or(SKIN_CAPACITY)?;
        let joints_usize = joints_per_instance as usize;
        let changes = buf.palette_spans_since(cache.content);
        table.joints.publish(
            matrices,
            joints_usize,
            &changes,
            cache.content != 0 && cache.base == base_skin_offset,
        )?;

        let joint_range = combined_skin_joint_range(table, mesh, levels);
        let has_unskinned_lod = levels
            .iter()
            .flatten()
            .any(|lod| lod.mesh.0.attributes().skin.is_none());
        let triangles = mesh.topology() == MeshTopology::TriangleList;
        let changes = if cache.envelope == buf.animation_bounds() {
            changes
        } else {
            std::iter::once(0..palette_count).collect()
        };
        cache.slots.resize(
            palette_count,
            PaletteSlot {
                winding: SkinWinding::Positive,
                bounds: None,
            },
        );
        let mut changed_slots = Vec::new();
        for p in changes.into_iter().flatten() {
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
            let bounds =
                animation_palette_bounds(combined_lod_bounds, slice, buf.animation_bounds());
            let next = PaletteSlot { winding, bounds };
            if cache.slots[p] != next {
                cache.slots[p] = next;
                if cache.content != 0 {
                    if changed_slots.is_empty() {
                        changed_slots.resize(palette_count, false);
                    }
                    changed_slots[p] = true;
                }
            }
        }
        let mut dirty = merge_sorted_spans(
            buf.mapping_spans_since(cache.mapping),
            buf.bounds_spans_since(cache.bounds),
        );
        if !changed_slots.is_empty() {
            // Only a change to the draw's winding or conservative local box needs
            // geometry extraction. Matrix-only edits bypass even this ordinal scan.
            let mut spans: Vec<Range<usize>> = Vec::new();
            for (i, &slot) in slots[..visible_count].iter().enumerate() {
                if changed_slots[slot as usize] {
                    if let Some(last) = spans.last_mut()
                        && last.end == i
                    {
                        last.end += 1;
                    } else {
                        spans.push(i..i + 1);
                    }
                }
            }
            dirty = merge_sorted_spans(dirty, spans);
        }
        cache.base = base_skin_offset;
        cache.content = buf.palette_revision();
        cache.mapping = buf.mapping_revision();
        cache.bounds = buf.bounds_revision();
        cache.envelope = buf.animation_bounds();
        Ok(Self {
            fingerprint: SkinnedMultiFingerprint {
                present: true,
                active: true,
                base_skin_offset,
                joints_per_instance,
            },
            combined_lod_bounds,
            palette_slots: &slots[..visible_count],
            instance_bounds: buf.instance_bounds(),
            cache,
            dirty,
        })
    }

    #[inline]
    pub(super) fn fingerprint(&self) -> SkinnedMultiFingerprint {
        self.fingerprint
    }

    /// A remap can change just the GPU address. Keep the world bounds, winding
    /// and dense caster rows when the effective draw inputs are unchanged.
    pub(super) fn update_offsets(
        &self,
        table: &mut InstanceTable,
        start: usize,
        records: &[super::MultiMesh3dInstance],
        padding: f32,
    ) -> Vec<Range<usize>> {
        let mut geometry: Vec<Range<usize>> = Vec::new();
        for span in &self.dirty {
            for i in span.start..span.end.min(records.len()) {
                let slot = table.order[start + i];
                let draw = &table.draws[slot];
                let data = &mut table.data[slot];
                let (pose, bounds) = self.instance_deformation(i, records[i].bounds, padding);
                if draw.multi.is_some_and(|multi| multi.local_bounds == bounds)
                    && draw.uncertain_winding == (pose.winding == SkinWinding::Uncertain)
                    && (data.flags & super::REFLECTED_SKIN != 0)
                        == matches!(pose.winding, SkinWinding::UniformReflection(_))
                {
                    if (data.skin_offset, data.skin_count) != (pose.skin_offset, pose.skin_count) {
                        data.skin_offset = pose.skin_offset;
                        data.skin_count = pose.skin_count;
                        table.dirty.insert(slot);
                    }
                } else if let Some(last) = geometry.last_mut()
                    && last.end == i
                {
                    last.end += 1;
                } else {
                    geometry.push(i..i + 1);
                }
            }
        }
        geometry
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
        let winding = self.cache.slots[slot].winding;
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
        let local_bounds = self.cache.slots[slot].bounds.and_then(|deformed| {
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
    levels: &[Option<ResolvedMultiLod>; 3],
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
    while let (Some(left), Some(right)) = (ia.peek(), ib.peek()) {
        let next = if left.start <= right.start {
            &mut ia
        } else {
            &mut ib
        };
        push(next.next().expect("peeked span"));
    }
    ia.chain(ib).for_each(push);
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
    use nara_core::{Affine3A, Vec3};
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
                material: None,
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
                material: None,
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

    #[test]
    fn growing_one_host_relocates_every_joint_of_the_unchanged_host() {
        let mut world = World::new();
        let mesh = make_skinned_mesh();
        for axis in [Vec3::X, Vec3::Y] {
            let instances =
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 2]).unwrap();
            let mut skin = SkinnedMultiMesh3d::new(2).unwrap();
            let matrices = [1., 2., 3., 4.].map(|n| Mat4::from_translation(axis * n));
            skin.palettes
                .set_shared_palettes(2, matrices, [1, 0], [])
                .unwrap();
            world.spawn((
                MultiMesh3d::from_mesh(mesh.clone(), instances),
                skin,
                Transform::IDENTITY,
            ));
        }
        propagate(&mut world);
        let mut table = InstanceTable::default();
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        let first = table.draws[table.order[0]].entity;
        let second = table.draws[table.order[2]].entity;
        assert_ne!(first, second);
        let expected: Vec<_> = world
            .get::<SkinnedMultiMesh3d>(second)
            .unwrap()
            .palettes
            .matrices()
            .iter()
            .map(Mat4::to_cols_array_2d)
            .collect();
        let check = |table: &InstanceTable, base: usize| {
            assert_eq!(&table.joints[base..], expected.as_slice());
            for (ordinal, offset) in [(2, base + 2), (3, base)] {
                let slot = table.order[ordinal];
                assert_eq!(table.draws[slot].entity, second);
                assert_eq!(table.data[slot].skin_offset as usize, offset);
            }
        };
        check(&table, 4);
        let mut skin = world.get_mut::<SkinnedMultiMesh3d>(first).unwrap();
        let mut grown = skin.palettes.matrices().to_vec();
        grown.extend([Mat4::from_translation(Vec3::Z), Mat4::IDENTITY]);
        skin.palettes
            .set_shared_palettes(2, grown, [2, 0], [])
            .unwrap();
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        assert_eq!(
            table.joints[4],
            Mat4::from_translation(Vec3::Z).to_cols_array_2d()
        );
        check(&table, 6);
    }

    #[test]
    fn palette_only_frames_reuse_draws_and_repair_only_affected_ordinals() {
        let mut world = World::new();
        let instances =
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 10_000]).unwrap();
        let revision = instances.geometry_revision();
        let mut skin = SkinnedMultiMesh3d::new(1).unwrap();
        let envelope = Aabb3d::new(Vec3::splat(-2.), Vec3::splat(2.));
        skin.palettes.set_animation_bounds(envelope).unwrap();
        let mut mapping = vec![0; 10_000];
        mapping[7] = 1;
        let mut matrices = [Mat4::IDENTITY; 2];
        skin.palettes
            .set_shared_palettes(1, matrices, mapping.clone(), Vec::new())
            .unwrap();
        let host = world
            .spawn((
                MultiMesh3d::from_mesh(make_skinned_mesh(), instances),
                skin,
                Transform::IDENTITY,
            ))
            .id();
        propagate(&mut world);
        let mut table = InstanceTable::default();
        let refresh = |table: &mut InstanceTable, world: &World, expected| {
            table.begin_extraction();
            assert!(table.sync(world, &LodViews::default()));
            assert_eq!(table.multi.work.geometry_slots, expected);
        };
        refresh(&mut table, &world, 10_000);
        let dense = table.dense_bounds(&table.draws[0]).unwrap().as_ptr();
        let publish = |world: &mut World, matrices: [Mat4; 2], mapping: &[u32]| {
            world
                .get_mut::<SkinnedMultiMesh3d>(host)
                .unwrap()
                .palettes
                .set_shared_palettes(1, matrices, mapping, Vec::new())
                .unwrap();
        };
        matrices[0] = Mat4::from_translation(Vec3::X);
        publish(&mut world, matrices, &mapping);
        refresh(&mut table, &world, 0);
        assert_eq!(table.joints[0], matrices[0].to_cols_array_2d());
        assert_eq!(table.dense_bounds(&table.draws[0]).unwrap().as_ptr(), dense);
        assert_eq!(table.multi.work.visited_bounds, 0);
        assert_eq!(table.draws[0].bounds, envelope);
        mapping[42] = 1;
        publish(&mut world, matrices, &mapping);
        refresh(&mut table, &world, 0);
        assert_eq!(table.data[42].skin_offset, 1);
        matrices[1] = Mat4::from_translation(10. * Vec3::Y);
        publish(&mut world, matrices, &mapping);
        refresh(&mut table, &world, 2);
        assert!(table.draws[7].bounds.unwrap().max().y >= 10.5);
        assert_eq!(table.draws[42].bounds, table.draws[7].bounds);
        assert_eq!(table.joints[0], matrices[0].to_cols_array_2d());
        assert_eq!(table.joints[1], matrices[1].to_cols_array_2d());
        matrices[1] = Mat4::from_scale(Vec3::new(-1., 1., 1.));
        publish(&mut world, matrices, &mapping);
        refresh(&mut table, &world, 2);
        assert!(table.draws[42].reflected);
        assert_eq!(table.joints[1], matrices[1].to_cols_array_2d());
        assert_eq!(table.draws[42].bounds, envelope);
        assert!(table.dense_bounds(&table.draws[0]).is_none());
        matrices[1] = Mat4::IDENTITY;
        publish(&mut world, matrices, &mapping);
        refresh(&mut table, &world, 2);
        assert!(!table.draws[42].reflected);
        assert_eq!(table.joints[1], matrices[1].to_cols_array_2d());
        assert!(table.dense_bounds(&table.draws[0]).is_some());
        let mut mesh = world.get_mut::<MultiMesh3d>(host).unwrap();
        assert_eq!(mesh.instances.geometry_revision(), revision);
        mesh.instances
            .set_transform_if_changed(42, Affine3A::from_translation(8. * Vec3::X))
            .unwrap();
        refresh(&mut table, &world, 1);
        assert!(table.draws[42].bounds.unwrap().max().x >= 10.);
    }
}
