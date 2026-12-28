use std::collections::{BTreeMap, BTreeSet};

use glam::DVec2;
use hodox_bake::{AgentProfile, Tilemap2d, WallClearanceConvention, bake_tilemap_2d_to_bundle};
use hodox_cook::RawMesh2d;
use nara_asset::tilemap::TileSetAsset;
use nara_core::Vec2;
use nara_nav::{
    DEFAULT_AREA_COSTS, MAX_NAV_MESH_COORDINATE as MAX_COORDINATE, MAX_NAV_MESH_ROWS as MAX_ROWS,
    NAV_AREA_COUNT as AREA_COUNT, NavAreaId, NavAreaMask, NavMesh2dAsset, NavMeshError,
    OffMeshLink2d, orient_2d as orient,
};
use nara_scene::components::{TilemapSource, TilemapSourceError};
use rstar::{AABB, RTree, RTreeObject};
use serde::{Deserialize, Serialize};
use spade::{
    ConstrainedDelaunayTriangulation, Point2, Triangulation, handles::FixedUndirectedEdgeHandle,
};

mod contours;
mod grid;
mod source;
#[cfg(test)]
mod tests;
mod triangulation;

use contours::{
    containing_contours, index_edges, input_contours, prepare_contours, valid_coordinate,
    validate_contours,
};
use triangulation::triangulate;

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
    /// Original cell layout for direct grid baking. Editing the extracted rings
    /// automatically selects contour baking instead.
    pub grid: Option<NavBake2dGrid>,
}

/// Cell topology plus the original editable boundary of a tilemap.
#[derive(Clone, Debug)]
pub struct NavBake2dGrid {
    map: Tilemap2d,
    walkable: Vec<Vec<Vec2>>,
    holes: Vec<Vec<Vec2>>,
    tile_size: Vec2,
    origin: DVec2,
}

impl Default for NavBake2dInput {
    fn default() -> Self {
        Self {
            walkable: Vec::new(),
            holes: Vec::new(),
            regions: Vec::new(),
            area_costs: DEFAULT_AREA_COSTS,
            off_mesh_links: Vec::new(),
            grid: None,
        }
    }
}

