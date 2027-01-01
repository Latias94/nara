use crate::*;
use nara_asset::model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange};
use nara_core::{Vec2, Vec3, Vec4};
use std::collections::BTreeMap;
#[derive(Default)]
pub(crate) struct RenderStreams {
    pub(crate) vertices: Vec<Vec3>,
    pub(crate) normals: Vec<Vec3>,
    pub(crate) tangents: Vec<Vec4>,
    pub(crate) uvs: Vec<Vec2>,
    pub(crate) colors: Vec<Vec4>,
    groups: BTreeMap<GridMaterialBinding, Vec<u32>>,
}
impl RenderStreams {
    /// Use the brighter diagonal for planar quads. Other polygons keep their fan.
    pub(crate) fn polygon<T>(&mut self, slot: GridMaterialBinding, levels: &[T])
    where
        T: Copy + std::ops::Add<Output = T> + PartialOrd,
    {
        let base = self.vertices.len() as u32;
        let indices = self.groups.entry(slot).or_default();
        if let &[a, b, c, d] = levels
            && a + c < b + d
        {
            indices.extend([0, 1, 3, 1, 2, 3].map(|i| base + i));
        } else {
            indices.extend(triangles(base, levels.len()).flatten());
        }
    }

    pub(crate) fn finish(self) -> Result<Option<GridChunkMesh3d>, GridMap3dError> {
        if self.vertices.is_empty() {
            return Ok(None);
        }
        let mut indices = Vec::new();
        let mut slots = Vec::new();
        let mut ranges = Vec::new();
        for (slot, group) in self.groups {
            ranges.push(SubMeshRange {
                first_index: indices.len() as u32,
                index_count: group.len() as u32,
            });
            slots.push(slot);
            indices.extend(group);
        }
        let attrs = MeshAttributes {
            colors: (!self.colors.is_empty()).then_some(self.colors),
            normals: Some(self.normals),
            tangents: Some(self.tangents),
            tex_coords_0: Some(self.uvs),
            ..Default::default()
        };
        let mesh = MeshAsset::from_streams(
            self.vertices,
            Indices::U32(indices),
            attrs,
            MeshTopology::TriangleList,
            ranges,
        )?;
        Ok(Some(GridChunkMesh3d { mesh, slots }))
    }
}

pub(crate) fn triangles(base: u32, count: usize) -> impl Iterator<Item = [u32; 3]> {
    (2..count as u32).map(move |i| [base, base + i - 1, base + i])
}
#[derive(Default)]
pub(crate) struct WeldedSurface {
    pub(crate) data: NavBakeSourceGeometry,
    weld: BTreeMap<[u32; 3], u32>,
}
impl WeldedSurface {
    pub(crate) fn into_walkable(self) -> WalkableSurfaceProduct {
        let NavBakeSourceGeometry { vertices, indices } = self.data;
        WalkableSurfaceProduct { vertices, indices }
    }
    pub(crate) fn push(&mut self, points: &[Vec3]) {
        push_welded(
            points,
            &mut self.weld,
            &mut self.data.vertices,
            &mut self.data.indices,
        );
    }
}

/// Emit a triangle fan, sharing equal positions across faces and signed zeros.
pub(crate) fn push_welded(
    polygon: &[Vec3],
    weld: &mut std::collections::BTreeMap<[u32; 3], u32>,
    vertices: &mut Vec<Vec3>,
    indices: &mut Vec<[u32; 3]>,
) {
    let mut first = 0;
    let mut previous = 0;
    for (i, &point) in polygon.iter().enumerate() {
        let key = point
            .to_array()
            .map(|x| if x == 0. { 0 } else { x.to_bits() });
        let current = *weld.entry(key).or_insert_with(|| {
            let id = vertices.len() as u32;
            vertices.push(point);
            id
        });
        if i == 0 {
            first = current;
        }
        if i >= 2 {
            indices.push([first, previous, current]);
        }
        previous = current;
    }
}
