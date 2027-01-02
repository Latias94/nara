//! Map-local, indexed tactical overlays. Patterns are real geometry so stock
//! vertex-color materials can display them without a custom shader.
mod arc;
use nara_core::{Vec2, Vec3, Vec4};
use nara_gridmap_3d::{
    GridCellCoord, GridMap3dError as Error, HexFace, MeshAsset, MeshAttributes,
    TACTICAL_SUBSTEPS_PER_CELL, TacticalGridGraph, TacticalSpanId as Span,
};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TacticalOverlayStyle {
    pub normal_bias: f32,
    pub layer_stack_step: f32,
    /// Inclusive walking height. Layer offsets are applied after the cut.
    pub floor_cutaway_max_substeps: Option<i64>,
}
impl Default for TacticalOverlayStyle {
    fn default() -> Self {
        Self {
            normal_bias: 0.025,
            layer_stack_step: 0.008,
            floor_cutaway_max_substeps: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TacticalPatternKind {
    Solid,
    BorderFrame,
    DiagonalHatch,
    CrossHatch,
    DottedArc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TacticalMarkerKind {
    Target,
    Flank,
    HighGround,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Primitive {
    Reachable,
    Threat,
    Danger,
    Marker(TacticalMarkerKind),
    Arc(Span),
}

/// Linear RGBA, local UV0, and one discrete pattern per vertex. UV1.x carries
/// the pattern discriminant on upload. Empty selections produce no draw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TacticalOverlayMesh {
    pub positions: Vec<Vec3>,
    pub normals: Vec<Vec3>,
    pub uvs: Vec<Vec2>,
    pub colors: Vec<Vec4>,
    pub patterns: Vec<TacticalPatternKind>,
    pub indices: Vec<u32>,
}
impl TacticalOverlayMesh {
    pub fn into_mesh_asset(self) -> Result<Option<MeshAsset>, Error> {
        if self.positions.is_empty() {
            return Ok(None);
        }
        let attributes = MeshAttributes {
            normals: Some(self.normals),
            tex_coords_0: Some(self.uvs),
            tex_coords_1: Some(
                self.patterns
                    .into_iter()
                    .map(|p| Vec2::new(p as u8 as f32, 0.))
                    .collect(),
            ),
            colors: Some(self.colors),
            ..Default::default()
        };
        Ok(Some(MeshAsset::new(
            self.positions,
            self.indices,
            attributes,
        )?))
    }
    #[cfg(feature = "render")]
    pub fn into_mesh3d(self) -> Result<Option<nara_render_data_3d::Mesh3d>, Error> {
        Ok(self
            .into_mesh_asset()?
            .map(nara_render_data_3d::Mesh3d::from_mesh))
    }

    fn polygon(
        &mut self,
        vertices: &[(Vec3, Vec2)],
        color: Vec4,
        pattern: TacticalPatternKind,
    ) -> Result<(), Error> {
        if vertices.len() < 3 {
            return Ok(());
        }
        if self.positions.len() + vertices.len() > 1 << 21 {
            return Err(Error::EditBudgetExceeded);
        }
        let start = self.positions.len() as u32;
        let a = vertices[0].0;
        let normal = (vertices[1].0 - a)
            .cross(vertices[2].0 - a)
            .try_normalize()
            .ok_or(Error::InvalidOverlayGeometry)?;
        for &(pos, uv) in vertices {
            if !pos.is_finite() || !uv.is_finite() {
                return Err(Error::InvalidOverlayGeometry);
            }
            self.positions.push(pos);
            self.normals.push(normal);
            self.uvs.push(uv);
            self.colors.push(color);
            self.patterns.push(pattern);
        }
        for i in 2..vertices.len() as u32 {
            self.indices.extend([start, start + i - 1, start + i]);
        }
        Ok(())
    }
}

const CYAN: Vec4 = Vec4::new(0.02, 0.82, 1., 0.95);
const CRIMSON: Vec4 = Vec4::new(1., 0.035, 0.12, 0.95);
const GOLD: Vec4 = Vec4::new(1., 0.68, 0.06, 1.);

pub struct TacticalOverlayBuilder<'a> {
    graph: &'a TacticalGridGraph,
    style: TacticalOverlayStyle,
    items: BTreeSet<(Primitive, Span)>,
}
impl<'a> TacticalOverlayBuilder<'a> {
    pub fn new(graph: &'a TacticalGridGraph, style: TacticalOverlayStyle) -> Self {
        Self {
            graph,
            style,
            items: BTreeSet::new(),
        }
    }
    pub fn reachable(&mut self, span: Span) -> &mut Self {
        self.items.insert((Primitive::Reachable, span));
        self
    }
    pub fn threat(&mut self, span: Span) -> &mut Self {
        self.items.insert((Primitive::Threat, span));
        self
    }
    pub fn danger(&mut self, span: Span) -> &mut Self {
        self.items.insert((Primitive::Danger, span));
        self
    }
    pub fn marker(&mut self, span: Span, kind: TacticalMarkerKind) -> &mut Self {
        self.items.insert((Primitive::Marker(kind), span));
        self
    }
    pub fn path(&mut self, waypoints: impl IntoIterator<Item = Span>) -> &mut Self {
        let mut iter = waypoints.into_iter();
        if let Some(mut from) = iter.next() {
            for to in iter {
                if from != to {
                    self.items.insert((Primitive::Arc(to), from));
                }
                from = to;
            }
        }
        self
    }

    /// Select tile centers in a map-local XZ sector. Pass LOS-filtered spans
    /// when an overwatch ability is occluded by walls.
    pub fn threat_sector(
        &mut self,
        origin: Span,
        facing: Vec2,
        half_angle_radians: f32,
        range: f32,
        candidates: impl IntoIterator<Item = Span>,
    ) -> Result<&mut Self, Error> {
        let forward = facing
            .try_normalize()
            .ok_or(Error::InvalidOverlayGeometry)?;
        if !(0.0..=std::f32::consts::PI).contains(&half_angle_radians)
            || !range.is_finite()
            || range < 0.
        {
            return Err(Error::InvalidOverlayGeometry);
        }
        let center = self.center(origin)?;
        let mut hits = BTreeSet::new();
        for id in candidates {
            let diff = self.center(id)? - center;
            let offset = Vec2::new(diff.x, diff.z);
            let distance = offset.length();
            if distance > 0.
                && distance <= range
                && offset.dot(forward) >= distance * half_angle_radians.cos()
            {
                hits.insert((Primitive::Threat, id));
            }
        }
        self.items.extend(hits);
        Ok(self)
    }
    fn center(&self, id: Span) -> Result<Vec3, Error> {
        let span = self.graph.span(id).ok_or(Error::InvalidTacticalSpan(id))?;
        self.graph
            .topology()
            .span_local_center(span.id, self.graph.cell_size())
            .ok_or(Error::InvalidOverlayGeometry)
    }
    fn visible(&self, id: Span) -> bool {
        self.style
            .floor_cutaway_max_substeps
            .is_none_or(|limit| id.floor_substeps <= limit)
    }
    fn lift(&self, layer: u8) -> f32 {
        self.style.normal_bias + self.style.layer_stack_step * f32::from(layer)
    }

    /// Sorted deduplication makes output independent of hash iteration order.
    pub fn build(&self) -> Result<TacticalOverlayMesh, Error> {
        if [self.style.normal_bias, self.style.layer_stack_step]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.)
        {
            return Err(Error::InvalidOverlayGeometry);
        }
        let mut mesh = TacticalOverlayMesh::default();
        let ring = match self.graph.topology().hex_corners(
            GridCellCoord::default(),
            Vec3::ONE,
            HexFace::NegY,
        ) {
            Some(points) => points
                .map(|[x, _, z]| Vec2::new(x as f32, z as f32))
                .to_vec(),
            None => vec![
                Vec2::new(0.5, 0.5),
                Vec2::new(0.5, -0.5),
                Vec2::new(-0.5, -0.5),
                Vec2::new(-0.5, 0.5),
            ],
        };
        for &(item, id) in &self.items {
            if !self.visible(id) {
                continue;
            }
            let center = self.center(id)?;
            if let Primitive::Arc(to) = item {
                if self.visible(to) {
                    self.arc(&mut mesh, id, to)?;
                }
                continue;
            }
            let size = self.graph.cell_size();
            let mut draw = |points: &[Vec2], layer, color, pattern| {
                let y = center.y + self.lift(layer);
                if y <= center.y || (layer > 0 && y <= center.y + self.lift(layer - 1)) {
                    return Err(Error::InvalidOverlayGeometry);
                }
                let poly: Vec<_> = points
                    .iter()
                    .map(|p| {
                        (
                            Vec3::new(center.x + p.x * size.x, y, center.z + p.y * size.z),
                            *p * 0.5 + Vec2::splat(0.5),
                        )
                    })
                    .collect();
                mesh.polygon(&poly, color, pattern)
            };
            use TacticalPatternKind::*;
            let scaled = |scale: f32| ring.iter().map(|p| *p * scale).collect::<Vec<_>>();
            match item {
                Primitive::Reachable | Primitive::Threat | Primitive::Danger => {
                    let (layer, scale, color) = match item {
                        Primitive::Reachable => (0, 0.96, CYAN),
                        Primitive::Threat => (1, 0.85, CRIMSON),
                        _ => (2, 0.74, CRIMSON),
                    };
                    let outer = scaled(scale);
                    let inner = scaled(scale - 0.08);
                    for i in 0..ring.len() {
                        let j = (i + 1) % ring.len();
                        draw(
                            &[outer[i], outer[j], inner[j], inner[i]],
                            layer,
                            color,
                            BorderFrame,
                        )?;
                    }
                    if item == Primitive::Reachable {
                        draw(&inner, layer, CYAN.with_w(0.14), Solid)?;
                    } else {
                        let cross = item == Primitive::Danger;
                        for axis in 0..=u8::from(cross) {
                            let pattern = if cross { CrossHatch } else { DiagonalHatch };
                            for stripe in hatch(&inner, axis == 1) {
                                draw(&stripe, layer + axis, CRIMSON.with_w(0.72), pattern)?;
                            }
                        }
                    }
                }
                Primitive::Marker(kind) => {
                    let layer = 4 + kind as u8;
                    let diamond = [Vec2::X, Vec2::NEG_Y, Vec2::NEG_X, Vec2::Y];
                    match kind {
                        TacticalMarkerKind::Target => {
                            for i in 0..4 {
                                let (a, b) = (diamond[i], diamond[(i + 1) % 4]);
                                draw(
                                    &[a * 0.31, b * 0.31, b * 0.22, a * 0.22],
                                    layer,
                                    GOLD,
                                    BorderFrame,
                                )?;
                            }
                            draw(&diamond.map(|v| v * 0.08), layer, GOLD, Solid)?;
                        }
                        TacticalMarkerKind::Flank => {
                            for s in [-1., 1.] {
                                draw(
                                    &[
                                        Vec2::new(0.04 * s, 0.),
                                        Vec2::new(0.3 * s, 0.19 * s),
                                        Vec2::new(0.3 * s, -0.19 * s),
                                    ],
                                    layer,
                                    GOLD,
                                    Solid,
                                )?;
                            }
                        }
                        TacticalMarkerKind::HighGround => {
                            for y in [-0.13, 0.1] {
                                for s in [-1., 1.] {
                                    let a = Vec2::new(0., y - 0.1);
                                    let b = Vec2::new(s * 0.26, y + 0.06);
                                    let d = Vec2::Y * 0.09;
                                    let mut points = [a, a + d, b + d, b];
                                    if s < 0. {
                                        points.reverse();
                                    }
                                    draw(&points, layer, GOLD, Solid)?;
                                }
                            }
                        }
                    }
                }
                Primitive::Arc(_) => unreachable!(),
            }
        }
        Ok(mesh)
    }
}

// Clip each stripe against the convex tile rather than relying on texture alpha.
fn hatch(ring: &[Vec2], reverse: bool) -> Vec<Vec<Vec2>> {
    let axis = Vec2::new(1., if reverse { -1. } else { 1. });
    let mut stripes = Vec::new();
    for i in -4..=4 {
        let center = i as f32 * 0.21;
        let mut polygon = ring.to_vec();
        for sign in [-1., 1.] {
            let mut clipped = Vec::new();
            for j in 0..polygon.len() {
                let a = polygon[j];
                let b = polygon[(j + 1) % polygon.len()];
                let dist = |p: Vec2| sign * (axis.dot(p) - center) - 0.023;
                let (da, db) = (dist(a), dist(b));
                if da <= 0. {
                    clipped.push(a);
                }
                if da * db < 0. {
                    clipped.push(a.lerp(b, da / (da - db)));
                }
            }
            polygon = clipped;
        }
        if polygon.len() >= 3 {
            stripes.push(polygon);
        }
    }
    stripes
}
