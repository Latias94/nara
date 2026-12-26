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
        instance_count: usize,
        combined_lod_bounds: Aabb3d,
    ) -> Result<Self, &'static str> {
        let buf = &skinned.palettes;
        let joints_per_instance = buf.joints_per_instance();
        let palette_count = buf.palette_count();
        let slots = buf.instance_palette_slots();
        let active = joints_per_instance > 0
            && palette_count > 0
            && slots.len() == instance_count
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
        let triangles = mesh.topology() == MeshTopology::TriangleList;
        let joints_usize = joints_per_instance as usize;

        let mut per_palette_winding = Vec::with_capacity(palette_count);
        let mut per_palette_bounds = Vec::with_capacity(palette_count);
        for p in 0..palette_count {
            let slice = &matrices[p * joints_usize..(p + 1) * joints_usize];
            let winding = if triangles {
                SkinWinding::from_palette(slice, || joint_range.clone())
            } else {
                SkinWinding::Positive
            };
            let deformed = skinned_bounds(combined_lod_bounds, Affine3A::IDENTITY, slice);
            per_palette_winding.push(winding);
            per_palette_bounds.push(deformed);
        }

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
            palette_slots: Arc::from(slots),
            instance_bounds: Arc::from(buf.instance_bounds()),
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
    use super::merge_sorted_spans;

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
}
