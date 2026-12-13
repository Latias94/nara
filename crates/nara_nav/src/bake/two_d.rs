use std::collections::{BTreeMap, BTreeSet};

use glam::DVec2;
use nara_asset::tilemap::TileSetAsset;
use nara_core::Vec2;
use nara_scene::components::{TilemapSource, TilemapSourceError};
use rstar::{AABB, RTree, RTreeObject};
use serde::{Deserialize, Serialize};
use spade::{
    ConstrainedDelaunayTriangulation, Point2, Triangulation, handles::FixedUndirectedEdgeHandle,
};

use crate::{
    NavAreaId, NavAreaMask, NavMesh2dAsset, NavMeshError, OffMeshLink2d,
    asset::{MAX_COORDINATE, MAX_ROWS},
    filter::{AREA_COUNT, DEFAULT_AREA_COSTS},
    query2d::surface::orient,
};

mod grid;
mod source;

pub use source::register_nav_2d_importer;

/// Polygon geometry in world XY. Rings may use either winding and may repeat their first
/// vertex once to close the ring.
#[derive(Clone, Debug)]
pub struct NavBake2dInput {
    /// Walkable outer rings and islands inside holes. Rings can meet at isolated corners.
    pub walkable: Vec<Vec<Vec2>>,
    /// Obstacle rings inside walkable space. Axis-aligned rectangular holes are unioned before
    /// baking. Other rings may meet at corners but cannot cross or share edges.
    pub holes: Vec<Vec<Vec2>>,
    /// Area labels, clipped to walkable space. Later regions take precedence in overlaps.
    pub regions: Vec<NavAreaPolygon2d>,
    pub area_costs: [f32; AREA_COUNT],
    /// Link endpoints are resolved against the baked surface, including its clearance.
    pub off_mesh_links: Vec<OffMeshLink2d>,
}

impl Default for NavBake2dInput {
    fn default() -> Self {
        Self {
            walkable: Vec::new(),
            holes: Vec::new(),
            regions: Vec::new(),
            area_costs: DEFAULT_AREA_COSTS,
            off_mesh_links: Vec::new(),
        }
    }
}

impl NavBake2dInput {
    /// Appends a rectangular obstacle rotated counterclockwise in radians about its center.
    pub fn add_rect_obstacle(
        &mut self,
        center: Vec2,
        half_extents: Vec2,
        rotation: f32,
    ) -> Result<&mut Self, NavBake2dError> {
        if !half_extents.is_finite()
            || !half_extents.cmpgt(Vec2::ZERO).all()
            || !rotation.is_finite()
        {
            return Err(NavBake2dError::InvalidObstacle);
        }
        let orientation = Vec2::from_angle(rotation);
        let corners = [
            Vec2::NEG_ONE,
            Vec2::new(1.0, -1.0),
            Vec2::ONE,
            Vec2::new(-1.0, 1.0),
        ];
        self.add_obstacle(
            corners
                .map(|corner| center + orientation.rotate(corner * half_extents))
                .into(),
        )
    }

    /// Appends a polygonal circle with `segments` equally spaced corners.
    pub fn add_circle_obstacle(
        &mut self,
        center: Vec2,
        radius: f32,
        segments: usize,
    ) -> Result<&mut Self, NavBake2dError> {
        if segments > MAX_ROWS {
            return Err(NavBake2dError::TooLarge);
        }
        if segments < 3 || !radius.is_finite() || radius <= 0.0 {
            return Err(NavBake2dError::InvalidObstacle);
        }
        let increment = std::f32::consts::TAU / segments as f32;
        self.add_obstacle(
            (0..segments)
                .map(|index| center + radius * Vec2::from_angle(index as f32 * increment))
                .collect(),
        )
    }

    /// Appends a polygon obstacle in world XY. The bake validates its topology.
    pub fn add_polygon_obstacle(&mut self, vertices: &[Vec2]) -> Result<&mut Self, NavBake2dError> {
        self.add_obstacle(vertices.to_vec())
    }

    fn add_obstacle(&mut self, vertices: Vec<Vec2>) -> Result<&mut Self, NavBake2dError> {
        if vertices.len() > MAX_ROWS {
            return Err(NavBake2dError::TooLarge);
        }
        if vertices.len() < 3
            || vertices
                .iter()
                .any(|point| !valid_coordinate(point.as_dvec2()))
        {
            return Err(NavBake2dError::InvalidObstacle);
        }
        self.holes.push(vertices);
        Ok(self)
    }

    /// Extracts walkable space from a finite tile grid. The origin is the lower-left corner of
    /// cell `(0, 0)`, and Y increases with the row index. Solid edge tiles trim the outer boundary.
    /// Diagonal contacts share a corner only and do not connect separate walkable islands.
    pub fn from_solid_grid(
        width: usize,
        height: usize,
        tile_size: f32,
        origin: Vec2,
        is_solid: impl Fn(usize, usize) -> bool,
    ) -> Result<Self, NavBake2dError> {
        Self::from_grid(
            width,
            height,
            Vec2::splat(tile_size),
            origin.as_dvec2(),
            is_solid,
        )
    }

    /// Bakes in the authored tilemap's local XY coordinates. Occupied cells whose tiles are
    /// ordinary solids block navigation. Empty cells and one-way platforms are walkable.
    pub fn from_tilemap(
        tilemap: &TilemapSource,
        tileset: &TileSetAsset,
    ) -> Result<Self, NavBake2dError> {
        tilemap.validate()?;
        tilemap.validate_tile_indices(tileset.tiles.len())?;
        let width = tilemap.width as usize;
        let tile_origin = DVec2::new(f64::from(tilemap.origin_x), f64::from(tilemap.origin_y));
        Self::from_grid(
            width,
            tilemap.height as usize,
            tilemap.tile_size,
            tile_origin * tilemap.tile_size.as_dvec2(),
            |column, row| {
                tilemap.cells.0[row * width + column]
                    .checked_sub(1)
                    .is_some_and(|index| {
                        let tile = tileset.tiles[usize::from(index)];
                        tile.solid && !tile.one_way
                    })
            },
        )
    }

