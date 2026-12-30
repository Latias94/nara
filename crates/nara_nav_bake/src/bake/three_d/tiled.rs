use super::{NavBake3dGeometry, NavBake3dSettings, NavBakeError, bake_error};
use glam::DVec3;
use hodox_bake::{IndexedSurface3d, TiledBaker3d, TiledBuild3d, VoxelObstacle3d};
use hodox_cook::{CookedBundle3d, TileGridSpec, hodox::spatial::Aabb};
use nara_nav::{
    NavMesh3dAsset, NavMeshTile3d, NavTileBakeError, NavTileBakeRequest, NavTileBaker,
    NavTileConfig, NavTileCoord, NavTileObstacle, TiledNavMesh3d,
};
use std::sync::Arc;

impl NavBake3dSettings {
    // Hodox fits integral cells to the tile and erodes by whole voxels, with
    // three additional contour cells. Round outward at both conversions.
    pub(super) fn tile_border(self, size: f32, guard_cells: f64) -> f32 {
        let cell = (self.sampling_radius() / 3.).min(size / 4.);
        let size = f64::from(size);
        let spacing = size / (size / f64::from(cell)).round();
        let radius = f64::from(self.agent_radius);
        let cells = (radius / spacing).ceil();
        let guard = if cells * spacing < radius {
            guard_cells + 1.
        } else {
            guard_cells
        };
        let exact = (cells + guard) * spacing;
        let rounded = exact as f32;
        if f64::from(rounded) < exact {
            rounded.next_up()
        } else {
            rounded
        }
    }
}

struct Obstacle(NavTileObstacle);
impl VoxelObstacle3d for Obstacle {
    fn bounds(&self) -> Aabb<3> {
        Aabb {
            min: self.0.min.as_dvec3().to_array(),
            max: self.0.max.as_dvec3().to_array(),
        }
    }
    fn intersects_box(&self, bounds: Aabb<3>) -> bool {
        self.0.box_intersector()(DVec3::from_array(bounds.min), DVec3::from_array(bounds.max))
    }
}

/// Indexed source shared by the initial grid and its asynchronous rebuilds.
#[derive(Clone, Debug)]
pub struct RerecastTileBaker {
    geometry: Arc<NavBake3dGeometry>,
    settings: NavBake3dSettings,
    prepared: Option<Arc<TiledBaker3d>>,
    fingerprint: [u8; 32],
}
impl RerecastTileBaker {
    pub fn new(
        geometry: NavBake3dGeometry,
        settings: NavBake3dSettings,
    ) -> Result<Self, NavBakeError> {
        settings.bake_settings(&geometry.areas)?;
        let fingerprint = baker_fingerprint(&geometry, settings);
        Ok(Self {
            geometry: Arc::new(geometry),
            settings,
            prepared: None,
            fingerprint,
        })
    }
    fn prepare(&self, grid: TileGridSpec, border: f32) -> Result<Arc<TiledBaker3d>, NavBakeError> {
        let baker = if let Some(baker) = &self.prepared
            && baker.grid() == grid
        {
            baker.clone()
        } else {
            let mut settings = self.settings.bake_settings(&self.geometry.areas)?;
            settings.min_region_area = 0;
            // Single-cell tiles have no interior contour after raster border removal.
            settings.cell_size = settings.cell_size.min((grid.tile_size / 4.) as f32);
            let source = IndexedSurface3d {
                vertices: self
                    .geometry
                    .vertices
                    .iter()
                    .map(|v| v.to_array().map(f64::from))
                    .collect(),
                triangles: self.geometry.indices.iter().map(|f| f.to_array()).collect(),
                areas: None,
            };
            Arc::new(TiledBaker3d::new(source, settings, grid).map_err(bake_error)?)
        };
        // The outermost raster cell is a guard supplied by the immutable source.
        let minimum = self.minimum_border(grid.tile_size as f32);
        if !border.is_finite() || border < minimum {
            return Err(NavBakeError::TileBorder { minimum });
        }
        Ok(baker)
    }
    /// Bake the sparse grid and retain its exact voxel frame for subsequent requests.
    pub fn bake_initial(&self, config: NavTileConfig) -> Result<TiledNavMesh3d, NavTileBakeError> {
        let mut grid = TiledNavMesh3d::new_with_profile(config, self.settings.profile()?)?;
        let baker = self.prepare(
            TileGridSpec::new(config.origin.as_dvec2().to_array(), config.tile_size.into()),
            config.tile_border,
        )?;
        let build = baker.bake_all().map_err(bake_error)?;
        if let Some(bundle) = build.compile().map_err(bake_error)? {
            for (key, tile) in bundle.tiles {
                let product = CookedBundle3d {
                    grid: bundle.grid,
                    profiles: bundle.profiles.clone(),
                    tiles: [(key, tile)].into(),
                    seams: Default::default(),
                    links: Default::default(),
                    debug_symbols: None,
                };
                grid.insert_tile(key.coord.into(), tile_asset(product)?)?;
            }
        }
        Ok(grid.with_baker(Self {
            prepared: Some(baker),
            ..self.clone()
        }))
    }
}
fn tile_asset(bundle: CookedBundle3d) -> Result<NavMeshTile3d, NavBakeError> {
    Ok(NavMeshTile3d::new(NavMesh3dAsset::from_bundle(bundle)?))
}
impl NavTileBaker for RerecastTileBaker {
    fn minimum_border(&self, size: f32) -> f32 {
        // The immutable indexed surface supplies the outer guard cell.
        self.settings.tile_border(size, 2.)
    }
    fn border_error(&self, minimum: f32) -> Option<NavTileBakeError> {
        Some(NavBakeError::TileBorder { minimum }.into())
    }

