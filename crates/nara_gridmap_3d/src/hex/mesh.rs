use super::*;
use crate::mesh_builder::{RenderStreams, WeldedSurface};
use FaceOcclusionMask as Mask;
use GridBlockShape::*;
use HexFace::{NegY, PosY};
use envelope::Facet;
use nara_core::{Aabb3d, Affine3A, Mat3, Vec2};

// Authored slots are Cartesian. Resolve the dominant axis of the local face
// normal before applying orientation and nonuniform cell scale.
fn material(t: GridTopology, f: HexFace) -> CubeFace {
    use CubeFace::{NegX, NegZ, PosX, PosZ};
    match f {
        PosY => CubeFace::PosY,
        NegY => CubeFace::NegY,
        _ if t == GridTopology::HexPointyPrism => [PosX, NegZ, NegZ, NegX, PosZ, PosZ][f as usize],
        _ => [PosX, PosX, NegZ, NegX, NegX, PosZ][f as usize],
    }
}

fn default_mask(shape: GridBlockShape, f: HexFace) -> Mask {
    match (shape, f) {
        (Slab { height }, PosY) if height < 1. => Mask::EMPTY,
        (BridgeDeck { thickness }, NegY) if thickness < 1. => Mask::EMPTY,
        (Stairs { steps: 2.. }, NegY) => Mask::exact(63),
        (Stairs { steps: 2.. }, _) => Mask {
            coverage_out: if f == PosY { 63 } else { 255 },
            occlusion_in: 0,
        },
        (_, PosY | NegY) => Mask::exact(63),
        _ => Mask::for_shape(shape, CubeFace::PosX),
    }
}

#[derive(Clone, Copy)]
struct Piece<'a> {
    entry: &'a GridPaletteEntry,
    local: [u8; 3],
    anchor: ResolvedAnchor,
}
impl<'a> Piece<'a> {
    fn lookup(s: SnapshotView<'a>, p: Cell) -> Option<Self> {
        let ResolvedCell::Occupied { anchor, local } = s.cell(p.array())? else {
            return None;
        };
        let entry = s.snapshot.palette().get(anchor.value.palette_id)?;
        Some(Self {
            entry,
            local,
            anchor,
        })
    }
    fn at(s: SnapshotView<'a>, p: Cell) -> Option<Self> {
        Self::lookup(s, p).filter(|piece| !piece.entry.occlusion.is_open(piece.local))
    }
    fn mask(self, t: GridTopology, f: HexFace) -> Mask {
        let mask = self.entry.occlusion.0.get(&self.local).map_or_else(
            || {
                self.entry
                    .visual
                    .block()
                    .map_or(Mask::EMPTY, |(shape, _, _)| default_mask(shape, f))
            },
            |row| row[f as usize],
        );
        mask.rotate_hex(f, self.anchor.value.orientation, t)
            .unwrap_or_default()
    }
    fn facing(self, t: GridTopology, world: HexFace) -> Mask {
        let r = self.anchor.value.orientation;
        let local = if r == GridOrientation::IDENTITY {
            world
        } else {
            let Some(f) = HexFace::ALL
                .into_iter()
                .find(|&f| r.rotate_hex_face(t, f) == Some(world))
            else {
                return Mask::EMPTY;
            };
            f
        };
        self.mask(t, local)
    }
}

fn occludes(s: SnapshotView<'_>, p: Cell, side: HexFace, vertical: Option<HexFace>) -> bool {
    let Some(neighbor) = p.hex_neighbor(side) else {
        return false;
    };
    let (q, face) = match vertical {
        Some(cap) => {
            let Some(layer) = neighbor.hex_neighbor(cap) else {
                return false;
            };
            (layer, cap.opposite())
        }
        None => (neighbor, side.opposite()),
    };
    Piece::at(s, q).is_some_and(|other| {
        other.entry.solid_collider && other.facing(s.topology, face).occlusion_in != 0
    })
}

