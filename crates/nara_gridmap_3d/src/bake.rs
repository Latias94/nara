mod ao;
use crate::*;
use nara_asset::AssetProductRef;
use nara_asset::model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange};
use nara_core::{Aabb3d, Affine3A, Mat3, Vec2, Vec3, Vec4};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerrainMeshingMode {
    #[default]
    CulledOnly,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridKitInstance {
    pub anchor: GridCellCoord,
    pub palette_id: PaletteId,
    pub mesh: AssetProductRef,
    /// Apply the pivot offset in piece space, orient around the anchor
    /// cell center and scale from cell units into chunk space.
    pub local_transform: Affine3A,
    pub reflected: bool,
    pub visual_bounds_overshoot: Vec3,
    pub ambient_ao: f32,
    pub cast_shadow: bool,
    pub double_sided: bool,
}

fn kit_transform(
    s: &ResolvedChunkSnapshot,
    anchor: ResolvedAnchor,
    pivot: Vec3,
) -> Result<Affine3A, GridMap3dError> {
    let p = anchor.coord;
    let r = anchor.value.orientation;
    let zero = r.transform_unit_point(Vec3::ZERO);
    let axis = |a| (r.transform_unit_point(a) - zero) * s.cell_size;
    let pos = Vec3::from_array(p.local().map(|v| v as f32));
    let transform = Affine3A::from_mat3_translation(
        Mat3::from_cols(axis(Vec3::X), axis(Vec3::Y), axis(Vec3::Z)),
        (pos + r.transform_unit_point(pivot)) * s.cell_size,
    );
    let det = transform.matrix3.determinant();
    if !transform.is_finite() || !det.is_finite() || det == 0. || !transform.inverse().is_finite() {
        return Err(GridMap3dError::InvalidGeometry(p));
    }
    Ok(transform)
}

impl GridMaterialBinding {
    pub fn assembly_slot_name(self) -> String {
        format!(
            "grid:{}:cast={}:ao={}",
            self.slot.0, self.cast_shadow, self.vertex_alpha_as_ao
        )
    }
    /// Builds an [`nara_geometry_gen::AssemblySlotDesc`] preserving this slot's shadow policy.
    #[must_use]
    pub fn assembly_slot_desc(self) -> nara_geometry_gen::AssemblySlotDesc {
        nara_geometry_gen::AssemblySlotDesc::new(self.assembly_slot_name())
            .with_cast_shadows(self.cast_shadow)
            .with_receive_shadows(true)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkMesh3d {
    pub mesh: MeshAsset,
    pub slots: Vec<GridMaterialBinding>,
}
impl GridChunkMesh3d {
    /// Submesh group IDs index the accompanying slot table.
    pub fn into_render_mesh(self) -> (nara_geometry_gen::BuiltMesh3d, Vec<GridMaterialBinding>) {
        (
            nara_geometry_gen::BuiltMesh3d {
                mesh: self.mesh,
                material_groups: (0..self.slots.len() as u32).collect(),
            },
            self.slots,
        )
    }

    /// Converts this baked chunk mesh into a compacted [`nara_geometry_gen::BuiltAssembly3d`],
    /// preserving distinct slots for every `(material, cast_shadow)` pair.
    ///
    /// Returns `None` when the chunk has no drawn triangles or slots.
    pub fn into_assembly(
        &self,
    ) -> Result<Option<nara_geometry_gen::BuiltAssembly3d>, GridMap3dError> {
        if self.slots.is_empty() || self.mesh.indices().is_empty() {
            return Ok(None);
        }
        let mut assembly = nara_geometry_gen::MeshAssembly3d::new();
        let mut slot_ids = Vec::with_capacity(self.slots.len());
        for &slot in &self.slots {
            let id = assembly.ensure_slot(slot.assembly_slot_desc())?;
            slot_ids.push(id);
        }
        assembly.add_mesh_by_submesh(&self.mesh, nara_core::Affine3A::IDENTITY, |submesh| {
            slot_ids
                .get(submesh)
                .copied()
                .ok_or(nara_geometry_gen::GeometryGenError::UnknownSlot(
                    submesh as u32,
                ))
        })?;
        Ok(Some(assembly.build_parts()?))
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkCollision3d {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<[u32; 3]>,
    pub bounds: Aabb3d,
}
#[derive(Default)]
struct RenderStreams {
    vertices: Vec<Vec3>,
    normals: Vec<Vec3>,
    tangents: Vec<Vec4>,
    uvs: Vec<Vec2>,
    colors: Vec<Vec4>,
    groups: BTreeMap<GridMaterialBinding, Vec<u32>>,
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

fn triangles(base: u32, count: usize) -> impl Iterator<Item = [u32; 3]> {
    (2..count as u32).map(move |i| [base, base + i - 1, base + i])
}
impl NavBakeSourceGeometry {
    fn push(&mut self, polygon: &[Vec3]) {
        self.indices
            .extend(triangles(self.vertices.len() as u32, polygon.len()));
        self.vertices.extend_from_slice(polygon);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkBakeOutput {
    pub origin: Vec3,
    pub token: PublicationToken,
    pub mesh: Option<GridChunkMesh3d>,
    pub kit_instances: Vec<GridKitInstance>,
    pub collision: Option<GridChunkCollision3d>,
    pub nav_source: NavBakeSourceGeometry,
    pub walkable_surface: WalkableSurfaceProduct,
}
impl GridChunkBakeOutput {
    pub fn assembly(&self) -> Result<Option<nara_geometry_gen::BuiltAssembly3d>, GridMap3dError> {
        match &self.mesh {
            Some(m) => m.into_assembly(),
            None => Ok(None),
        }
    }
}
pub fn bake_all_chunks(map: &GridMap3d) -> Result<Vec<GridChunkBakeOutput>, GridMap3dError> {
    map.occupied_chunks()
        .map(|c| bake_chunk(&map.snapshot(c)?))
        .collect()
}
fn check_budget(s: &ResolvedChunkSnapshot) -> Result<(), GridMap3dError> {
    const LIMIT: usize = 256 * 1024 * 1024;
    // Includes both grouped and flattened indices. Bound the weld index separately.
    const DRAW: usize = 4 * size_of::<(Vec3, Vec3, Vec4, Vec2, Vec4)>() + 12 * size_of::<u32>();
    let mut faces = 0usize;
    for (_, cell) in s.interior() {
        if let Some(a) = cell.anchor()
            && let Some((shape, _, _)) = s.palette().get(a.value.palette_id).unwrap().visual.block()
        {
            let count = match shape {
                GridBlockShape::Stairs { steps } => 2 + 4 * usize::from(steps),
                GridBlockShape::CornerInner | GridBlockShape::CornerOuter => 7,
                _ => 6,
            };
            faces = faces
                .checked_add(count)
                .filter(|&n| n <= LIMIT / DRAW)
                .ok_or(GridMap3dError::BakeBudgetExceeded(s.token.chunk))?;
        }
    }
    Ok(())
}
fn facing_mask(
    s: &ResolvedChunkSnapshot,
    q: [i32; 3],
    world: CubeFace,
) -> (FaceOcclusionMask, bool) {
    let Some(ResolvedCell::Occupied { anchor, local }) = s.cell(q) else {
        return (FaceOcclusionMask::EMPTY, false);
    };
    let entry = s.palette().get(anchor.value.palette_id).unwrap();
    let r = anchor.value.orientation;
    let f = if r == GridOrientation::IDENTITY {
        world.opposite()
    } else {
        CubeFace::ALL
            .into_iter()
            .find(|&f| r.rotate_cube_face(f) == world.opposite())
            .unwrap()
    };
    let mask = if let Some((shape, _, _)) = entry.visual.block() {
        entry.occlusion.cube_face(local, shape, f)
    } else {
        entry
            .occlusion
            .0
            .get(&local)
            .map_or(FaceOcclusionMask::EMPTY, |row| row[f as usize])
    };
    (mask.rotate_cube(f, r), entry.solid_collider)
}
#[derive(Default)]
struct WalkBuilder {
    product: WalkableSurfaceProduct,
    weld: BTreeMap<[u32; 3], u32>,
}
impl WalkBuilder {
    fn push(&mut self, poly: &[Vec3]) {
        let mut ids = [0; 4];
        for (i, &v) in poly.iter().enumerate() {
            let key = v.to_array().map(|x| if x == 0. { 0 } else { x.to_bits() });
            ids[i] = *self.weld.entry(key).or_insert_with(|| {
                self.product.vertices.push(v);
                (self.product.vertices.len() - 1) as u32
            });
        }
        for i in 2..poly.len() {
            self.product.indices.push([ids[0], ids[i - 1], ids[i]]);
        }
    }
}
pub fn bake_chunk(s: &ResolvedChunkSnapshot) -> Result<GridChunkBakeOutput, GridMap3dError> {
    bake(s, true, true)
}

/// Skip collision, navigation and surface welding for presentation-only builds.
pub fn bake_render_chunk(
    s: &ResolvedChunkSnapshot,
    mode: TerrainMeshingMode,
    vertex_ao: bool,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    match mode {
        TerrainMeshingMode::CulledOnly => bake(s, false, vertex_ao),
    }
}

fn bake(
    s: &ResolvedChunkSnapshot,
    simulation: bool,
    vertex_ao: bool,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    if s.topology != GridTopology::Cube {
        return Err(GridMap3dError::UnsupportedTopology);
    }
    check_budget(s)?;
    let base = s
        .token
        .chunk
        .origin()
        .ok_or(GridMap3dError::CoordinateOverflow)?;
    let absolute = s
        .topology
        .local_origin(base, s.cell_size)
        .ok_or(GridMap3dError::InvalidCellSize)?;
    let origin = Vec3::from_array(absolute.map(|x| x as f32));
    if !origin.is_finite() {
        return Err(GridMap3dError::InvalidGeometry(base));
    }
    let mut render = RenderStreams::default();
    let mut kit_instances = Vec::new();
    let mut collision = NavBakeSourceGeometry::default();
    let mut nav_source = NavBakeSourceGeometry::default();
    let mut walk = WalkBuilder::default();
    for (p, cell) in s.interior() {
        let ResolvedCell::Occupied { anchor, local } = cell else {
            continue;
        };
        let e = s.palette().get(anchor.value.palette_id).unwrap();
        let Some((shape, slots, scale)) = e.visual.block() else {
            if p == anchor.coord
                && let VisualRepr::KitMesh {
                    mesh,
                    pivot_offset,
                    visual_bounds_overshoot,
                    double_sided,
                } = e.visual
            {
                kit_instances.push(GridKitInstance {
                    anchor: p,
                    palette_id: e.id,
                    mesh,
                    local_transform: kit_transform(s, anchor, pivot_offset)?,
                    reflected: anchor.value.orientation.is_reflected(),
                    visual_bounds_overshoot,
                    ambient_ao: ao::ambient(s, p),
                    cast_shadow: e.cast_shadow,
                    double_sided,
                });
            }
            continue;
        };
        if e.occlusion.is_open(local) {
            continue;
        }
        let r = anchor.value.orientation;
        let pos = Vec3::from_array(p.local().map(|v| v as f32));
        for polygon in unit_geometry(shape)? {
            let f = polygon.face;
            let world = r.rotate_cube_face(f);
            let outside = std::array::from_fn(|i| p.local()[i] + world.offset()[i]);
            let (hidden, blocked) = if polygon.boundary {
                let (other, solid) = facing_mask(s, outside, world);
                let hidden = e
                    .occlusion
                    .cube_face(local, shape, f)
                    .rotate_cube(f, r)
                    .culled_by(other);
                (hidden, hidden && solid)
            } else {
                (false, false)
            };
            if hidden && (!simulation || blocked) {
                continue;
            }
            let mut levels = [3; 4];
            let mut points = [Vec3::ZERO; 4];
            let poly = &mut points[..polygon.vertices.len()];
            for (i, (v, &unit)) in poly.iter_mut().zip(&polygon.vertices).enumerate() {
                if vertex_ao && !hidden {
                    // Choose the nearest lattice corner before orientation so
                    // exact half-step ties rotate with slabs and stairs.
                    levels[i] = ao::level(s, outside, world, r.transform_unit_point(unit.round()));
                }
                *v = (pos + r.transform_unit_point(unit)) * s.cell_size;
                if !v.is_finite() {
                    return Err(GridMap3dError::InvalidGeometry(p));
                }
            }
            if r.is_reflected() {
                levels[1..poly.len()].reverse();
                poly[1..].reverse()
            }
            let edge = poly[1].as_dvec3() - poly[0].as_dvec3();
            let cross = edge.cross(poly[2].as_dvec3() - poly[0].as_dvec3());
            let n = cross
                .try_normalize()
                .ok_or(GridMap3dError::InvalidGeometry(p))?
                .as_vec3();
            if simulation && !blocked {
                if e.solid_collider {
                    collision.push(poly)
                }
                if e.solid_collider || e.walkable_nav {
                    nav_source.push(poly)
                }
                if e.walkable_nav && polygon.walkable && cross.y > 0. {
                    walk.push(poly)
                }
            }
            if hidden {
                continue;
            }
            let mut slot = s.palette().binding(slots.for_face(f));
            slot.cast_shadow &= e.cast_shadow;
            let u = edge.normalize().as_vec3();
            let v = n.cross(u);
            let phase = Vec2::new(uv_phase(absolute, u, scale), uv_phase(absolute, v, scale));
            let base = render.vertices.len() as u32;
            let indices = render.groups.entry(slot).or_default();
            // All four-vertex envelopes are planar. Corner tops arrive as
            // two separate triangles and retain their volume-defining edge.
            let corner_top = f == CubeFace::PosY
                && matches!(
                    shape,
                    GridBlockShape::CornerInner | GridBlockShape::CornerOuter
                );
            if poly.len() == 4 && !corner_top && levels[0] + levels[2] < levels[1] + levels[3] {
                indices.extend([0, 1, 3, 1, 2, 3].map(|i| base + i));
            } else {
                indices.extend(triangles(base, poly.len()).flatten());
            }
            for (&point, level) in poly.iter().zip(levels) {
                if vertex_ao {
                    render
                        .colors
                        .push(Vec3::ONE.extend(ao::FACTORS[level as usize]));
                }
                let uv = Vec2::new(point.dot(u), point.dot(v)) * scale + phase;
                if !uv.is_finite() {
                    return Err(GridMap3dError::InvalidGeometry(p));
                }
                render.vertices.push(point);
                render.normals.push(n);
                render.tangents.push(u.extend(1.));
                render.uvs.push(uv);
            }
        }
    }
    let collision = Aabb3d::from_points(&collision.vertices).map(|bounds| GridChunkCollision3d {
        vertices: collision.vertices,
        indices: collision.indices,
        bounds,
    });
    Ok(GridChunkBakeOutput {
        origin,
        token: s.token,
        mesh: render.finish()?,
        kit_instances,
        collision,
        nav_source,
        walkable_surface: walk.product,
    })
}