    fn bake(
        &self,
        coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        let spec = self.prepared.as_ref().map_or_else(
            || {
                let min = request.bounds.min.as_dvec2();
                let size = f64::from(request.bounds.max.x) - min.x;
                TileGridSpec::new(
                    [
                        min.x - f64::from(coord.x) * size,
                        min.y - f64::from(coord.z) * size,
                    ],
                    size,
                )
            },
            |b| b.grid(),
        );
        let baker = self.prepare(spec, request.border_margin)?;
        let obstacles: Vec<_> = request
            .obstacles
            .into_iter()
            .filter(|o| o.carve)
            .map(Obstacle)
            .collect();
        let inputs: Vec<_> = obstacles
            .iter()
            .map(|o| o as &dyn VoxelObstacle3d)
            .collect();
        let result = baker
            .bake_tile(coord.into(), request.generation, &inputs)
            .map_err(bake_error)?;
        let mut build = TiledBuild3d::new(&baker);
        build.replace(result).map_err(bake_error)?;
        Ok(build
            .compile()
            .map_err(bake_error)?
            .map(tile_asset)
            .transpose()?)
    }
    fn obstacle_clearance_height(&self) -> f32 {
        self.settings.agent_height
    }
    fn fingerprint(&self) -> Option<[u8; 32]> {
        Some(self.fingerprint)
    }
}
fn baker_fingerprint(geometry: &NavBake3dGeometry, settings: NavBake3dSettings) -> [u8; 32] {
    fn floats(bytes: &mut Vec<u8>, values: impl IntoIterator<Item = f32>) {
        for value in values {
            let value = if value == 0.0 { 0.0 } else { value };
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }

    let NavBake3dSettings {
        agent_radius,
        agent_height,
        max_slope_degrees,
        max_step_height,
    } = settings;
    let mut bytes = b"nara.nav.hodox-tile-baker.v2".to_vec();
    floats(
        &mut bytes,
        [
            agent_radius,
            agent_height,
            max_slope_degrees,
            max_step_height,
        ],
    );
    bytes.extend_from_slice(&(geometry.vertices.len() as u64).to_le_bytes());
    floats(
        &mut bytes,
        geometry
            .vertices
            .iter()
            .flat_map(|vertex| vertex.to_array()),
    );
    bytes.extend_from_slice(&(geometry.indices.len() as u64).to_le_bytes());
    for index in geometry.indices.iter().flat_map(|face| face.to_array()) {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    floats(&mut bytes, geometry.areas.costs);
    bytes.extend_from_slice(&(geometry.areas.regions.len() as u64).to_le_bytes());
    for region in &geometry.areas.regions {
        floats(&mut bytes, region.min.into_iter().chain(region.max));
        bytes.push(region.area);
    }
    nara_asset::source::content_digest(&bytes)
}