// Each horizontal neighbor contributes to two corners at anchor height.
fn ambient(s: SnapshotView<'_>, p: Cell) -> f32 {
    let blocked: [usize; 6] =
        std::array::from_fn(|i| usize::from(occludes(s, p, HexFace::ALL[i], None)));
    (0..6)
        .map(|i| [1., 0.8, 0.6][blocked[i] + blocked[(i + 1) % 6]])
        .sum::<f32>()
        / 6.
}

// Each corner touches two other columns. Cap AO samples those columns in
// the outside layer. Wall AO also sees the neighbor above or below the face.
fn ao(s: SnapshotView<'_>, p: Cell, face: HexFace, point: Point) -> f32 {
    let corners = ring(s.topology).unwrap();
    let distance =
        |i: usize| (corners[i][0] - point[0]).powi(2) + (corners[i][2] - point[2]).powi(2);
    let i = (0..6)
        .min_by(|&a, &b| distance(a).total_cmp(&distance(b)))
        .unwrap();
    let sides = [HexFace::ALL[i], HexFace::ALL[(i + 5) % 6]];
    let vertical = if point[1] >= 0.5 { PosY } else { NegY };
    let above_or_below = |side| occludes(s, p, side, Some(vertical));
    let count = if matches!(face, PosY | NegY) {
        sides
            .into_iter()
            .filter(|&side| above_or_below(side))
            .count()
    } else {
        let side = if sides[0] == face { sides[1] } else { sides[0] };
        usize::from(occludes(s, p, side, None))
            + usize::from(above_or_below(face))
            + usize::from(above_or_below(side))
    };
    [1., 0.8, 0.6, 0.35][count]
}

#[derive(Default)]
struct Streams {
    render: RenderStreams,
    collision: WeldedSurface,
    nav: WeldedSurface,
    walk: WeldedSurface,
    kits: Vec<GridKitInstance>,
    absolute: Point,
    vertex_ao: bool,
}

#[derive(PartialEq)]
struct Policy {
    slot: Option<GridMaterialBinding>,
    scale: f32,
    collision: bool,
    nav: bool,
    walk: bool,
}
struct Polygon {
    cell: Cell,
    policy: Policy,
    vertices: Vec<Vec3>,
    alpha: Vec<f32>,
}
impl Polygon {
    fn extend(&mut self, above: &Self) -> bool {
        let a = &mut self.vertices;
        let b = &above.vertices;
        if self.policy != above.policy
            || a[3] != b[0]
            || a[2] != b[1]
            || self.alpha != above.alpha
            || self.alpha[3] != self.alpha[0]
            || self.alpha[2] != self.alpha[1]
        {
            return false;
        }
        a[2..].copy_from_slice(&b[2..]);
        true
    }
}
impl Streams {
    fn push(&mut self, poly: Polygon) -> Result<(), Error> {
        let Polygon {
            cell,
            policy,
            vertices,
            alpha,
        } = poly;
        let invalid = || Error::InvalidGeometry(cell);
        let origin = vertices[0].as_dvec3();
        let edge = vertices[1].as_dvec3() - origin;
        let normal = edge
            .cross(vertices[2].as_dvec3() - origin)
            .try_normalize()
            .ok_or_else(invalid)?
            .as_vec3();
        if policy.collision {
            self.collision.push(&vertices);
        }
        if policy.nav {
            self.nav.push(&vertices);
        }
        if policy.walk && normal.y > 0. {
            self.walk.push(&vertices);
        }
        let Some(slot) = policy.slot else {
            return Ok(());
        };
        let u = if normal.y.abs() > 0.999 {
            Vec3::X
        } else {
            Vec3::Y.cross(normal).normalize()
        };
        let v = normal.cross(u);
        let phase = Vec2::new(
            uv_phase(self.absolute, u, policy.scale),
            uv_phase(self.absolute, v, policy.scale),
        );
        self.render.polygon(slot, &alpha);
        for (point, ao) in vertices.into_iter().zip(alpha) {
            let uv = Vec2::new(point.dot(u), point.dot(v)) * policy.scale + phase;
            if !uv.is_finite() {
                return Err(invalid());
            }
            self.render.vertices.push(point);
            self.render.normals.push(normal);
            self.render.tangents.push(u.extend(1.));
            self.render.uvs.push(uv);
            if self.vertex_ao {
                self.render.colors.push(Vec3::ONE.extend(ao));
            }
        }
        Ok(())
    }
    fn finish(self, token: PublicationToken, origin: Vec3) -> Result<GridChunkBakeOutput, Error> {
        let mesh = self.render.finish()?;
        let NavBakeSourceGeometry { vertices, indices } = self.collision.data;
        let collision = Aabb3d::from_points(&vertices).map(|bounds| GridChunkCollision3d {
            vertices,
            indices,
            bounds,
        });

        Ok(GridChunkBakeOutput {
            token,
            origin,
            mesh,
            collision,
            kit_instances: self.kits,
            nav_source: self.nav.data,
            walkable_surface: self.walk.into_walkable(),
        })
    }
}

