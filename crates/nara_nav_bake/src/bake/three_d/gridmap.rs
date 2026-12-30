use super::{BakeAreas, NavBake3dGeometry, NavBake3dSettings, NavBakeError, RerecastTileBaker};
use hodox_cook::hodox::spatial::{Aabb, Bvh};
use nara_core::{Aabb3d, Affine3A, Vec2, Vec3};
use nara_gridmap_3d::{GridMap3d, GridMap3dError, NavBakeSourceGeometry, bake_chunk};
use nara_nav::{
    NavMeshTile3d, NavTileBakeError, NavTileBakeRequest, NavTileBaker, NavTileBounds, NavTileCoord,
};
use std::sync::Arc;

#[derive(Debug)]
struct SourceChunk {
    bounds: NavTileBounds,
    origin: Vec3,
    source: NavBakeSourceGeometry,
}
/// Structural input in the original world frame. Each chunk retains walls and undersides.
#[derive(Debug)]
pub struct GridMapNavSnapshot {
    chunks: Vec<SourceChunk>,
    index: Bvh<2>,
    digest: [u8; 32],
}
impl GridMapNavSnapshot {
    pub fn from_map(map: &GridMap3d) -> Result<Self, GridMap3dError> {
        Self::translated(map, Vec3::ZERO)
    }
    pub fn translated(map: &GridMap3d, translation: Vec3) -> Result<Self, GridMap3dError> {
        let mut chunks = Vec::new();
        let mut bytes = b"nara.gridmap.nav-source.v1".to_vec();
        for value in translation.to_array() {
            bytes.extend(value.to_le_bytes());
        }
        for coord in map.occupied_chunks() {
            let product = bake_chunk(&map.snapshot(coord)?)?;
            let source = product.nav_source;
            if source.indices.is_empty() {
                continue;
            }
            let origin = product.origin + translation;
            // Axial Hex chunks project to skewed footprints with overhanging caps.
            let world = Aabb3d::from_points(source.vertices.iter().map(|&v| v + origin))
                .ok_or(GridMap3dError::CoordinateOverflow)?;
            let bounds = NavTileBounds {
                min: Vec2::new(world.min().x, world.min().z),
                max: Vec2::new(world.max().x, world.max().z),
            };
            bytes.extend(map.chunk_nav_digest(coord));
            chunks.push(SourceChunk {
                bounds,
                origin,
                source,
            });
        }
        let boxes = chunks
            .iter()
            .map(|chunk| Aabb {
                min: chunk.bounds.min.as_dvec2().to_array(),
                max: chunk.bounds.max.as_dvec2().to_array(),
            })
            .collect::<Vec<_>>();
        let index = Bvh::try_build(&boxes).map_err(|_| GridMap3dError::CoordinateOverflow)?;
        Ok(Self {
            index,
            chunks,
            digest: nara_asset::source::content_digest(&bytes),
        })
    }
}

/// Install a new snapshot with set_baker and mark the changed source tiles dirty, including
/// former bounds of demolished pieces. In-flight requests keep their immutable source.
#[derive(Clone, Debug)]
pub struct GridMapNavTileBaker {
    snapshot: Arc<GridMapNavSnapshot>,
    settings: NavBake3dSettings,
    fingerprint: [u8; 32],
}
impl GridMapNavTileBaker {
    pub fn new(
        snapshot: Arc<GridMapNavSnapshot>,
        settings: NavBake3dSettings,
    ) -> Result<Self, NavBakeError> {
        settings.bake_settings(&BakeAreas::default())?;
        let mut bytes = snapshot.digest.to_vec();
        for v in [
            settings.agent_radius,
            settings.agent_height,
            settings.max_slope_degrees,
            settings.max_step_height,
        ] {
            bytes.extend(v.to_le_bytes());
        }
        Ok(Self {
            snapshot,
            settings,
            fingerprint: nara_asset::source::content_digest(&bytes),
        })
    }
}
impl NavTileBaker for GridMapNavTileBaker {
    fn minimum_border(&self, size: f32) -> f32 {
        // The installed BakeSource caches this for the entire grid.
        self.settings.tile_border(size)
    }
    fn bake(
        &self,
        coord: NavTileCoord,
        mut request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        if !request.border_margin.is_finite()
            || request.border_margin < 0.
            || !request.bounds.min.is_finite()
            || !request.bounds.max.is_finite()
            || !request.bounds.min.cmplt(request.bounds.max).all()
        {
            return Err(NavBakeError::InvalidSettings.into());
        }
        request.border_margin = request
            .border_margin
            .max(self.minimum_border(request.grid.tile_size));
        request.grid.tile_border = request.border_margin;
        self.bake_prepared(coord, request)
    }
    fn bake_prepared(
        &self,
        coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        if request.coord != coord
            || request.grid.tile_bounds(coord) != Some(request.bounds)
            || request.grid.tile_border != request.border_margin
        {
            return Err(NavBakeError::InvalidSettings.into());
        }
        let (min, max) = request.grid.bake_bounds(coord);
        let mut indices = Vec::new();
        self.snapshot
            .index
            .visit(min.to_array(), max.to_array(), |i| indices.push(i));
        if indices.is_empty() {
            return Ok(None);
        }
        indices.sort_unstable();
        let mut geometry = NavBake3dGeometry::default();
        for i in indices {
            let chunk = &self.snapshot.chunks[i as usize];
            geometry.extend_triangles(
                &chunk.source.vertices,
                &chunk.source.indices,
                Affine3A::from_translation(chunk.origin),
            )?;
        }
        // Reuse the single-tile compiler, obstacle filtering and bundle validation.
        RerecastTileBaker::new(geometry, self.settings)?.bake(coord, request)
    }
    fn obstacle_clearance_height(&self) -> f32 {
        self.settings.agent_height
    }
    fn fingerprint(&self) -> Option<[u8; 32]> {
        Some(self.fingerprint)
    }
}
