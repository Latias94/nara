mod ao;
use crate::mesh_builder::{RenderStreams, WeldedSurface, triangles};
use crate::*;
use nara_asset::AssetProductRef;
use nara_asset::model::MeshAsset;
use nara_core::{Aabb3d, Affine3A, Mat3, Vec2, Vec3, Vec4};
use std::collections::BTreeSet;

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

const BAKE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
enum EstimateScope<'a> {
    Full(&'a BakeOptions),
    WalkableOnly,
}

// At most 4096 envelopes of 1024 faces. Accumulate in u64 even on Wasm.
fn estimated_bytes(s: SnapshotView<'_>, scope: EstimateScope<'_>) -> u64 {
    // Bound uncullable envelopes. Allow for Vec growth, both grouped and flattened
    // indices, and a distinct B-tree entry (key, index and node slack) per weld.
    const WELD: usize = 4 * size_of::<([u32; 3], u32)>();
    let hex = s.topology.is_hex();
    let corners = if hex { 6 } else { 4 };
    let indices = (corners - 2) * size_of::<[u32; 3]>();
    let surface = 2 * (corners * size_of::<Vec3>() + indices);
    let welded = surface + corners * WELD;
    let mut cost = 0u64;
    let options = match scope {
        EstimateScope::Full(options) => Some(options),
        EstimateScope::WalkableOnly => None,
    };
    let draw = options.map_or(0, |opts| {
        let attributes =
            size_of::<(Vec3, Vec3, Vec4, Vec2)>() + usize::from(opts.vertex_ao) * size_of::<Vec4>();
        2 * (corners * attributes + 2 * indices)
    });
    for (p, cell) in s.interior() {
        let ResolvedCell::Occupied { anchor, local } = cell else {
            continue;
        };
        let e = s.palette().get(anchor.value.palette_id).unwrap();
        let block = e.visual.block();
        let Some(options) = options else {
            if !e.walkable_nav || e.occlusion.is_open(local) || (block.is_none() && !hex) {
                continue;
            }
            let shape = block.map_or(GridBlockShape::Solid, |b| b.0);
            let tops = match shape {
                GridBlockShape::Stairs { steps } => usize::from(steps),
                GridBlockShape::CornerInner | GridBlockShape::CornerOuter => 2,
                _ => 1,
            };
            cost += (welded * tops) as u64;
            continue;
        };
        let emit_render = options
            .floor_slice
            .is_none_or(|slice| slice.admits_cell(p.y, anchor, e));
        if emit_render && block.is_none() && anchor.coord == p {
            cost += 2 * size_of::<GridKitInstance>() as u64;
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
                cost += (welded * tops) as u64;
            }
        }
        cost += (bytes * faces) as u64;
    }
    cost
}
fn prepare_bake_frame(
    s: &ResolvedChunkSnapshot,
) -> Result<(GridCellCoord, [f64; 3], Vec3), GridMap3dError> {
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
    Ok((base, absolute, origin))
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
pub fn bake_chunk(s: &ResolvedChunkSnapshot) -> Result<GridChunkBakeOutput, GridMap3dError> {
    bake_chunk_with_options(s, BakeOptions::default())
}

/// Extract only the welded walkable surface for Cube or Hex chunks, skipping vertex AO,
/// render streams, kit instances, collision geometry, and navigation source geometry.
///
/// # Validation Contract
///
/// Validates chunk metadata, walkable-surface memory budgets, and the emitted walkable polygons
/// only. Intentionally omits render-only streams, side-face degeneration checks, and
/// collider-thickness ([`MIN_SOLID_THICKNESS_3D`]) checks—matching Cube [`bake_chunk`], which
/// delegates collider thickness validation to collision synthesis
/// ([`synthesize_chunk_collision`]).
pub fn bake_walkable_surface(
    s: &ResolvedChunkSnapshot,
) -> Result<WalkableSurfaceProduct, GridMap3dError> {
    let (base, _, _) = prepare_bake_frame(s)?;
    let full = SnapshotView::full(s, base.y);
    if estimated_bytes(full, EstimateScope::WalkableOnly) > BAKE_BYTES {
        return Err(GridMap3dError::BakeBudgetExceeded(s.token.chunk));
    }
    if s.topology.is_hex() {
        return crate::hex::bake_walkable(full, base);
    }
    bake_walkable_cube(full)
}

fn bake_walkable_cube(s: SnapshotView<'_>) -> Result<WalkableSurfaceProduct, GridMap3dError> {
    let mut walk = WeldedSurface::default();
    for (p, cell) in s.interior() {
        let ResolvedCell::Occupied { anchor, local } = cell else {
            continue;
        };
        let e = s.palette().get(anchor.value.palette_id).unwrap();
        let Some((shape, _, _)) = e.visual.block() else {
            continue;
        };
        if !e.walkable_nav || e.occlusion.is_open(local) {
            continue;
        }
        let r = anchor.value.orientation;
        let pos = Vec3::from_array(p.local().map(|v| v as f32));
        for polygon in unit_walkable_geometry_at(shape, p)? {
            let f = polygon.face;
            let world = r.rotate_cube_face(f);
            if polygon.boundary {
                let outside = std::array::from_fn(|i| p.local()[i] + world.offset()[i]);
                let (other, solid) = facing_mask(s, outside, world);
                let blocked = solid
                    && e.occlusion
                        .cube_face(local, shape, f)
                        .rotate_cube(f, r)
                        .culled_by(other);
                if blocked {
                    continue;
                }
            }
            let mut points = [Vec3::ZERO; 4];
            let poly = &mut points[..polygon.vertices.len()];
            for (v, &unit) in poly.iter_mut().zip(&polygon.vertices) {
                *v = (pos + r.transform_unit_point(unit)) * s.cell_size;
                if !v.is_finite() {
                    return Err(GridMap3dError::InvalidGeometry(p));
                }
            }
            if r.is_reflected() {
                poly[1..].reverse();
            }
            let edge = poly[1].as_dvec3() - poly[0].as_dvec3();
            let cross = edge.cross(poly[2].as_dvec3() - poly[0].as_dvec3());
            cross
                .try_normalize()
                .ok_or(GridMap3dError::InvalidGeometry(p))?;
            if cross.y > 0. {
                walk.push(poly);
            }
        }
    }
    Ok(walk.into_walkable())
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
    let (base, absolute, origin) = prepare_bake_frame(s)?;
    let full = SnapshotView::full(s, base.y);
    // Price visible draws and complete simulation together before either pass.
    if estimated_bytes(full, EstimateScope::Full(options)) > BAKE_BYTES {
        return Err(GridMap3dError::BakeBudgetExceeded(s.token.chunk));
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
            let full = bake_prepared(full, options, false, base, absolute, origin)?;
            draw.collision = full.collision;
            draw.nav_source = full.nav_source;
            draw.walkable_surface = full.walkable_surface;
        }
        return Ok(draw);
    }
    bake_prepared(full, options, true, base, absolute, origin)
}

fn bake_prepared(
    s: SnapshotView<'_>,
    options: &BakeOptions,
    emit_render: bool,
    base: GridCellCoord,
    absolute: [f64; 3],
    origin: Vec3,
) -> Result<GridChunkBakeOutput, GridMap3dError> {
    if s.topology.is_hex() {
        return crate::hex::bake_prepared(s, options, emit_render, base, absolute, origin);
    }
    let simulation = options.simulation;
    let mut render = RenderStreams::default();
    let mut kit_instances = Vec::new();
    let mut collision = NavBakeSourceGeometry::default();
    let mut nav_source = NavBakeSourceGeometry::default();
    let mut walk = WeldedSurface::default();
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
        for polygon in unit_geometry_at(shape, p)? {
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
            // Non-planar corner tops arrive as separate triangles.
            render.polygon(slot, &levels[..poly.len()]);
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
        walkable_surface: walk.into_walkable(),
    })
}
