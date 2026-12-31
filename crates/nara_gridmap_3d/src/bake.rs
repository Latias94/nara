mod ao;
use crate::*;
use nara_asset::AssetProductRef;
use nara_asset::model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange};
use nara_core::{Aabb3d, Affine3A, Mat3, Vec2, Vec3, Vec4};
use std::collections::{BTreeMap, BTreeSet};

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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BakeOptions {
    /// Show whole cells by discrete Y layer. Simulation always uses the complete map.
    pub floor_slice: Option<FloorLayerSlice>,
    /// Include collision, navigation source and welded walkable surfaces.
    pub simulation: bool,
    pub vertex_ao: bool,
    /// When vertex AO is enabled, only these slots receive non-unity alpha.
    /// None enables all slots, preserving the default bake behavior.
    pub slot_vertex_ao: Option<BTreeSet<GridMaterialSlotId>>,
}
impl Default for BakeOptions {
    fn default() -> Self {
        Self {
            floor_slice: None,
            simulation: true,
            vertex_ao: true,
            slot_vertex_ao: None,
        }
    }
}
impl BakeOptions {
    pub(crate) fn ao_for(&self, id: GridMaterialSlotId) -> bool {
        self.vertex_ao
            && self
                .slot_vertex_ao
                .as_ref()
                .is_none_or(|slots| slots.contains(&id))
    }
}

fn check_budget(
    s: SnapshotView<'_>,
    options: &BakeOptions,
    emit_render: bool,
) -> Result<(), GridMap3dError> {
    // Bound uncullable envelopes. Allow for Vec growth, both grouped and flattened
    // indices, and a distinct B-tree entry (key, index and node slack) per weld.
    const WELD: usize = 4 * size_of::<([u32; 3], u32)>();
    let hex = s.topology.is_hex();
    let corners = if hex { 6 } else { 4 };
    let indices = (corners - 2) * size_of::<[u32; 3]>();
    let attributes =
        size_of::<(Vec3, Vec3, Vec4, Vec2)>() + usize::from(options.vertex_ao) * size_of::<Vec4>();
    let draw = 2 * (corners * attributes + 2 * indices);
    let surface = 2 * (corners * size_of::<Vec3>() + indices);
    let welded = surface + corners * WELD;
    let mut remaining = 256 * 1024 * 1024usize;
    let exceeded = || GridMap3dError::BakeBudgetExceeded(s.token.chunk);
    for (p, cell) in s.interior() {
        let ResolvedCell::Occupied { anchor, local } = cell else {
            continue;
        };
        let e = s.palette().get(anchor.value.palette_id).unwrap();
        let block = e.visual.block();
        if emit_render && block.is_none() && anchor.coord == p {
            remaining = remaining
                .checked_sub(2 * size_of::<GridKitInstance>())
                .ok_or_else(exceeded)?;
        }
        if e.occlusion.is_open(local) || (block.is_none() && !hex) {
            continue;
        }
        let shape = block.map_or(GridBlockShape::Solid, |b| b.0);
        // Each stair strip has a tread, a riser and two sides. A hex ring
        // adds at most four wall segments at its corners and flat ends.
        let (faces, tops) = match shape {
            GridBlockShape::Stairs { steps } => {
                let steps = usize::from(steps);
                (4 * steps + if hex { 4 } else { 2 }, steps)
            }
            GridBlockShape::CornerInner | GridBlockShape::CornerOuter => (7, 2),
            _ if hex => (8, 1),
            _ => (6, 1),
        };
        let mut bytes = if emit_render && block.is_some() {
            draw
        } else {
            0
        };
        if options.simulation {
            let source = if hex { welded } else { surface };
            if e.solid_collider {
                bytes += source;
            }
            if e.solid_collider || e.walkable_nav {
                bytes += source;
            }
            if e.walkable_nav {
                remaining = remaining
                    .checked_sub(welded.checked_mul(tops).ok_or_else(exceeded)?)
                    .ok_or_else(exceeded)?;
            }
        }
        remaining = remaining
            .checked_sub(bytes.checked_mul(faces).ok_or_else(exceeded)?)
            .ok_or_else(exceeded)?;
    }
    Ok(())
}
fn facing_mask(s: SnapshotView<'_>, q: [i32; 3], world: CubeFace) -> (FaceOcclusionMask, bool) {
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
        push_welded(
            poly,
            &mut self.weld,
            &mut self.product.vertices,
            &mut self.product.indices,
        );
    }
}
pub fn bake_chunk(s: &ResolvedChunkSnapshot) -> Result<GridChunkBakeOutput, GridMap3dError> {
    bake_chunk_with_options(s, BakeOptions::default())
}

/// Skip collision, navigation and surface welding for presentation-only builds.
pub fn bake_render_chunk(
    s: &ResolvedChunkSnapshot,
    mode: TerrainMeshingMode,
    vertex_ao: bool,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    match mode {
        TerrainMeshingMode::CulledOnly => bake_chunk_with_options(
            s,
            BakeOptions {
                simulation: false,
                vertex_ao,
                ..Default::default()
            },
        ),
    }
}

/// Bake a Cube or Hex chunk with the requested streams and material AO policy.
pub fn bake_chunk_with_options(
    s: &ResolvedChunkSnapshot,
    options: impl std::borrow::Borrow<BakeOptions>,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    let options = options.borrow();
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
    if let Some(slice) = options.floor_slice {
        let mut draw = bake_prepared(
            SnapshotView::sliced(s, base.y, slice),
            &BakeOptions {
                simulation: false,
                ..options.clone()
            },
            true,
            base,
            absolute,
            origin,
        )?;
        if options.simulation {
            let full = bake_prepared(
                SnapshotView::full(s, base.y),
                options,
                false,
                base,
                absolute,
                origin,
            )?;
            draw.collision = full.collision;
            draw.nav_source = full.nav_source;
            draw.walkable_surface = full.walkable_surface;
        }
        return Ok(draw);
    }
    bake_prepared(
        SnapshotView::full(s, base.y),
        options,
        true,
        base,
        absolute,
        origin,
    )
}

fn bake_prepared(
    s: SnapshotView<'_>,
    options: &BakeOptions,
    emit_render: bool,
    base: GridCellCoord,
    absolute: [f64; 3],
    origin: Vec3,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    check_budget(s, options, emit_render)?;
    if s.topology.is_hex() {
        return crate::hex::bake_prepared(s, options, emit_render, base, absolute, origin);
    }
    let simulation = options.simulation;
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
            if emit_render
                && p == anchor.coord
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
                    local_transform: kit_transform(s.snapshot, anchor, pivot_offset)?,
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
            let draw_face = emit_render && !hidden;
            if !draw_face && (!simulation || blocked) {
                continue;
            }
            let slot_id = slots.for_face(f);
            let sample_ao = draw_face && options.ao_for(slot_id);
            let mut levels = [3; 4];
            let mut points = [Vec3::ZERO; 4];
            let poly = &mut points[..polygon.vertices.len()];
            for (i, (v, &unit)) in poly.iter_mut().zip(&polygon.vertices).enumerate() {
                if sample_ao {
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
            if !draw_face {
                continue;
            }
            let mut slot = s.palette().binding(slot_id);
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
                if options.vertex_ao {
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