    fn from_grid(
        width: usize,
        height: usize,
        tile_size: Vec2,
        origin: DVec2,
        is_solid: impl Fn(usize, usize) -> bool,
    ) -> Result<Self, NavBake2dError> {
        grid::check_size(width, height)?;
        if !tile_size.is_finite() || tile_size.min_element() <= 0.0 || !origin.is_finite() {
            return Err(NavBake2dError::InvalidGrid);
        }
        let axis = |start: f64, step: f32, count| {
            let coordinates: Vec<_> = (0..=count)
                .map(|index| (start + index as f64 * f64::from(step)) as f32)
                .collect();
            (coordinates.windows(2).all(|pair| pair[0] < pair[1])
                && coordinates
                    .iter()
                    .all(|&value| valid_coordinate(DVec2::new(f64::from(value), 0.0))))
            .then_some(coordinates)
            .ok_or(NavBake2dError::InvalidGrid)
        };
        let columns = axis(origin.x, tile_size.x, width)?;
        let rows = axis(origin.y, tile_size.y, height)?;
        let rings = grid::extract(&columns, &rows, |column, row| !is_solid(column, row))?;
        Ok(Self {
            walkable: rings.filled,
            holes: rings.cutouts,
            ..Self::default()
        })
    }
}

/// A simple polygon that labels the walkable triangles it covers.
#[derive(Clone, Debug, PartialEq)]
pub struct NavAreaPolygon2d {
    pub vertices: Vec<Vec2>,
    pub area: NavAreaId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NavBake2dSettings {
    /// Finite, non-negative clearance from walls and holes, in scene units. Defaults to zero.
    pub agent_radius: f32,
}

/// A contour's zero-based position in its input list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavBake2dContour {
    Walkable(usize),
    Hole(usize),
    Region(usize),
}

