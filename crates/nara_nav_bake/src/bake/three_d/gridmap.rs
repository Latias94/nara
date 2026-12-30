use super::{
    BakeAreas, NavBake3dGeometry, NavBake3dSettings, NavBakeError, RerecastTileBaker, bake_error,
};
use hodox_bake::{IndexedSurface3d, TiledBaker3d};
use hodox_cook::TileGridSpec;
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
impl SourceChunk {
    fn intersects(&self, bounds: NavTileBounds) -> bool {
        self.bounds.min.cmple(bounds.max).all() && bounds.min.cmple(self.bounds.max).all()
    }
}

/// Structural input in the original world frame. Each chunk retains walls and undersides.
#[derive(Debug)]
pub struct GridMapNavSnapshot {
    chunks: Vec<SourceChunk>,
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
        Ok(Self {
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
    // Raster spacing is fitted to the tile size. Ask the backend for its exact guard band
    // using one face of the candidate chunk before collecting the neighboring columns.
    fn border(
        &self,
        chunk: &SourceChunk,
        coord: NavTileCoord,
        bounds: NavTileBounds,
    ) -> Result<f32, NavBakeError> {
        let min = bounds.min.as_dvec2();
        let size = f64::from(bounds.max.x) - min.x;
        let grid = TileGridSpec::new(
            [
                min.x - f64::from(coord.x) * size,
                min.y - f64::from(coord.z) * size,
            ],
            size,
        );
        let mut settings = self.settings.bake_settings(&BakeAreas::default())?;
        settings.cell_size = settings.cell_size.min((size / 4.) as f32);
        let face = chunk.source.indices[0];
        let source = IndexedSurface3d {
            vertices: face
                .map(|i| chunk.source.vertices[i as usize].as_dvec3().to_array())
                .to_vec(),
            triangles: vec![[0, 1, 2]],
            areas: None,
        };
        let baker = TiledBaker3d::new(source, settings, grid).map_err(bake_error)?;
        Ok(baker.required_border() as f32)
    }
}
impl NavTileBaker for GridMapNavTileBaker {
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
        let Some(first) = self
            .snapshot
            .chunks
            .iter()
            .find(|c| c.intersects(request.bounds))
        else {
            return Ok(None);
        };
        request.border_margin += self.border(first, coord, request.bounds)?;
        let bounds = request.expanded_bounds();
        let mut geometry = NavBake3dGeometry::default();
        for chunk in self.snapshot.chunks.iter().filter(|c| c.intersects(bounds)) {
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