pub(crate) fn kit_transform(
    s: &ResolvedChunkSnapshot,
    a: ResolvedAnchor,
    pivot: Vec3,
) -> Result<Affine3A, Error> {
    let r = a.value.orientation;
    let code = r.raw() & 31;
    let roll = code >= 6;
    let h = 3f32.sqrt() * 0.5;
    let (c, sin) = [
        (1., 0.),
        (0.5, h),
        (-0.5, h),
        (-1., 0.),
        (-0.5, -h),
        (0.5, -h),
    ][usize::from(code % 6)];
    let x = if roll != r.is_reflected() { -1. } else { 1. };
    let y = if roll { -1. } else { 1. };
    let m = Mat3::from_cols(
        Vec3::new(c, 0., -sin) * x * s.cell_size,
        Vec3::Y * y * s.cell_size.y,
        Vec3::new(sin, 0., c) * s.cell_size,
    );
    let [q, y, r] = a.coord.local();
    let center = s
        .topology
        .hex_center(Cell::new(q, y, r), s.cell_size)
        .ok_or(Error::InvalidCellSize)?;
    let pos = Vec3::from_array(center.map(|v| v as f32)) + m * (pivot - Vec3::Y * 0.5);
    let transform = Affine3A::from_mat3_translation(m, pos);
    let det = m.determinant();
    if !transform.is_finite() || !det.is_finite() || det == 0. || !transform.inverse().is_finite() {
        return Err(Error::InvalidGeometry(a.coord));
    }
    Ok(transform)
}

fn visibility(
    s: SnapshotView<'_>,
    p: Cell,
    piece: Piece<'_>,
    facet: &Facet,
    proxies: Option<&GridKitCollisionProxies>,
) -> (bool, bool) {
    let e = piece.entry;
    let mut hidden = false;
    let mut blocked = false;
    if facet.boundary
        && let Some(other) = p.hex_neighbor(facet.world).and_then(|q| Piece::at(s, q))
    {
        let own = piece.mask(s.topology, facet.local);
        let opposing = other
            .facing(s.topology, facet.world.opposite())
            .align_opposite_hex(facet.world);
        hidden = own.culled_by(opposing);
        // Solid kits have a footprint proxy even if they have no visual masks.
        let proxy = |entry: &GridPaletteEntry, mask: Mask| {
            if entry.visual.block().is_none() {
                default_mask(Solid, facet.world)
            } else {
                mask
            }
        };
        blocked = other.entry.solid_collider
            && !(other.entry.visual.block().is_none()
                && proxies.is_some_and(|kits| kits.0.contains_key(&other.entry.id)))
            && proxy(e, own).culled_by(proxy(other.entry, opposing));
    }
    (hidden, blocked)
}

