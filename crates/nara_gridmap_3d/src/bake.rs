use crate::{
    GridBlockShape, GridCellCoord, GridChunkCoord, GridFace, GridMap3d, GridMap3dError,
    GridOrientation, GridPaletteEntry,
};
use nara_asset::{
    AssetProductRef,
    model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange},
};
use nara_core::{Aabb3d, Vec2, Vec3, Vec4};
use std::collections::BTreeMap;

/// One slot per submesh. Different shadow policies split the same material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridMaterialSlot {
    pub material: Option<AssetProductRef>,
    pub cast_shadow: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkMesh3d {
    pub mesh: MeshAsset,
    pub slots: Vec<GridMaterialSlot>,
}
impl GridChunkMesh3d {
    /// Submesh group IDs index the accompanying slot table.
    pub fn into_render_mesh(
        self,
    ) -> (
        nara_render_data::geometry::BuiltMesh3d,
        Vec<GridMaterialSlot>,
    ) {
        (
            nara_render_data::geometry::BuiltMesh3d {
                mesh: self.mesh,
                material_groups: (0..self.slots.len() as u32).collect(),
            },
            self.slots,
        )
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkCollision3d {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<[u32; 3]>,
    pub bounds: Aabb3d,
}
/// Pass these slices directly to NavBake3dGeometry::extend_triangles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridChunkNavGeometry3d {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<[u32; 3]>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkBakeOutput {
    pub chunk: GridChunkCoord,
    pub revision: u64,
    pub digest: [u8; 32],
    /// Empty and fully occluded chunks have no draw or collision resource.
    pub mesh: Option<GridChunkMesh3d>,
    pub collision: Option<GridChunkCollision3d>,
    pub nav: GridChunkNavGeometry3d,
}

pub fn bake_all_chunks(map: &GridMap3d) -> Result<Vec<GridChunkBakeOutput>, GridMap3dError> {
    map.occupied_chunks()
        .map(|chunk| bake_chunk(map, chunk))
        .collect()
}

pub fn bake_chunk(
    map: &GridMap3d,
    chunk: GridChunkCoord,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    let mut output = Streams::default();
    for (coord, value) in map.chunk_cells(chunk) {
        let entry = map
            .palette()
            .get(value.palette_id)
            .ok_or(GridMap3dError::UnknownEntry(value.palette_id))?;
        let mut cell = Cell {
            map,
            coord,
            entry,
            rotation: value.orientation,
            output: &mut output,
        };
        cell.emit()?;
    }
    let Streams {
        render,
        collision,
        nav,
    } = output;
    let collision = Aabb3d::from_points(&collision.vertices).map(|bounds| GridChunkCollision3d {
        vertices: collision.vertices,
        indices: collision.indices,
        bounds,
    });
    Ok(GridChunkBakeOutput {
        chunk,
        revision: map.chunk_revision(chunk),
        digest: map.chunk_digest(chunk),
        mesh: render.finish()?,
        collision,
        nav,
    })
}

#[derive(Default)]
struct Streams {
    render: RenderStreams,
    collision: GridChunkNavGeometry3d,
    nav: GridChunkNavGeometry3d,
}
#[derive(Default)]
struct RenderStreams {
    vertices: Vec<Vec3>,
    normals: Vec<Vec3>,
    tangents: Vec<Vec4>,
    uvs: Vec<Vec2>,
    groups: BTreeMap<GridMaterialSlot, Vec<u32>>,
}
impl RenderStreams {
    fn finish(self) -> Result<Option<GridChunkMesh3d>, GridMap3dError> {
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

fn triangles(base: u32, count: usize) -> impl Iterator<Item = [u32; 3]> {
    (2..count as u32).map(move |i| [base, base + i - 1, base + i])
}
impl GridChunkNavGeometry3d {
    fn push(&mut self, polygon: &[Vec3]) {
        self.indices
            .extend(triangles(self.vertices.len() as u32, polygon.len()));
        self.vertices.extend_from_slice(polygon);
    }
}

struct Cell<'a> {
    map: &'a GridMap3d,
    coord: GridCellCoord,
    entry: &'a GridPaletteEntry,
    rotation: GridOrientation,
    output: &'a mut Streams,
}

impl Cell<'_> {
    /// Corners run counterclockwise as seen from above. The diagonal 0-2
    /// separates the two planar facets of each corner tile.
    fn emit(&mut self) -> Result<(), GridMap3dError> {
        use GridBlockShape::*;
        let (bottom, heights) = match self.entry.shape {
            Solid => (0.0, [1.0; 4]),
            Slab { height } => (0.0, [height; 4]),
            BridgeDeck { thickness } => (1.0 - thickness, [1.0; 4]),
            Slope => (0.0, [0.0, 1.0, 1.0, 0.0]),
            CornerInner => (0.0, [0.0, 1.0, 1.0, 1.0]),
            CornerOuter => (0.0, [0.0, 0.0, 1.0, 0.0]),
            Stairs { steps } => return self.stairs(steps),
        };
        if bottom >= 1.0 {
            return Err(GridMap3dError::InvalidGeometry(self.coord));
        }
        let base = ring(bottom, 0.0, 1.0);
        let top = std::array::from_fn::<_, 4, _>(|i| Vec3 {
            y: heights[i],
            ..base[i]
        });
        self.face([base[3], base[2], base[1], base[0]], GridFace::NegY, false)?;
        if matches!(self.entry.shape, CornerInner | CornerOuter) {
            self.face([top[0], top[1], top[2]], GridFace::PosY, true)?;
            self.face([top[0], top[2], top[3]], GridFace::PosY, true)?;
        } else {
            self.face(top, GridFace::PosY, true)?;
        }
        for (i, dir) in [
            GridFace::NegX,
            GridFace::PosZ,
            GridFace::PosX,
            GridFace::NegZ,
        ]
        .into_iter()
        .enumerate()
        {
            let j = (i + 1) % 4;
            match (top[i] == base[i], top[j] == base[j]) {
                (true, true) => {}
                (true, false) => self.face([base[i], base[j], top[j]], dir, false)?,
                (false, true) => self.face([base[i], base[j], top[i]], dir, false)?,
                (false, false) => self.face([base[i], base[j], top[j], top[i]], dir, false)?,
            }
        }
        Ok(())
    }