impl NavBake2dInput {
    /// Append an authored shape at its world pose. Open paths use conservative
    /// per-edge boxes expanded by the requested world-space half thickness.
    pub fn add_authored_obstacle(
        &mut self,
        source: &nara_scene::components::ColliderShapeSource,
        transform: &nara_scene::spatial::Transform,
        half_thickness: f32,
    ) -> Result<&mut Self, NavBake2dError> {
        use nara_scene::components::ColliderShapeSource;

        let invalid = |_| NavBake2dError::InvalidObstacle;
        let curved = matches!(
            source,
            ColliderShapeSource::Circle { .. } | ColliderShapeSource::Capsule { .. }
        );
        let (vertices, closed) = if curved {
            let mut scaled = source.scaled(transform.scale.truncate()).map_err(invalid)?;
            let (ColliderShapeSource::Circle { radius }
            | ColliderShapeSource::Capsule { radius, .. }) = &mut scaled
            else {
                unreachable!("scaling a rounded primitive preserves its shape");
            };
            *radius /= (std::f32::consts::PI / 32.0).cos();
            let (mut vertices, closed) = scaled.outline(Vec2::ONE).map_err(invalid)?;
            let rotation = Vec2::from_angle(transform.z_angle());
            for vertex in &mut vertices {
                *vertex = transform.xy() + rotation.rotate(*vertex);
            }
            (vertices, closed)
        } else {
            let (mut vertices, closed) = source.outline(Vec2::ONE).map_err(invalid)?;
            let affine = transform.affine();
            for vertex in &mut vertices {
                *vertex = affine.transform_point3(vertex.extend(0.0)).truncate();
            }
            (vertices, closed)
        };
        if closed {
            return self.add_obstacle(vertices);
        }
        if !half_thickness.is_finite() || half_thickness <= 0.0 {
            return Err(NavBake2dError::InvalidObstacle);
        }
        let before = self.holes.len();
        for pair in vertices.windows(2) {
            let center = (pair[0] + pair[1]) * 0.5;
            let half = (pair[0] - pair[1]).abs() * 0.5 + Vec2::splat(half_thickness);
            if let Err(error) = self.add_rect_obstacle(center, half, 0.0) {
                self.holes.truncate(before);
                return Err(error);
            }
        }
        Ok(self)
    }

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
        // The orientation plane affects UVs only. Navigation uses full-width tile IDs.
        let ids = tilemap.grid(None).ids();
        let width = tilemap.width as usize;
        let tile_origin = DVec2::new(f64::from(tilemap.origin_x), f64::from(tilemap.origin_y));
        Self::from_grid(
            width,
            tilemap.height as usize,
            tilemap.tile_size,
            tile_origin * tilemap.tile_size.as_dvec2(),
            |column, row| {
                ids[row * width + column]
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
        let open: Vec<_> = (0..height)
            .flat_map(|row| (0..width).map(move |col| (col, row)))
            .map(|(col, row)| !is_solid(col, row))
            .collect();
        let rings = grid::extract(&columns, &rows, |col, row| open[row * width + col])?;
        // Oversized open grids can still fit the mesh budget after contour simplification.
        let grid = (open.iter().filter(|&&cell| cell).count() <= MAX_ROWS / 4).then(|| {
            let square = tile_size.x == tile_size.y;
            let mut map = Tilemap2d::from_bool_grid(
                width,
                height,
                if square { tile_size.x.into() } else { 1. },
                &open,
                AgentProfile::humanoid_default(),
            );
            if square {
                map.origin = origin.to_array();
            }
            NavBake2dGrid {
                map,
                walkable: rings.filled.clone(),
                holes: rings.cutouts.clone(),
                tile_size,
                origin,
            }
        });
        Ok(Self {
            grid,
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

/// Bakes unmodified grids as indexed cells and authored boundaries with constrained
/// Delaunay triangulation. The clearance offset shrinks islands and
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
    if radius == 0.
        && input.regions.is_empty()
        && let Some(grid) = input.grid.take()
        && grid.walkable == input.walkable
        && grid.holes == input.holes
    {
        let mut bundle =
            bake_tilemap_2d_to_bundle(&grid.map, nara_nav::NAV_SURFACE_GRID).map_err(|error| {
                match error {
                    hodox_bake::BakeError::Cook(error) => NavBake2dError::Asset(error.into()),
                    _ => NavBake2dError::InvalidGrid,
                }
            })?;
        // Tilemap2d uses square cells. Restore rectangular scene units after
        // compiling their topology in unit cell space.
        if grid.tile_size.x != grid.tile_size.y {
            for tile in bundle.tiles.values_mut() {
                for point in &mut tile.vertices {
                    *point = (grid.origin + DVec2::from_array(*point) * grid.tile_size.as_dvec2())
                        .to_array();
                }
            }
        }
        let mesh = NavMesh2dAsset::from_bundle(bundle)?;
        if input.off_mesh_links.is_empty() && input.area_costs == DEFAULT_AREA_COSTS {
            return Ok(mesh);
        }
        let areas = mesh.triangle_areas().to_vec();
        return Ok(mesh.with_navigation(areas, input.area_costs, input.off_mesh_links)?);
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
    let mut profile = AgentProfile::humanoid_default();
    let clearance = if radius > 0. {
        profile = AgentProfile::new(
            radius,
            profile.height(),
            profile.max_climb(),
            profile.max_slope_rad(),
        )
        .ok_or(NavBake2dError::InvalidSettings)?;
        WallClearanceConvention::ErodedAgentCenter
    } else {
        WallClearanceConvention::SolidBoundary
    };
    let raw = RawMesh2d::new(
        vertices
            .into_iter()
            .map(|v| v.as_dvec2().to_array())
            .collect(),
        triangles,
        profile,
    )
    .with_wall_clearance(clearance);
    let bundle = raw
        .compile(nara_nav::NAV_SURFACE_GRID)
        .map_err(NavMeshError::from)?;
    Ok(NavMesh2dAsset::from_bundle(bundle)?.with_navigation(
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

#[derive(Clone, Copy)]
struct Edge {
    contour: usize,
    side: usize,
    start: DVec2,
    end: DVec2,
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

struct BakedSurface {
    vertices: Vec<Vec2>,
    triangles: Vec<[u32; 3]>,
    areas: Vec<NavAreaId>,
}