pub(crate) fn collision_faces(
    s: &ResolvedChunkSnapshot,
    p: Cell,
    proxies: &GridKitCollisionProxies,
    mut emit: impl FnMut(&[Vec3]) -> Result<(), Error>,
) -> Result<(), Error> {
    let view = SnapshotView::full(s, 0);
    let [x, y, z] = p.local();
    let local = Cell::new(x, y, z);
    let piece = Piece::at(view, local).ok_or(Error::InvalidPiece(p))?;
    let shape = piece.entry.visual.block().map_or(Solid, |v| v.0);
    envelope::check_thickness(shape, s, piece.anchor.value.orientation, p)?;
    let base = s
        .topology
        .local_origin(local, s.cell_size)
        .ok_or(Error::InvalidCellSize)?;
    for facet in envelope::facets(s.topology, piece.anchor.value.orientation, shape, p)? {
        if visibility(view, local, piece, &facet, Some(proxies)).1 {
            continue;
        }
        let vertices: Vec<_> = facet
            .points
            .into_iter()
            .map(|point| Vec3::from_array(project(base, point, s.cell_size).map(|x| x as f32)))
            .collect();
        emit(&vertices)?;
    }
    Ok(())
}

fn polygon(
    s: SnapshotView<'_>,
    p: Cell,
    piece: Piece<'_>,
    facet: Facet,
    options: &BakeOptions,
    emit_render: bool,
) -> Result<Option<Polygon>, Error> {
    let e = piece.entry;
    let block = e.visual.block();
    let (hidden, blocked) = visibility(s, p, piece, &facet, None);
    let slot = block
        .filter(|_| emit_render && !hidden)
        .map(|(_, faces, _)| {
            let mut binding = s
                .palette()
                .binding(faces.for_face(material(s.topology, facet.local)));
            binding.cast_shadow &= e.cast_shadow;
            binding
        });
    let policy = Policy {
        slot,
        scale: block.map_or(1., |b| b.2),
        collision: options.simulation && !blocked && e.solid_collider,
        nav: options.simulation && !blocked && (e.solid_collider || e.walkable_nav),
        walk: options.simulation
            && !blocked
            && e.walkable_nav
            && facet.local == PosY
            && facet.world == PosY,
    };
    if slot.is_none() && !policy.nav {
        return Ok(None);
    }
    let base = s
        .topology
        .local_origin(p, s.cell_size)
        .ok_or(Error::InvalidCellSize)?;
    let mut vertices = Vec::with_capacity(facet.points.len());
    let mut alpha = Vec::with_capacity(facet.points.len());
    let sample_ao = slot.is_some_and(|b| options.ao_for(b.slot));
    for point in facet.points {
        let v = Vec3::from_array(project(base, point, s.cell_size).map(|x| x as f32));
        if !v.is_finite() {
            return Err(Error::InvalidGeometry(piece.anchor.coord));
        }
        vertices.push(v);
        alpha.push(if sample_ao {
            ao(s, p, facet.world, point)
        } else {
            1.
        });
    }
    if (facet.world as usize) < 6 && vertices[0].y > vertices[2].y {
        vertices.rotate_left(2);
        alpha.rotate_left(2);
    }
    Ok(Some(Polygon {
        cell: piece.anchor.coord,
        policy,
        vertices,
        alpha,
    }))
}

/// Bake only the interior, sampling the resolved halo for culling and AO.
/// Slopes and cube corner wedges have no hex height profile and are rejected.
pub fn bake_hex_chunk(s: &ResolvedChunkSnapshot) -> Result<GridChunkBakeOutput, Error> {
    if !s.topology.is_hex() {
        return Err(Error::UnsupportedTopology);
    }
    bake_chunk(s)
}