impl NavBake2dContour {
    fn is_boundary(self) -> bool {
        !matches!(self, Self::Region(_))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavBake2dError {
    #[error("2D navigation agent radius must be finite and non-negative")]
    InvalidSettings,
    #[error("2D navigation obstacle needs finite coordinates and positive dimensions")]
    InvalidObstacle,
    #[error("2D navigation grid needs positive dimensions and distinct finite tile lines")]
    InvalidGrid,
    #[error(transparent)]
    Tilemap(#[from] TilemapSourceError),
    #[error("2D navigation baking exceeds its contour or mesh row limit")]
    TooLarge,
    #[error("2D navigation baking found no walkable triangles")]
    Empty,
    #[error("2D navigation contour {contour:?} has an invalid vertex at {vertex}")]
    InvalidVertex {
        contour: NavBake2dContour,
        vertex: usize,
    },
    #[error("2D navigation contour {0:?} needs at least three distinct corners and nonzero area")]
    DegenerateContour(NavBake2dContour),
    #[error("2D navigation contour {0:?} intersects or touches itself")]
    SelfIntersectingContour(NavBake2dContour),
    #[error("2D navigation boundaries {first:?} and {second:?} overlap or touch")]
    OverlappingBoundaries {
        first: NavBake2dContour,
        second: NavBake2dContour,
    },
    #[error("2D navigation hole {0} must lie strictly inside a walkable island")]
    InvalidHole(usize),
    #[error("2D navigation region {index} has area {area:?}, outside 0..64")]
    InvalidRegionArea { index: usize, area: NavAreaId },
    #[error("2D navigation clearance folds, collapses, or cannot be represented in the mesh")]
    Clearance,
    #[error("2D navigation constraint intersections cannot be represented in the mesh")]
    ConstraintPrecision,
    #[error("2D navigation triangulation failed: {0}")]
    Triangulation(#[from] spade::InsertionError),
    #[error(transparent)]
    Asset(#[from] NavMeshError),
}

/// Bakes a constrained Delaunay triangle mesh. The clearance offset shrinks islands and
/// expands holes with mitered corners. Offsets that change the boundary topology are rejected.
///
/// Region boundaries may cross or share edges with other regions and with walls or holes.
/// Intersections are rounded to the asset's `Vec2` precision and shared by both constraints.
/// Rounded contours that collapse, fold, or still cross between vertices return an error.
pub fn bake_nav_mesh_2d(
    mut input: NavBake2dInput,
    settings: NavBake2dSettings,
) -> Result<NavMesh2dAsset, NavBake2dError> {
    let radius = f64::from(settings.agent_radius);
    if !radius.is_finite() || radius < 0.0 {
        return Err(NavBake2dError::InvalidSettings);
    }
    if input.walkable.is_empty() {
        return Err(NavBake2dError::Empty);
    }
    let mut contours = input_contours(&input)?;
    let walkable_count = input.walkable.len();
    if grid::merge_rectangles(&mut input, &contours[..walkable_count])? {
        contours = input_contours(&input)?;
    }
    let edges = index_edges(&contours);
    validate_contours(&contours, &edges)?;

    let (contours, edges) = match prepare_contours(&contours, &edges, radius, false) {
        Err(NavBake2dError::Clearance) => prepare_contours(&contours, &edges, radius, true)?,
        result => result?,
    };
    let BakedSurface {
        vertices,
        triangles,
        areas,
    } = triangulate(&contours, &edges)?;
    Ok(NavMesh2dAsset::new(vertices, triangles)?.with_navigation(
        areas,
        input.area_costs,
        input.off_mesh_links,
    )?)
}

#[derive(Clone)]
struct Contour {
    id: NavBake2dContour,
    vertices: Vec<DVec2>,
    area: NavAreaId,
}

impl Contour {
    fn sides(&self) -> impl Iterator<Item = [DVec2; 2]> + '_ {
        self.vertices
            .iter()
            .copied()
            .zip(self.vertices.iter().copied().cycle().skip(1))
            .map(|(start, end)| [start, end])
    }

    fn winding(&self) -> f64 {
        // For a simple ring, the lowest leftmost corner turns in the winding direction.
        let mut index = 0;
        for (candidate, &point) in self.vertices.iter().enumerate().skip(1) {
            let lowest = self.vertices[index];
            if point.y < lowest.y || (point.y == lowest.y && point.x < lowest.x) {
                index = candidate;
            }
        }
        let count = self.vertices.len();
        let corner = self.vertices[index];
        let previous = self.vertices[(index + count - 1) % count];
        let next = self.vertices[(index + 1) % count];
        orient(corner, next, previous)
    }
}

fn input_contours(input: &NavBake2dInput) -> Result<Vec<Contour>, NavBake2dError> {
    let walkable = input.walkable.iter().enumerate().map(|(index, vertices)| {
        (
            NavBake2dContour::Walkable(index),
            vertices.as_slice(),
            NavAreaId::default(),
        )
    });
    let holes = input.holes.iter().enumerate().map(|(index, vertices)| {
        (
            NavBake2dContour::Hole(index),
            vertices.as_slice(),
            NavAreaId::default(),
        )
    });
    let regions = input.regions.iter().enumerate().map(|(index, region)| {
        (
            NavBake2dContour::Region(index),
            region.vertices.as_slice(),
            region.area,
        )
    });

    let mut rows = 0_usize;
    walkable
        .chain(holes)
        .chain(regions)
        .map(|(id, mut points, area)| {
            if points.len() > 1 && points.first() == points.last() {
                points = &points[..points.len() - 1];
            }
            rows = rows.saturating_add(points.len());
            if rows > MAX_ROWS {
                return Err(NavBake2dError::TooLarge);
            }
            if points.len() < 3 {
                return Err(NavBake2dError::DegenerateContour(id));
            }
            if let NavBake2dContour::Region(index) = id
                && !NavAreaMask::ALL.contains(area)
            {
                return Err(NavBake2dError::InvalidRegionArea { index, area });
            }
            let vertices = points
                .iter()
                .enumerate()
                .map(|(vertex, &point)| {
                    let point = point.as_dvec2();
                    valid_coordinate(point)
                        .then_some(point)
                        .ok_or(NavBake2dError::InvalidVertex {
                            contour: id,
                            vertex,
                        })
                })
                .collect::<Result<_, _>>()?;
            Ok(Contour { id, vertices, area })
        })
        .collect()
}

fn valid_coordinate(point: DVec2) -> bool {
    point.is_finite()
        && point.abs().max_element() <= f64::from(MAX_COORDINATE)
        && spade::validate_vertex(&Point2::new(point.x, point.y)).is_ok()
}

#[derive(Clone, Copy)]
struct Edge {
    contour: usize,
    side: usize,
    start: DVec2,
    end: DVec2,
}

impl Edge {
    fn direction(self) -> DVec2 {
        self.end - self.start
    }

    fn side_of(self, point: DVec2) -> f64 {
        orient(self.start, self.end, point)
    }

    fn contains(self, point: DVec2) -> bool {
        self.side_of(point) == 0.0
            && point.cmpge(self.start.min(self.end)).all()
            && point.cmple(self.start.max(self.end)).all()
    }

    fn crosses(self, other: Self) -> bool {
        fn opposite(a: f64, b: f64) -> bool {
            (a < 0.0 && b > 0.0) || (a > 0.0 && b < 0.0)
        }

        opposite(self.side_of(other.start), self.side_of(other.end))
            && opposite(other.side_of(self.start), other.side_of(self.end))
    }

    fn crossing_point(self, other: Self) -> DVec2 {
        let other_direction = other.direction();
        let fraction = (other.start - self.start).perp_dot(other_direction)
            / self.direction().perp_dot(other_direction);
        let lower = self.start.min(self.end).max(other.start.min(other.end));
        let upper = self.start.max(self.end).min(other.start.max(other.end));
        // A fixed axis coordinate comes directly from the intersecting bounds.
        (self.start + fraction * self.direction()).clamp(lower, upper)
    }

    fn intersects(self, other: Self) -> bool {
        self.contains(other.start)
            || self.contains(other.end)
            || other.contains(self.start)
            || other.contains(self.end)
            || self.crosses(other)
    }

    fn invalid_boundary_contact(self, other: Self, contours: &[Contour]) -> bool {
        if !self.intersects(other) {
            return false;
        }
        let Some(shared) = [self.start, self.end]
            .into_iter()
            .find(|&point| point == other.start || point == other.end)
        else {
            return true;
        };
        let rays = |edge: Self| {
            let points = &contours[edge.contour].vertices;
            let index = edge.side + usize::from(edge.end == shared);
            let count = points.len();
            [
                points[(index + count - 1) % count] - shared,
                points[(index + 1) % count] - shared,
            ]
        };
        let [first, last] = rays(self);
        let [incoming, outgoing] = rays(other);
        if [first, last].into_iter().any(|along| {
            [incoming, outgoing]
                .into_iter()
                .any(|across| orient(DVec2::ZERO, along, across) == 0.0 && along.dot(across) > 0.0)
        }) {
            return true;
        }
        let inside_wedge = |ray| {
            let after_first = orient(DVec2::ZERO, first, ray) > 0.0;
            let before_last = orient(DVec2::ZERO, ray, last) > 0.0;
            if orient(DVec2::ZERO, first, last) >= 0.0 {
                after_first && before_last
            } else {
                after_first || before_last
            }
        };
        inside_wedge(incoming) != inside_wedge(outgoing)
    }

    fn distance_squared_to(self, other: Self) -> f64 {
        if self.intersects(other) {
            return 0.0;
        }
        self.point_distance_squared(other.start)
            .min(self.point_distance_squared(other.end))
            .min(other.point_distance_squared(self.start))
            .min(other.point_distance_squared(self.end))
    }

    fn point_distance_squared(self, point: DVec2) -> f64 {
        let direction = self.direction();
        let from_start = point - self.start;
        let projection = from_start.dot(direction);
        let length_squared = direction.length_squared();
        if projection <= 0.0 {
            from_start.length_squared()
        } else if projection >= length_squared {
            point.distance_squared(self.end)
        } else {
            self.side_of(point).powi(2) / length_squared
        }
    }
}

impl RTreeObject for Edge {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(self.start.to_array(), self.end.to_array())
    }
}

fn index_edges(contours: &[Contour]) -> RTree<Edge> {
    RTree::bulk_load(
        contours
            .iter()
            .enumerate()
            .flat_map(|(contour, ring)| {
                ring.sides()
                    .enumerate()
                    .map(move |(side, [start, end])| Edge {
                        contour,
                        side,
                        start,
                        end,
                    })
            })
            .collect(),
    )
}

fn ray_crossings(edges: &RTree<Edge>, point: DVec2) -> impl Iterator<Item = &Edge> {
    let ray = AABB::from_corners(point.to_array(), [f64::from(MAX_COORDINATE), point.y]);
    // Half-open Y ranges count a vertex shared by two sides only once per crossing.
    edges
        .locate_in_envelope_intersecting(ray)
        .filter(move |edge| {
            let start_above = edge.start.y > point.y;
            let end_above = edge.end.y > point.y;
            start_above != end_above
                && if end_above {
                    edge.side_of(point) > 0.0
                } else {
                    edge.side_of(point) < 0.0
                }
        })
}

fn containing_contours(edges: &RTree<Edge>, point: DVec2, inside: &mut BTreeSet<usize>) {
    inside.clear();
    for edge in ray_crossings(edges, point) {
        if !inside.insert(edge.contour) {
            inside.remove(&edge.contour);
        }
    }
}

fn validate_contours(contours: &[Contour], edges: &RTree<Edge>) -> Result<(), NavBake2dError> {
    for contour in contours {
        let origin = contour.vertices[0];
        let baseline = contour.vertices[1];
        if contour.sides().any(|[start, end]| start == end)
            || contour.vertices[2..]
                .iter()
                .all(|&point| orient(origin, baseline, point) == 0.0)
        {
            return Err(NavBake2dError::DegenerateContour(contour.id));
        }
    }
    for edge in edges.iter() {
        let contour = &contours[edge.contour];
        let count = contour.vertices.len();
        let next_side = (edge.side + 1) % count;
        let next = contour.vertices[(next_side + 1) % count];
        if edge.side_of(next) == 0.0 && edge.direction().dot(next - edge.end) < 0.0 {
            return Err(NavBake2dError::SelfIntersectingContour(contour.id));
        }
        for other in edges.locate_in_envelope_intersecting(edge.envelope()) {
            if (edge.contour, edge.side) >= (other.contour, other.side) {
                continue;
            }
            let other_id = contours[other.contour].id;
            if edge.contour == other.contour {
                let adjacent = other.side == next_side || (other.side + 1) % count == edge.side;
                if !adjacent && edge.intersects(*other) {
                    return Err(NavBake2dError::SelfIntersectingContour(contour.id));
                }
            } else if contour.id.is_boundary()
                && other_id.is_boundary()
                && edge.invalid_boundary_contact(*other, contours)
            {
                return Err(NavBake2dError::OverlappingBoundaries {
                    first: contour.id,
                    second: other_id,
                });
            }
        }
    }

    let mut inside = BTreeSet::new();
    for (index, contour) in contours.iter().enumerate() {
        if contour.winding() == 0.0 {
            return Err(NavBake2dError::DegenerateContour(contour.id));
        }
        if !contour.id.is_boundary() {
            continue;
        }
        containing_contours(
            edges,
            contour.vertices[0].midpoint(contour.vertices[1]),
            &mut inside,
        );
        inside.remove(&index);
        let enclosing = |walkable| {
            inside.iter().copied().filter(move |&other| {
                let id = contours[other].id;
                id.is_boundary() && matches!(id, NavBake2dContour::Walkable(_)) == walkable
            })
        };
        let walkable = enclosing(true).count();
        let holes = enclosing(false).count();
        if let NavBake2dContour::Hole(hole) = contour.id
            && walkable == 0
        {
            return Err(NavBake2dError::InvalidHole(hole));
        }
        if walkable != holes + usize::from(matches!(contour.id, NavBake2dContour::Hole(_))) {
            let other = enclosing(walkable > holes).next().unwrap();
            return Err(NavBake2dError::OverlappingBoundaries {
                first: contour.id,
                second: contours[other].id,
            });
        }
    }
    Ok(())
}

fn prepare_contours(
    source: &[Contour],
    source_edges: &RTree<Edge>,
    radius: f64,
    pad_rounding: bool,
) -> Result<(Vec<Contour>, RTree<Edge>), NavBake2dError> {
    let mut contours = source.to_vec();
    if radius > 0.0 {
        for contour in &mut contours {
            if contour.id.is_boundary() {
                contour.vertices = offset_contour(contour, radius, pad_rounding)?;
            }
        }
    }
    let mut edges = index_edges(&contours);
    if radius > 0.0 {
        validate_contours(&contours, &edges).map_err(|_| NavBake2dError::Clearance)?;
    }
    if contours.iter().any(|contour| !contour.id.is_boundary()) {
        split_constraints(&mut contours, &edges)?;
        edges = index_edges(&contours);
        validate_contours(&contours, &edges).map_err(|_| NavBake2dError::ConstraintPrecision)?;
    }
    if radius > 0.0 {
        verify_clearance(source, source_edges, &contours, &edges, radius)?;
    }
    Ok((contours, edges))
}

fn offset_contour(
    contour: &Contour,
    radius: f64,
    pad_rounding: bool,
) -> Result<Vec<DVec2>, NavBake2dError> {
    let mut distance = radius;
    if pad_rounding {
        // Allow for rounding both miter corners and any later region intersections to Vec2.
        let scale = contour
            .vertices
            .iter()
            .map(|point| point.abs().max_element())
            .fold(radius, f64::max);
        distance += 2.0 * scale * f64::from(f32::EPSILON);
    }
    let counterclockwise = contour.winding() > 0.0;
    if counterclockwise != matches!(contour.id, NavBake2dContour::Walkable(_)) {
        distance = -distance;
    }
    let count = contour.vertices.len();
    let offset = contour
        .vertices
        .iter()
        .enumerate()
        .map(|(index, &corner)| {
            let previous = contour.vertices[(index + count - 1) % count];
            let next = contour.vertices[(index + 1) % count];
            let before = (corner - previous).normalize().perp();
            let after = (next - corner).normalize().perp();
            let point = corner + (before + after) * (distance / (1.0 + before.dot(after)));
            let snapped = point.as_vec2().as_dvec2();
            valid_coordinate(snapped)
                .then_some(snapped)
                .ok_or(NavBake2dError::Clearance)
        })
        .collect::<Result<Vec<_>, _>>()?;

    for (index, [start, end]) in contour.sides().enumerate() {
        if (offset[(index + 1) % count] - offset[index]).dot(end - start) <= 0.0 {
            return Err(NavBake2dError::Clearance);
        }
    }
    Ok(offset)
}

fn verify_clearance(
    source: &[Contour],
    source_edges: &RTree<Edge>,
    contours: &[Contour],
    edges: &RTree<Edge>,
    radius: f64,
) -> Result<(), NavBake2dError> {
    let margin = DVec2::splat(radius);
    let radius_squared = radius * radius;
    for edge in edges
        .iter()
        .filter(|edge| contours[edge.contour].id.is_boundary())
    {
        let nearby = AABB::from_corners(
            (edge.start.min(edge.end) - margin).to_array(),
            (edge.start.max(edge.end) + margin).to_array(),
        );
        if source_edges
            .locate_in_envelope_intersecting(nearby)
            .any(|original| {
                source[original.contour].id.is_boundary()
                    && edge.distance_squared_to(*original) < radius_squared
            })
        {
            return Err(NavBake2dError::Clearance);
        }
    }

    // With no crossings, these containment checks keep each offset on the walkable side.
    for (index, (original, offset)) in source.iter().zip(contours).enumerate() {
        let (boundary, point) = match original.id {
            NavBake2dContour::Walkable(_) => (source_edges, offset.vertices[0]),
            NavBake2dContour::Hole(_) => (edges, original.vertices[0]),
            NavBake2dContour::Region(_) => continue,
        };
        let crossings = ray_crossings(boundary, point)
            .filter(|edge| edge.contour == index)
            .count();
        if crossings.is_multiple_of(2) {
            return Err(NavBake2dError::Clearance);
        }
    }
    Ok(())
}

type VertexKey = [u32; 2];

fn vertex_key(point: DVec2) -> VertexKey {
    point
        .as_vec2()
        .to_array()
        .map(|value| if value == 0.0 { 0 } else { value.to_bits() })
}

fn vertex_from_key(key: VertexKey) -> Vec2 {
    Vec2::from_array(key.map(f32::from_bits))
}

fn split_constraints(contours: &mut [Contour], edges: &RTree<Edge>) -> Result<(), NavBake2dError> {
    let mut splits = contours
        .iter()
        .map(|contour| vec![BTreeSet::new(); contour.vertices.len()])
        .collect::<Vec<_>>();
    let mut rows = edges.size();
    let mut add_split = |edge: Edge, point: DVec2| {
        if point != edge.start && point != edge.end {
            let direction = edge.direction();
            let distance = (point - edge.start).dot(direction);
            if !(0.0 < distance && distance < direction.length_squared()) {
                return Err(NavBake2dError::ConstraintPrecision);
            }
            rows += usize::from(splits[edge.contour][edge.side].insert(vertex_key(point)));
            if rows > MAX_ROWS {
                return Err(NavBake2dError::TooLarge);
            }
        }
        Ok(())
    };

    for &edge in edges.iter() {
        for &other in edges.locate_in_envelope_intersecting(edge.envelope()) {
            if edge.contour >= other.contour
                || (contours[edge.contour].id.is_boundary()
                    && contours[other.contour].id.is_boundary())
            {
                continue;
            }
            if edge.crosses(other) {
                let intersection = edge.crossing_point(other);
                let point = intersection.as_vec2().as_dvec2();
                if !valid_coordinate(point) {
                    return Err(NavBake2dError::ConstraintPrecision);
                }
                add_split(edge, point)?;
                add_split(other, point)?;
            } else {
                // Endpoints split T-junctions and collinear shared segments into identical edges.
                for (segment, adjacent) in [(edge, other), (other, edge)] {
                    for point in [adjacent.start, adjacent.end] {
                        if segment.contains(point) {
                            add_split(segment, point)?;
                        }
                    }
                }
            }
        }
    }

    for (contour, splits) in contours.iter_mut().zip(splits) {
        let mut vertices = Vec::new();
        for ([start, end], splits) in contour.sides().zip(splits) {
            vertices.push(start);
            let first_split = vertices.len();
            vertices.extend(
                splits
                    .into_iter()
                    .map(|key| vertex_from_key(key).as_dvec2()),
            );
            vertices[first_split..].sort_by(|a, b| {
                let along = |point: DVec2| (point - start).dot(end - start);
                along(*a).total_cmp(&along(*b))
            });
        }
        contour.vertices = vertices;
    }
    Ok(())
}

struct BakedSurface {
    vertices: Vec<Vec2>,
    triangles: Vec<[u32; 3]>,
    areas: Vec<NavAreaId>,
}

type Cdt = ConstrainedDelaunayTriangulation<Point2<f64>>;
type EdgeContours = BTreeMap<FixedUndirectedEdgeHandle, Vec<usize>>;

fn classify_faces(
    cdt: &Cdt,
    contours: &[Contour],
    edge_contours: &EdgeContours,
) -> Vec<Option<NavAreaId>> {
    let mut visited = vec![false; cdt.num_all_faces()];
    let mut areas = vec![None; cdt.num_all_faces()];
    visited[cdt.outer_face().index()] = true;
    let mut pending = cdt
        .convex_hull()
        .map(|edge| (edge.rev(), false))
        .collect::<Vec<_>>();
    let mut walkable = false;
    let mut regions = BTreeSet::new();
    // Toggle the same constraints on descent and backtracking to keep one active contour set.
    while let Some((edge, backtrack)) = pending.pop() {
        let face = edge.face();
        if !backtrack && std::mem::replace(&mut visited[face.index()], true) {
            continue;
        }
        if let Some(indices) = edge_contours.get(&edge.as_undirected().fix()) {
            for &index in indices {
                if contours[index].id.is_boundary() {
                    walkable = !walkable;
                } else if !regions.insert(index) {
                    regions.remove(&index);
                }
            }
        }
        if backtrack {
            continue;
        }
        if walkable {
            areas[face.index()] = Some(
                regions
                    .last()
                    .map_or(NavAreaId::default(), |&index| contours[index].area),
            );
        }
        if let Some(face) = face.as_inner() {
            pending.push((edge, true));
            pending.extend(face.adjacent_edges().map(|edge| (edge.rev(), false)));
        }
    }
    areas
}

fn triangulate(contours: &[Contour], edges: &RTree<Edge>) -> Result<BakedSurface, NavBake2dError> {
    let points = contours
        .iter()
        .flat_map(|contour| &contour.vertices)
        .map(|&point| vertex_key(point))
        .collect::<BTreeSet<_>>();
    // Give cocircular points and shared constraints a stable insertion order.
    let mut cdt = Cdt::new();
    let indices = points
        .into_iter()
        .map(|key| {
            let point = vertex_from_key(key).as_dvec2();
            cdt.insert(Point2::new(point.x, point.y))
                .map(|index| (key, index))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let mut constraints = BTreeMap::new();
    for edge in edges.iter() {
        let a = indices[&vertex_key(edge.start)];
        let b = indices[&vertex_key(edge.end)];
        constraints
            .entry([a.min(b), a.max(b)])
            .or_insert_with(Vec::new)
            .push(edge.contour);
    }
    let mut edge_contours = EdgeContours::new();
    for ([a, b], contours) in constraints {
        let segments = cdt.try_add_constraint(a, b);
        if segments.is_empty() {
            return Err(NavBake2dError::ConstraintPrecision);
        }
        for segment in segments {
            edge_contours
                .entry(segment.as_undirected())
                .or_default()
                .extend(&contours);
        }
    }

    let face_areas = classify_faces(&cdt, contours, &edge_contours);
    let mut faces = Vec::new();
    let mut used = vec![false; cdt.num_vertices()];
    for face in cdt.inner_faces() {
        if let Some(area) = face_areas[face.index()] {
            if faces.len() == MAX_ROWS {
                return Err(NavBake2dError::TooLarge);
            }
            let [a, b, c] = face.vertices().map(|vertex| vertex.index());
            used[a] = true;
            used[b] = true;
            used[c] = true;
            let triangle = if a < b && a < c {
                [a, b, c]
            } else if b < c {
                [b, c, a]
            } else {
                [c, a, b]
            };
            faces.push((triangle, area));
        }
    }
    if faces.is_empty() {
        return Err(NavBake2dError::Empty);
    }

    let mut vertices = Vec::new();
    let mut remap = vec![0; cdt.num_vertices()];
    for vertex in cdt.vertices().filter(|vertex| used[vertex.index()]) {
        let point = vertex.position();
        remap[vertex.index()] = vertices.len() as u32;
        vertices.push(Vec2::new(point.x as f32, point.y as f32));
    }
    faces.sort_unstable_by_key(|&(triangle, _)| triangle);
    let (triangles, areas) = faces
        .into_iter()
        .map(|(triangle, area)| (triangle.map(|index| remap[index]), area))
        .unzip();
    Ok(BakedSurface {
        vertices,
        triangles,
        areas,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nara_asset::tilemap::{TileAtlasLayout, TileDefinition};

    use super::*;
    use crate::{NavMesh2dQuery, NavQueryFilter};

    fn polygon<const N: usize>(points: [[f32; 2]; N]) -> Vec<Vec2> {
        points.map(Vec2::from_array).into()
    }

    fn rectangle(x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<Vec2> {
        polygon([[x0, y0], [x1, y0], [x1, y1], [x0, y1]])
    }

    fn room() -> NavBake2dInput {
        NavBake2dInput {
            walkable: vec![rectangle(0.0, 0.0, 10.0, 10.0)],
            holes: vec![rectangle(4.0, 4.0, 6.0, 6.0)],
            ..Default::default()
        }
    }

    #[test]
    fn tilemap_and_polygon_obstacles_bake_in_the_same_xy_space() {
        let image = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let tileset = TileSetAsset {
            image,
            layout: TileAtlasLayout::grid(Vec2::splat(16.0), 2, 1),
            sampler: Default::default(),
            tiles: vec![
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
                TileDefinition {
                    solid: true,
                    one_way: true,
                    ..Default::default()
                },
            ],
            terrains: Vec::new(),
            rules: Vec::new(),
        };
        let tilemap = TilemapSource {
            tileset: image,
            tile_size: Vec2::new(2.0, 3.0),
            width: 4,
            height: 3,
            origin_x: -2,
            origin_y: 1,
            layer: 0,
            cells: vec![0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0].into(),
        };
        let mut input = NavBake2dInput::from_tilemap(&tilemap, &tileset).unwrap();
        input
            .add_polygon_obstacle(&polygon([[2.5, 7.0], [3.5, 7.0], [3.0, 8.0]]))
            .unwrap();
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert!(area_at(&mesh, Vec2::new(-1.0, 7.0)).is_none());
        assert!(area_at(&mesh, Vec2::new(1.0, 7.0)).is_some());
        assert!(area_at(&mesh, Vec2::new(3.0, 7.5)).is_none());
        assert_eq!(total_area(&mesh, 0), 65.5);
    }

    fn area_at(mesh: &NavMesh2dAsset, point: Vec2) -> Option<NavAreaId> {
        let point = point.as_dvec2();
        mesh.triangles()
            .iter()
            .zip(mesh.triangle_areas())
            .find_map(|(triangle, &area)| {
                let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].as_dvec2());
                [(a, b), (b, c), (c, a)]
                    .into_iter()
                    .all(|(from, to)| (to - from).perp_dot(point - from) >= 0.0)
                    .then_some(area)
            })
    }

    fn total_area(mesh: &NavMesh2dAsset, wanted: u8) -> f64 {
        mesh.triangles()
            .iter()
            .zip(mesh.triangle_areas())
            .filter(|&(_, area)| *area == NavAreaId(wanted))
            .map(|(triangle, _)| {
                let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].as_dvec2());
                (b - a).perp_dot(c - a) * 0.5
            })
            .sum()
    }

    #[test]
    fn adjacent_grid_tiles_merge_and_boundary_tiles_trim_the_map() {
        let input =
            NavBake2dInput::from_solid_grid(6, 5, 2.0, Vec2::new(-6.0, -5.0), |column, row| {
                (2..=3).contains(&column) && row == 2 || column == 0 && row <= 1
            })
            .unwrap();
        assert_eq!(input.walkable.len(), 1);
        assert_eq!(input.holes.len(), 1);
        assert_eq!(input.holes[0].len(), 4);
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(total_area(&mesh, 0), 104.0);
        assert!(area_at(&mesh, Vec2::ZERO).is_none());
        assert!(area_at(&mesh, Vec2::new(-5.0, -4.0)).is_none());
    }

    #[test]
    fn overlapping_and_touching_rectangles_form_one_l_shaped_wall() {
        let mut input = NavBake2dInput {
            walkable: vec![rectangle(0.0, 0.0, 10.0, 10.0)],
            ..Default::default()
        };
        input
            .add_rect_obstacle(Vec2::new(3.0, 4.0), Vec2::new(1.0, 2.0), 0.0)
            .unwrap()
            .add_rect_obstacle(Vec2::new(4.0, 3.0), Vec2::ONE, 0.0)
            .unwrap()
            .add_rect_obstacle(Vec2::new(5.5, 3.0), Vec2::new(0.5, 1.0), 0.0)
            .unwrap();
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(total_area(&mesh, 0), 88.0);
        assert!(area_at(&mesh, Vec2::new(3.0, 5.0)).is_none());
        assert!(area_at(&mesh, Vec2::new(5.5, 3.0)).is_none());
        assert!(area_at(&mesh, Vec2::new(5.5, 5.0)).is_some());
    }

    #[test]
    fn courtyard_keeps_its_walkable_island_and_nested_solid_tile() {
        let solid = |column, row| {
            (1..=7).contains(&column)
                && (1..=7).contains(&row)
                && (column == 1 || column == 7 || row == 1 || row == 7 || (column == 4 && row == 4))
        };
        let grid = NavBake2dInput::from_solid_grid(9, 9, 1.0, Vec2::ZERO, solid).unwrap();
        let mut rectangles = NavBake2dInput {
            walkable: vec![rectangle(0.0, 0.0, 9.0, 9.0)],
            ..Default::default()
        };
        for row in 1..8 {
            for column in 1..8 {
                if solid(column, row) {
                    rectangles
                        .add_rect_obstacle(
                            Vec2::new(column as f32, row as f32) + Vec2::splat(0.5),
                            Vec2::splat(0.5),
                            0.0,
                        )
                        .unwrap();
                }
            }
        }
        for (source, input) in [("grid", grid), ("rectangles", rectangles)] {
            let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
            for row in 0..9 {
                for column in 0..9 {
                    let center = Vec2::new(column as f32, row as f32) + Vec2::splat(0.5);
                    assert_eq!(
                        area_at(&mesh, center).is_none(),
                        solid(column, row),
                        "{source}: {center:?}"
                    );
                }
            }
            assert_eq!(total_area(&mesh, 0), 56.0, "{source}");
            let query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
            let filter = NavQueryFilter::default();
            let inside = Vec2::new(3.5, 4.5);
            let outside = Vec2::new(0.5, 4.5);
            assert!(query.contains_point(inside, &filter));
            assert!(query.contains_point(outside, &filter));
            assert!(!query.contains_point(Vec2::splat(4.5), &filter));
            assert!(
                query
                    .find_path(inside, Vec2::new(5.5, 4.5), &filter)
                    .unwrap()
                    .points()
                    .len()
                    > 2
            );
            assert!(query.find_path(outside, inside, &filter).is_none());
        }
    }

    #[test]
    fn diagonal_contacts_never_join_walkable_components() {
        let input =
            NavBake2dInput::from_solid_grid(2, 2, 1.0, Vec2::ZERO, |column, row| column != row)
                .unwrap();
        assert_eq!(input.walkable.len(), 2);
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(total_area(&mesh, 0), 2.0);
        let query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
        assert!(
            query
                .find_path(
                    Vec2::splat(0.5),
                    Vec2::splat(1.5),
                    &NavQueryFilter::default()
                )
                .is_none()
        );
    }

    #[test]
    fn rotated_rectangles_and_circles_preserve_their_polygonal_outline() {
        let mut input = NavBake2dInput {
            walkable: vec![rectangle(0.0, 0.0, 10.0, 10.0)],
            ..Default::default()
        };
        input
            .add_rect_obstacle(
                Vec2::splat(3.0),
                Vec2::new(1.5, 0.5),
                std::f32::consts::FRAC_PI_4,
            )
            .unwrap()
            .add_circle_obstacle(Vec2::splat(7.0), 1.0, 12)
            .unwrap();
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert!((total_area(&mesh, 0) - 94.0).abs() < 1e-5);
        assert!(area_at(&mesh, Vec2::splat(3.9)).is_none());
        assert!(area_at(&mesh, Vec2::new(3.9, 3.0)).is_some());
        assert!(area_at(&mesh, Vec2::splat(7.0)).is_none());
    }

    #[test]
    fn small_grid_boundaries_match_every_tile_including_pinched_contours() {
        for mask in 0_u32..(1 << 9) {
            let solid = |column, row| mask & (1_u32 << (row * 3 + column)) != 0;
            let input = NavBake2dInput::from_solid_grid(3, 3, 1.0, Vec2::ZERO, solid).unwrap();
            let result = bake_nav_mesh_2d(input, NavBake2dSettings::default());
            if mask == 511 {
                assert!(matches!(result, Err(NavBake2dError::Empty)));
                continue;
            }
            let mesh = result.unwrap_or_else(|error| panic!("grid {mask:09b}: {error}"));
            assert_eq!(total_area(&mesh, 0), f64::from(9 - mask.count_ones()));
            for row in 0..3 {
                for column in 0..3 {
                    let center = Vec2::new(column as f32, row as f32) + Vec2::splat(0.5);
                    assert_eq!(
                        area_at(&mesh, center).is_none(),
                        solid(column, row),
                        "grid {mask:09b}"
                    );
                }
            }
        }
    }

    #[test]
    fn retains_an_ultra_thin_walkable_triangle_by_constraint_parity() {
        let ring = polygon([[0.0, 0.0], [1e-20, 0.0], [1.0, 1.0]]);
        let mesh = bake_nav_mesh_2d(
            NavBake2dInput {
                walkable: vec![ring.clone()],
                ..Default::default()
            },
            NavBake2dSettings { agent_radius: 0.0 },
        )
        .unwrap();
        assert_eq!(mesh.vertices().len(), 3);
        assert!(ring.iter().all(|vertex| mesh.vertices().contains(vertex)));
        assert_eq!(mesh.triangles().len(), 1);
        assert_eq!(mesh.triangle_areas(), [NavAreaId(0)]);
    }

    #[test]
    fn keeps_portal_connected_routes_around_a_hole_and_concave_corner() {
        let input = NavBake2dInput {
            walkable: vec![polygon([
                [0.0, 0.0],
                [12.0, 0.0],
                [12.0, 6.0],
                [6.0, 6.0],
                [6.0, 12.0],
                [0.0, 12.0],
                [0.0, 0.0],
            ])],
            holes: vec![rectangle(3.0, 2.0, 5.0, 4.0)],
            ..Default::default()
        };
        let mut reversed = input.clone();
        reversed.walkable[0].reverse();
        reversed.holes[0].reverse();
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(
            mesh,
            bake_nav_mesh_2d(reversed, NavBake2dSettings::default()).unwrap()
        );
        assert_eq!(total_area(&mesh, 0), 104.0);
        assert!(area_at(&mesh, Vec2::new(4.0, 3.0)).is_none());
        assert!(area_at(&mesh, Vec2::new(8.0, 8.0)).is_none());
        assert!(
            (0..mesh.triangles().len() as u32)
                .all(|triangle| mesh.component_id(triangle) == Some(0))
        );
        let query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
        let filter = NavQueryFilter::default();
        for [start, goal] in [
            [Vec2::new(1.0, 3.0), Vec2::new(10.0, 3.0)],
            [Vec2::new(5.0, 10.0), Vec2::new(10.0, 5.0)],
        ] {
            assert!(query.raycast(start, goal, &filter).is_some());
            let path = query.find_path(start, goal, &filter).unwrap();
            assert_eq!(path.points().first(), Some(&start));
            assert_eq!(path.points().last(), Some(&goal));
            assert!(path.points().len() > 2);
            for [start, end] in path.points().windows(2).map(|pair| [pair[0], pair[1]]) {
                assert!(
                    (0..=16)
                        .all(|i| query.contains_point(start.lerp(end, i as f32 / 16.0), &filter))
                );
            }
        }
    }

    #[test]
    fn splits_region_constraints_at_walls_holes_and_overlaps() {
        let mut input = room();
        input.regions = vec![
            NavAreaPolygon2d {
                vertices: rectangle(2.0, -2.0, 8.0, 8.0),
                area: NavAreaId(1),
            },
            NavAreaPolygon2d {
                vertices: rectangle(-1.0, 5.0, 7.0, 12.0),
                area: NavAreaId(2),
            },
        ];
        input.area_costs[2] = 2.5;
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(mesh.area_cost(NavAreaId(2)), Some(2.5));
        assert_eq!(total_area(&mesh, 0), 32.0);
        assert_eq!(total_area(&mesh, 1), 31.0);
        assert_eq!(total_area(&mesh, 2), 33.0);
        assert_eq!(area_at(&mesh, Vec2::new(3.0, 1.0)), Some(NavAreaId(1)));
        assert_eq!(area_at(&mesh, Vec2::new(3.0, 7.0)), Some(NavAreaId(2)));
        assert_eq!(area_at(&mesh, Vec2::new(5.0, 5.5)), None);
    }

    #[test]
    fn shares_collinear_constraints_and_splits_t_junctions() {
        let mut input = room();
        input.regions = vec![
            NavAreaPolygon2d {
                vertices: rectangle(0.0, 0.0, 4.0, 10.0),
                area: NavAreaId(1),
            },
            NavAreaPolygon2d {
                vertices: rectangle(0.0, 3.0, 4.0, 7.0),
                area: NavAreaId(2),
            },
        ];
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(total_area(&mesh, 0), 56.0);
        assert_eq!(total_area(&mesh, 1), 24.0);
        assert_eq!(total_area(&mesh, 2), 16.0);
    }

    #[test]
    fn raises_clearance_at_walls_and_holes() {
        let settings = NavBake2dSettings { agent_radius: 1.0 };
        let mesh = bake_nav_mesh_2d(room(), settings).unwrap();
        assert_eq!(total_area(&mesh, 0), 48.0);
        for point in [[1.0, 1.0], [9.0, 9.0], [3.0, 3.0], [7.0, 7.0]] {
            assert!(mesh.vertices().contains(&Vec2::from_array(point)));
        }
        assert!(area_at(&mesh, Vec2::new(0.75, 5.0)).is_none());
        assert!(area_at(&mesh, Vec2::new(2.75, 5.0)).is_some());
        assert!(area_at(&mesh, Vec2::new(3.25, 5.0)).is_none());

        let mut input = room();
        input.regions.push(NavAreaPolygon2d {
            vertices: polygon([[-1.0, 0.0], [11.0, 7.0], [11.0, 11.0], [-1.0, 11.0]]),
            area: NavAreaId(3),
        });
        let radius = 0.3_f32;
        let mesh = bake_nav_mesh_2d(
            input,
            NavBake2dSettings {
                agent_radius: radius,
            },
        )
        .unwrap();
        let r = f64::from(radius);
        for &point in mesh.vertices() {
            let point = point.as_dvec2();
            assert!(point.cmpge(DVec2::splat(r)).all());
            assert!(point.cmple(DVec2::splat(10.0 - r)).all());
            assert!(
                point.cmple(DVec2::splat(4.0 - r)).any()
                    || point.cmpge(DVec2::splat(6.0 + r)).any()
            );
        }
        let expected_area = (10.0 - 2.0 * r).powi(2) - (2.0 + 2.0 * r).powi(2);
        assert!((total_area(&mesh, 0) + total_area(&mesh, 3) - expected_area).abs() < 0.001);
    }

    #[test]
    fn forwards_off_mesh_links_between_islands() {
        let link = OffMeshLink2d {
            start: Vec2::new(1.0, 1.0),
            end: Vec2::new(5.0, 1.0),
            bidirectional: true,
            cost_multiplier: 1.75,
            max_snap_distance: 0.01,
            area: NavAreaId(3),
            tag: 21,
        };
        let input = NavBake2dInput {
            walkable: vec![rectangle(0.0, 0.0, 2.0, 2.0), rectangle(4.0, 0.0, 6.0, 2.0)],
            off_mesh_links: vec![link],
            ..Default::default()
        };
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        assert_eq!(mesh.off_mesh_links().collect::<Vec<_>>(), [link]);
        assert_eq!(
            (0..mesh.triangles().len() as u32)
                .filter_map(|triangle| mesh.component_id(triangle))
                .collect::<BTreeSet<_>>()
                .len(),
            2
        );
    }

    #[test]
    fn rejects_malformed_contours_and_collapsed_clearance() {
        let bake = |walkable| {
            bake_nav_mesh_2d(
                NavBake2dInput {
                    walkable: vec![walkable],
                    ..Default::default()
                },
                NavBake2dSettings::default(),
            )
        };
        assert!(matches!(
            bake(polygon([[0.0, 0.0], [4.0, 4.0], [4.0, 0.0], [0.0, 4.0]])),
            Err(NavBake2dError::SelfIntersectingContour(
                NavBake2dContour::Walkable(0)
            ))
        ));
        assert!(matches!(
            bake(polygon([[0.0, 0.0], [1.0, 1.0], [2.0, 2.0]])),
            Err(NavBake2dError::DegenerateContour(
                NavBake2dContour::Walkable(0)
            ))
        ));
        assert!(matches!(
            bake(polygon([[0.0, 0.0], [f32::NAN, 0.0], [0.0, 1.0]])),
            Err(NavBake2dError::InvalidVertex {
                contour: NavBake2dContour::Walkable(0),
                vertex: 1,
            })
        ));

        let mut input = room();
        input.holes[0] = rectangle(10.0, 4.0, 12.0, 6.0);
        assert!(matches!(
            bake_nav_mesh_2d(input, NavBake2dSettings::default()),
            Err(NavBake2dError::OverlappingBoundaries { .. })
        ));
        let mut input = room();
        input.holes[0] = rectangle(11.0, 4.0, 12.0, 6.0);
        assert!(matches!(
            bake_nav_mesh_2d(input, NavBake2dSettings::default()),
            Err(NavBake2dError::InvalidHole(0))
        ));
        assert!(matches!(
            bake_nav_mesh_2d(room(), NavBake2dSettings { agent_radius: 2.0 }),
            Err(NavBake2dError::Clearance)
        ));
    }
}