    // Emit the staircase envelope once. Only exposed risers connect consecutive treads.
    fn stairs(&mut self, steps: u8) -> Result<(), GridMap3dError> {
        use GridFace::*;
        let [a, b, c, d] = ring(0.0, 0.0, 1.0);
        self.face([d, c, b, a], NegY, false)?;
        self.face([b, c, c + Vec3::Y, b + Vec3::Y], PosZ, false)?;
        for i in 0..steps {
            let lo = f32::from(i) / f32::from(steps);
            let hi = f32::from(i + 1) / f32::from(steps);
            let [a, b, c, d] = ring(hi, lo, hi);
            let [e, f, g, h] = ring(0.0, lo, hi);
            self.face([a, b, c, d], PosY, true)?;
            self.face([h + Vec3::Y * lo, e + Vec3::Y * lo, a, d], NegZ, true)?;
            self.face([e, f, b, a], NegX, false)?;
            self.face([g, h, d, c], PosX, false)?;
        }
        Ok(())
    }

    fn face<const N: usize>(
        &mut self,
        local: [Vec3; N],
        dir: GridFace,
        walk: bool,
    ) -> Result<(), GridMap3dError> {
        let adjacent = if self.entry.occluder() {
            self.coord
                .neighbor(self.rotation.rotate_face(dir))
                .and_then(|q| self.map.entry_at(q))
                .filter(|entry| entry.occluder())
        } else {
            None
        };
        let hidden = adjacent.is_some();
        // A visual occluder without collision must leave its neighbor's collider closed.
        let collide = self.entry.solid_collider && !adjacent.is_some_and(|e| e.solid_collider);
        if hidden && !collide {
            return Ok(());
        }
        let origin = Vec3::new(
            self.coord.x as f32,
            self.coord.y as f32,
            self.coord.z as f32,
        );
        let world = local.map(|v| (origin + self.rotation.rotate_point(v)) * self.map.cell_size());
        let invalid = GridMap3dError::InvalidGeometry(self.coord);
        let edge = world[1].as_dvec3() - world[0].as_dvec3();
        let other = world[2].as_dvec3() - world[0].as_dvec3();
        let Some(normal) = edge.cross(other).try_normalize() else {
            return Err(invalid);
        };
        let n = normal.as_vec3();
        let u = edge.normalize().as_vec3();
        let v = n.cross(u);
        if collide {
            self.output.collision.push(&world);
        }
        if hidden {
            return Ok(());
        }
        if walk && self.entry.walkable_nav {
            self.output.nav.push(&world);
        }
        let r = &mut self.output.render;
        let slot = GridMaterialSlot {
            material: self.entry.material,
            cast_shadow: self.entry.cast_shadow,
        };
        r.groups
            .entry(slot)
            .or_default()
            .extend(triangles(r.vertices.len() as u32, N).flatten());
        for p in world {
            r.vertices.push(p);
            r.normals.push(n);
            r.tangents.push(u.extend(1.0));
            r.uvs
                .push(Vec2::new(p.dot(u), p.dot(v)) * self.entry.uv_scale);
        }
        Ok(())
    }
}

fn ring(y: f32, z0: f32, z1: f32) -> [Vec3; 4] {
    [
        Vec3::new(0.0, y, z0),
        Vec3::new(0.0, y, z1),
        Vec3::new(1.0, y, z1),
        Vec3::new(1.0, y, z0),
    ]
}