pub(crate) fn bake_prepared(
    s: SnapshotView<'_>,
    options: &BakeOptions,
    emit_render: bool,
    base: Cell,
    absolute: Point,
    origin: Vec3,
) -> Result<GridChunkBakeOutput, Error> {
    let mut out = Streams {
        absolute,
        vertex_ao: options.vertex_ao,
        ..Default::default()
    };
    for z in 0..16 {
        for x in 0..16 {
            let mut walls: [Option<Polygon>; 6] = Default::default();
            for y in 0..16 {
                let local = Cell::new(x, y, z);
                let Some(piece) = Piece::lookup(s, local) else {
                    continue;
                };
                let p = base
                    .checked_add(local.array())
                    .ok_or(Error::CoordinateOverflow)?;
                let e = piece.entry;
                if emit_render
                    && let VisualRepr::KitMesh {
                        mesh,
                        pivot_offset,
                        visual_bounds_overshoot,
                        double_sided,
                    } = e.visual
                    && piece.anchor.coord == p
                {
                    let ambient_ao = ambient(s, local);
                    out.kits.push(GridKitInstance {
                        anchor: p,
                        palette_id: e.id,
                        mesh,
                        local_transform: kit_transform(s.snapshot, piece.anchor, pivot_offset)?,
                        reflected: piece.anchor.value.orientation.is_reflected(),
                        visual_bounds_overshoot,
                        ambient_ao,
                        cast_shadow: e.cast_shadow,
                        double_sided,
                    });
                }
                if e.occlusion.is_open(piece.local)
                    || (!options.simulation && (!emit_render || e.visual.block().is_none()))
                {
                    continue;
                }
                let shape = e.visual.block().map_or(Solid, |v| v.0);
                if options.simulation && e.solid_collider {
                    envelope::check_thickness(
                        shape,
                        s.snapshot,
                        piece.anchor.value.orientation,
                        p,
                    )?;
                }
                for facet in envelope::facets(s.topology, piece.anchor.value.orientation, shape, p)?
                {
                    let side = facet.world as usize;
                    let Some(poly) = polygon(s, local, piece, facet, options, emit_render)? else {
                        continue;
                    };
                    if shape == Solid && side < 6 {
                        let wall = &mut walls[side];
                        if wall.as_mut().is_some_and(|prev| prev.extend(&poly)) {
                            continue;
                        }
                        if let Some(prev) = wall.replace(poly) {
                            out.push(prev)?;
                        }
                    } else {
                        out.push(poly)?;
                    }
                }
            }
            for wall in walls.into_iter().flatten() {
                out.push(wall)?;
            }
        }
    }
    out.finish(s.token, origin)
}

pub(crate) fn bake_walkable(
    s: SnapshotView<'_>,
    base: Cell,
) -> Result<WalkableSurfaceProduct, Error> {
    let mut walk = WeldedSurface::default();
    let mut vertices = Vec::with_capacity(6);
    for z in 0..16 {
        for x in 0..16 {
            for y in 0..16 {
                let local = Cell::new(x, y, z);
                let Some(piece) = Piece::lookup(s, local) else {
                    continue;
                };
                let e = piece.entry;
                if !e.walkable_nav || e.occlusion.is_open(piece.local) {
                    continue;
                }
                let p = base
                    .checked_add(local.array())
                    .ok_or(Error::CoordinateOverflow)?;
                let shape = e.visual.block().map_or(Solid, |v| v.0);
                let cell_origin = s
                    .topology
                    .local_origin(local, s.cell_size)
                    .ok_or(Error::InvalidCellSize)?;
                for facet in
                    envelope::walkable_facets(s.topology, piece.anchor.value.orientation, shape, p)?
                {
                    if visibility(s, local, piece, &facet, None).1 {
                        continue;
                    }
                    vertices.clear();
                    for point in facet.points {
                        let v = Vec3::from_array(
                            project(cell_origin, point, s.cell_size).map(|x| x as f32),
                        );
                        if !v.is_finite() {
                            return Err(Error::InvalidGeometry(piece.anchor.coord));
                        }
                        vertices.push(v);
                    }
                    let origin = vertices[0].as_dvec3();
                    let edge = vertices[1].as_dvec3() - origin;
                    let normal = edge
                        .cross(vertices[2].as_dvec3() - origin)
                        .try_normalize()
                        .ok_or(Error::InvalidGeometry(piece.anchor.coord))?
                        .as_vec3();
                    if normal.y > 0. {
                        walk.push(&vertices);
                    }
                }
            }
        }
    }
    Ok(walk.into_walkable())
}
