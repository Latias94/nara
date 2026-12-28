#[cfg(feature = "physics-3d")]
mod scene;
#[cfg(feature = "physics-3d")]
mod source;
mod tiled;

#[cfg(feature = "physics-3d")]
pub use scene::{NavSceneAssetError, NavSceneGeometryResolver};
#[cfg(feature = "physics-3d")]
pub use source::{
    bake_recipe_with_scene_overrides, bake_recipe_with_scene_overrides_and_resolver,
    register_nav_3d_importer,
};
pub use tiled::RerecastTileBaker;

use glam::Vec3A;
use hodox_bake::rerecast::{
    self, Aabb3d, AreaType, Config, ConfigBuilder, ConvexVolume, HeightfieldBuilder,
    PolygonNavmesh, TriMesh,
};
use hodox_bake::{
    AgentProfile, Bake3dSettings, RawSurface3d, WallClearanceConvention, bake_trimesh_3d_to_bundle,
};
#[cfg(feature = "physics-3d")]
use nara_asset::AssetProductRef;
use nara_asset::{
    Heightfield3dAsset,
    model::{MeshAsset, MeshTopology},
};
use nara_core::{Affine3A, UVec3, Vec3};
#[cfg(feature = "physics-3d")]
use nara_core::{DocumentId, EntityUuid};
use nara_nav::{
    DEFAULT_AREA_COSTS, NAV_AREA_COUNT as AREA_COUNT, NavAreaId, NavAreaMask, NavMesh3dAsset,
    NavMeshError, NavTileBakeError, OffMeshLinkDeclaration3d as LinkDeclaration,
    is_valid_nav_cost as valid_cost,
};
#[cfg(feature = "physics-3d")]
use nara_physics3d::{Collider3d, CompoundCollider3d, PhysicsPose3d, PhysicsWorld3d};
#[cfg(feature = "physics-3d")]
use nara_reflect::ComponentTypeId;
#[cfg(feature = "physics-3d")]
use nara_scene::authoring::{SceneComponentError, SceneDocumentError};
use nara_scene::spatial::Transform;
use serde::{Deserialize, Serialize};

const MAX_SOURCE_ROWS: usize = 1 << 24;
const MAX_COLUMNS: u32 = 1 << 23;

/// Agent envelope used to select, erode, and connect the walkable surface.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NavBake3dSettings {
    /// Zero keeps physical walls and uses the default voxel resolution.
    pub agent_radius: f32,
    pub agent_height: f32,
    /// Maximum slope in degrees from horizontal, in `(0, 90)`.
    pub max_slope_degrees: f32,
    /// Maximum climb in scene units, in `[0, agent_height)`.
    pub max_step_height: f32,
}

impl Default for NavBake3dSettings {
    fn default() -> Self {
        Self {
            agent_radius: 0.3,
            agent_height: 1.75,
            max_slope_degrees: 45.0,
            max_step_height: 0.35,
        }
    }
}

/// Triangle input from static level geometry. Mesh winding is counterclockwise outwards.
#[derive(Clone, Debug, Default)]
pub struct NavBake3dGeometry {
    vertices: Vec<Vec3A>,
    indices: Vec<UVec3>,
    areas: BakeAreas,
}

/// An authored area box. Later regions override earlier regions where they overlap.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavBakeRegion {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub area: u8,
}

impl NavBakeRegion {
    fn volume(&self, index: usize) -> Result<ConvexVolume, NavBakeError> {
        let min = Vec3::from_array(self.min);
        let max = Vec3::from_array(self.max);
        if !min.is_finite() || !max.is_finite() || !min.cmplt(max).all() {
            return Err(NavBakeError::InvalidRegionBounds(index));
        }
        if !NavAreaMask::ALL.contains(NavAreaId(self.area)) {
            return Err(NavBakeError::InvalidRegionArea {
                index,
                area: self.area,
            });
        }
        let area = if self.area == 0 {
            AreaType::DEFAULT_WALKABLE
        } else {
            AreaType(self.area)
        };
        Ok(ConvexVolume {
            vertices: vec![
                [min.x, min.z].into(),
                [max.x, min.z].into(),
                [max.x, max.z].into(),
                [min.x, max.z].into(),
            ],
            min_y: min.y,
            max_y: max.y,
            area,
        })
    }
}

#[derive(Clone, Debug)]
struct BakeAreas {
    regions: Vec<NavBakeRegion>,
    costs: [f32; AREA_COUNT],
}

impl Default for BakeAreas {
    fn default() -> Self {
        Self {
            regions: Vec::new(),
            costs: DEFAULT_AREA_COSTS,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavBakeError {
    #[error("invalid navigation agent dimensions, voxel clearance, slope, or step height")]
    InvalidSettings,
    #[error("navigation baking input has invalid coordinates, indices, or transform")]
    InvalidGeometry,
    #[error("navigation baking input exceeds its triangle, vertex or voxel limits")]
    TooLarge,
    #[error("navigation baking found no walkable triangles")]
    Empty,
    #[error("navigation tiles need a Recast bake border of at least {minimum} world units")]
    TileBorder { minimum: f32 },
    #[error("navigation region {0} needs finite, increasing XYZ bounds")]
    InvalidRegionBounds(usize),
    #[error("navigation region {index} has area {area}, outside 0..64")]
    InvalidRegionArea { index: usize, area: u8 },
    #[cfg(feature = "physics-3d")]
    #[error("invalid navigation scene: {0}")]
    Scene(#[source] Box<SceneDocumentError>),
    #[cfg(feature = "physics-3d")]
    #[error("navigation scene entity {entity}: {source}")]
    SceneComponent {
        entity: EntityUuid,
        #[source]
        source: Box<SceneComponentError>,
    },
    #[cfg(feature = "physics-3d")]
    #[error(
        "navigation source {document} entity {entity} references retired component '{component}'. Migrate the source with 'nara migrate-spatial' and recook"
    )]
    RetiredSceneTransform {
        document: DocumentId,
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[cfg(feature = "physics-3d")]
    #[error("navigation scene entity {0} has an unresolved prefab")]
    UnexpandedPrefab(EntityUuid),
    #[cfg(feature = "physics-3d")]
    #[error("navigation scene entity {0} has a non-finite transform")]
    InvalidSceneTransform(EntityUuid),
    #[cfg(feature = "physics-3d")]
    #[error("navigation scene entity {entity} uses unsupported collider shape '{shape}'")]
    UnsupportedSceneCollider { entity: EntityUuid, shape: String },
    #[cfg(feature = "physics-3d")]
    #[error(
        "navigation scene entity {entity} ({component}) could not resolve obstacle product {product}{}: {reason}",
        source_path
            .as_deref()
            .map_or_else(String::new, |path| format!(" at '{path}'"))
    )]
    UnresolvedSceneObstacle {
        entity: EntityUuid,
        component: &'static str,
        product: AssetProductRef,
        source_path: Option<String>,
        reason: String,
    },
    #[error("navigation baking failed during {step}: {source}")]
    Recast {
        step: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[cfg(feature = "physics-3d")]
    #[error(transparent)]
    Collider(#[from] nara_physics3d::PhysicsError3d),
    #[error(transparent)]
    Asset(#[from] NavMeshError),
}

impl From<NavBakeError> for NavTileBakeError {
    fn from(error: NavBakeError) -> Self {
        Self::Baker(Box::new(error))
    }
}

impl NavBake3dGeometry {
    /// Sets the annotations shared by standalone and tiled bakes of this geometry.
    pub fn with_areas(
        mut self,
        regions: Vec<NavBakeRegion>,
        costs: [f32; AREA_COUNT],
    ) -> Result<Self, NavBakeError> {
        for (index, region) in regions.iter().enumerate() {
            region.volume(index)?;
        }
        for (index, &cost) in costs.iter().enumerate() {
            if !valid_cost(cost) {
                return Err(NavMeshError::InvalidAreaCost(NavAreaId(index as u8)).into());
            }
        }
        self.areas = BakeAreas { regions, costs };
        Ok(self)
    }

    /// Appends a centered terrain grid through its world transform, using the same cell
    /// diagonal as heightfield sampling and physics. Reflected transforms preserve winding.
    pub fn extend_heightfield(
        &mut self,
        field: &Heightfield3dAsset,
        transform: Transform,
    ) -> Result<(), NavBakeError> {
        if !transform.rotation.is_finite() {
            return Err(NavBakeError::InvalidGeometry);
        }
        let rows = field.rows();
        let columns = field.columns();
        let count = (rows - 1)
            .checked_mul(columns - 1)
            .and_then(|cells| cells.checked_mul(2))
            .ok_or(NavBakeError::TooLarge)?;
        let columns = columns as u32;
        let triangles = (0..rows as u32 - 1).flat_map(|row| {
            (0..columns - 1).flat_map(move |column| {
                let a = row * columns + column;
                let b = a + 1;
                let c = a + columns;
                [[a, c, b], [b, c, c + 1]]
            })
        });
        self.append(field.vertices(), triangles, count, transform.affine())
    }

    /// Appends the vertices and triangle list of a static render mesh, applying its world affine.
    pub fn extend_mesh(
        &mut self,
        mesh: &MeshAsset,
        transform: Affine3A,
    ) -> Result<(), NavBakeError> {
        if mesh.topology() != MeshTopology::TriangleList {
            return Err(NavBakeError::InvalidGeometry);
        }
        let mut indices = mesh.indices().iter();
        let triangles =
            std::iter::from_fn(|| Some([indices.next()?, indices.next()?, indices.next()?]));
        self.append(
            mesh.positions().iter().copied(),
            triangles,
            mesh.indices().len() / 3,
            transform,
        )
    }

    /// Appends the solid static geometry of the last physics step in entity and part order.
    /// On failure the geometry retains its previous contents.
    #[cfg(feature = "physics-3d")]
    pub fn extend_static_physics(&mut self, physics: &PhysicsWorld3d) -> Result<(), NavBakeError> {
        let vertex_count = self.vertices.len();
        let triangle_count = self.indices.len();
        for collider in physics.static_geometry() {
            if let Err(error) = self.extend_collider(collider.shape, collider.pose) {
                self.vertices.truncate(vertex_count);
                self.indices.truncate(triangle_count);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Appends an individual collider at its world pose.
    #[cfg(feature = "physics-3d")]
    pub fn extend_collider(
        &mut self,
        collider: &Collider3d,
        pose: PhysicsPose3d,
    ) -> Result<(), NavBakeError> {
        let mesh = collider.triangulate(pose)?;
        self.extend_triangles(&mesh.vertices, &mesh.triangles, Affine3A::IDENTITY)
    }

    /// Appends every convex part of a compound collider at its composed world pose.
    /// On failure the geometry retains its previous contents.
    #[cfg(feature = "physics-3d")]
    pub fn extend_compound_collider(
        &mut self,
        compound: &CompoundCollider3d,
        pose: PhysicsPose3d,
    ) -> Result<(), NavBakeError> {
        let vertex_count = self.vertices.len();
        let triangle_count = self.indices.len();
        for (part_pose, part) in compound.world_parts(pose)? {
            if let Err(error) = self.extend_collider(part, part_pose) {
                self.vertices.truncate(vertex_count);
                self.indices.truncate(triangle_count);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Appends an indexed triangle list. A reflected transform preserves the source winding.
    pub fn extend_triangles(
        &mut self,
        vertices: &[Vec3],
        triangles: &[[u32; 3]],
        transform: Affine3A,
    ) -> Result<(), NavBakeError> {
        self.append(
            vertices.iter().copied(),
            triangles.iter().copied(),
            triangles.len(),
            transform,
        )
    }

    fn append(
        &mut self,
        vertices: impl ExactSizeIterator<Item = Vec3>,
        triangles: impl IntoIterator<Item = [u32; 3]>,
        triangle_count: usize,
        transform: Affine3A,
    ) -> Result<(), NavBakeError> {
        use NavBakeError::{InvalidGeometry, TooLarge};
        let determinant = transform.matrix3.determinant();
        if !transform.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return Err(InvalidGeometry);
        }
        let offset = self.vertices.len();
        let start = self.indices.len();
        if offset.saturating_add(vertices.len()) > MAX_SOURCE_ROWS
            || start.saturating_add(triangle_count) > MAX_SOURCE_ROWS
        {
            return Err(TooLarge);
        }
        // Stream directly into the destination. Roll back both tails together on invalid input.
        self.vertices
            .try_reserve(vertices.len())
            .map_err(|_| TooLarge)?;
        self.indices
            .try_reserve(triangle_count)
            .map_err(|_| TooLarge)?;
        let result = (|| {
            for vertex in vertices {
                let vertex = transform.transform_point3a(vertex.into());
                if !vertex.is_finite() {
                    return Err(InvalidGeometry);
                }
                self.vertices.push(vertex);
            }
            let world = &self.vertices[offset..];
            for mut triangle in triangles {
                let [Some(&a), Some(&b), Some(&c)] =
                    triangle.map(|index| world.get(index as usize))
                else {
                    return Err(InvalidGeometry);
                };
                let normal = (b - a).cross(c - a);
                if !normal.is_finite() || !normal.length_squared().is_finite() {
                    return Err(InvalidGeometry);
                }
                if normal.length_squared() == 0.0 {
                    continue;
                }
                if determinant < 0.0 {
                    triangle.swap(1, 2);
                }
                // Each local index was checked against world, whose end is below 2^24.
                self.indices
                    .push(UVec3::from_array(triangle) + UVec3::splat(offset as u32));
            }
            Ok(())
        })();
        if result.is_err() || self.indices.len() == start {
            self.vertices.truncate(offset);
            self.indices.truncate(start);
        }
        result
    }

    /// Generates a HODXBN-ready walkable surface. Run this on a worker for large dynamic bakes.
    pub fn bake(self, settings: NavBake3dSettings) -> Result<NavMesh3dAsset, NavBakeError> {
        self.bake_with_navigation(settings, Vec::new())
    }

    fn bake_with_navigation(
        self,
        settings: NavBake3dSettings,
        links: Vec<LinkDeclaration>,
    ) -> Result<NavMesh3dAsset, NavBakeError> {
        if self.indices.is_empty() {
            return Err(NavBakeError::Empty);
        }
        let (lower, upper) = self
            .indices
            .iter()
            .flat_map(|face| face.to_array())
            .map(|index| self.vertices[index as usize])
            .fold(
                (Vec3A::splat(f32::INFINITY), Vec3A::splat(f32::NEG_INFINITY)),
                |(lower, upper), vertex| (lower.min(vertex), upper.max(vertex)),
            );
        let bounds = Aabb3d {
            min: lower.to_array().into(),
            max: upper.to_array().into(),
        };
        // Keep Nara's allocation and compact-span limits ahead of voxelization.
        let mut builder = settings.builder(bounds)?;
        settings.validate_config(builder.clone().build(), false)?;
        builder.area_volumes = self
            .areas
            .regions
            .iter()
            .enumerate()
            .map(|(index, region)| {
                let mut volume = region.volume(index)?;
                // Hodox reserves zero for blocked spans and maps 1..=64 to 0..=63.
                volume.area = AreaType(region.area + 1);
                Ok::<_, NavBakeError>(volume)
            })
            .collect::<Result<_, _>>()?;
        let bake = Bake3dSettings {
            builder,
            profile: settings.profile()?,
            wall_clearance: settings.clearance(),
            area_costs: self.areas.costs.map(f64::from),
        };
        let surface = RawSurface3d {
            triangles: self
                .indices
                .into_iter()
                .map(|t| t.to_array().map(|i| self.vertices[i as usize].to_array()))
                .collect(),
            areas: None,
        };
        let bundle = bake_trimesh_3d_to_bundle(&surface, &bake, nara_nav::NAV_SURFACE_GRID)
            .map_err(|error| match error {
                hodox_bake::BakeError::EmptySurface => NavBakeError::Empty,
                hodox_bake::BakeError::InvalidSettings => NavBakeError::InvalidSettings,
                hodox_bake::BakeError::Cook(error) => NavBakeError::Asset(error.into()),
                error => recast("surface baking")(error),
            })?;
        let mesh = NavMesh3dAsset::from_bundle(bundle)?;
        if links.is_empty() {
            return Ok(mesh);
        }
        let areas = mesh.triangle_areas().to_vec();
        Ok(mesh.with_navigation(areas, self.areas.costs, links)?)
    }
}

fn polygon_asset(
    polygons: PolygonNavmesh,
    area_costs: [f32; AREA_COUNT],
    settings: NavBake3dSettings,
) -> Result<NavMesh3dAsset, NavBakeError> {
    let scale = Vec3::new(polygons.cell_size, polygons.cell_height, polygons.cell_size);
    let origin = Vec3::from_array(polygons.aabb.min.to_array());
    let vertices = polygons
        .vertices
        .iter()
        .map(|vertex| origin + Vec3::from_array(vertex.as_vec3().to_array()) * scale)
        .collect();
    // Recast triangulates the contours with three vertices per polygon. Shared indices
    // already describe both sides of every portal, including edges between regions.
    let (faces, _) = polygons.polygons.as_chunks::<3>();
    bake_faces(vertices, faces, &polygons.areas, area_costs, settings)
}

fn build_polygons(
    mesh: TriMesh,
    config: Config,
    regions: &[ConvexVolume],
    carve: impl FnOnce(&mut rerecast::CompactHeightfield),
) -> Result<PolygonNavmesh, NavBakeError> {
    let mut heightfield = HeightfieldBuilder {
        aabb: config.aabb,
        cell_size: config.cell_size,
        cell_height: config.cell_height,
    }
    .build()
    .map_err(recast("heightfield"))?;
    heightfield
        .populate_from_trimesh(mesh, config.walkable_height, config.walkable_climb)
        .map_err(recast("rasterization"))?;
    let mut compact = heightfield
        .into_compact(config.walkable_height, config.walkable_climb)
        .map_err(recast("heightfield compaction"))?;
    carve(&mut compact);
    if config.walkable_radius > 0 {
        compact.erode_walkable_area(config.walkable_radius);
    }
    for region in regions {
        compact.mark_convex_poly_area(region);
    }
    compact.build_distance_field();
    compact
        .build_regions(0, config.min_region_area, config.merge_region_area)
        .map_err(recast("regions"))?;
    compact
        .build_contours(
            config.max_simplification_error,
            config.max_edge_len,
            config.contour_flags,
        )
        .into_polygon_mesh(config.max_vertices_per_polygon)
        .map_err(recast("polygons"))
}

/// Bakes a standalone heightfield into a HODXBN-ready walkable surface.
pub fn bake_nav_mesh_from_heightfield(
    field: &Heightfield3dAsset,
    transform: Transform,
    settings: NavBake3dSettings,
) -> Result<NavMesh3dAsset, NavBakeError> {
    let mut geometry = NavBake3dGeometry::default();
    geometry.extend_heightfield(field, transform)?;
    geometry.bake(settings)
}

fn bake_faces(
    vertices: Vec<Vec3>,
    faces: &[[u16; 3]],
    areas: &[AreaType],
    area_costs: [f32; AREA_COUNT],
    settings: NavBake3dSettings,
) -> Result<NavMesh3dAsset, NavBakeError> {
    if faces.len() != areas.len() {
        return Err(NavMeshError::InvalidAreaCount.into());
    }
    let mut triangles = Vec::with_capacity(faces.len());
    let mut triangle_areas = Vec::with_capacity(faces.len());
    for (index, (face, &area)) in faces.iter().zip(areas).enumerate() {
        let [Some(a), Some(b), Some(c)] = face.map(|i| vertices.get(usize::from(i))) else {
            return Err(NavMeshError::InvalidTriangle(index).into());
        };
        // Recast's loose contour triangulation can leave a repeated or collinear corner.
        let cross_y = (b.as_dvec3() - a.as_dvec3())
            .cross(c.as_dvec3() - a.as_dvec3())
            .y;
        if cross_y.abs() <= f64::from(f32::MIN_POSITIVE) {
            continue;
        }
        triangles.push(face.map(u32::from));
        triangle_areas.push(if area == AreaType::DEFAULT_WALKABLE {
            NavAreaId::default()
        } else {
            NavAreaId(area.0)
        });
    }
    if triangles.is_empty() {
        return Err(NavBakeError::Empty);
    }
    let profile = hodox_cook::ProfileProduct {
        profile: settings.profile()?,
        wall_clearance: settings.clearance(),
    };
    Ok(
        NavMesh3dAsset::new_with_profile(vertices, triangles, profile)?
            .with_areas(triangle_areas, area_costs)?,
    )
}

impl NavBake3dSettings {
    fn config(self, bounds: Aabb3d, tiled: bool) -> Result<Config, NavBakeError> {
        self.validate_config(self.builder(bounds)?.build(), tiled)
    }

    fn sampling_radius(self) -> f32 {
        if self.agent_radius == 0. {
            Self::default().agent_radius
        } else {
            self.agent_radius
        }
    }

    fn clearance(self) -> WallClearanceConvention {
        if self.agent_radius == 0. {
            WallClearanceConvention::SolidBoundary
        } else {
            WallClearanceConvention::ErodedAgentCenter
        }
    }

    fn profile(self) -> Result<AgentProfile, NavBakeError> {
        // A positive binary64 sentinel rounds to exactly zero in Recast.
        AgentProfile::new(
            self.sampling_radius().into(),
            self.agent_height.into(),
            f64::from(self.max_step_height).max(f64::MIN_POSITIVE),
            f64::from(self.max_slope_degrees).to_radians(),
        )
        .ok_or(NavBakeError::InvalidSettings)
    }

    fn builder(self, bounds: Aabb3d) -> Result<ConfigBuilder, NavBakeError> {
        let Self {
            agent_height,
            max_slope_degrees,
            max_step_height,
            ..
        } = self;
        let agent_radius = self.sampling_radius();
        let defaults = ConfigBuilder::default();
        let valid_agent = agent_radius.is_finite()
            && agent_radius > 0.0
            && agent_height.is_finite()
            && (0.0..agent_height).contains(&max_step_height);
        let valid_slope = 0.0 < max_slope_degrees && max_slope_degrees < 90.0;
        let inverse_cell_size = (agent_radius / defaults.cell_size_fraction).recip();
        if !valid_agent || !valid_slope || !inverse_cell_size.is_finite() {
            return Err(NavBakeError::InvalidSettings);
        }
        // The overlap of two u8 compact spans must still fit the agent after a step up.
        // Reserve one voxel for rounding in ConfigBuilder's world-to-voxel conversion.
        let usable_span = f32::from(u8::MAX - 1);
        let min_cell_height = agent_height / usable_span + max_step_height / usable_span;
        Ok(ConfigBuilder {
            aabb: bounds,
            agent_height,
            agent_radius,
            cell_height_fraction: defaults
                .cell_height_fraction
                .min(agent_radius / min_cell_height),
            walkable_climb: max_step_height,
            walkable_slope_angle: max_slope_degrees.to_radians(),
            min_region_size: 4,
            merge_region_size: 16,
            max_vertices_per_polygon: 3,
            ..defaults
        })
    }

    fn validate_config(self, mut config: Config, tiled: bool) -> Result<Config, NavBakeError> {
        let agent_height = self.agent_height;
        if self.agent_radius == 0. {
            config.walkable_radius = 0;
        }
        if !(3..=u16::from(u8::MAX)).contains(&config.walkable_height)
            || config.walkable_height.saturating_add(config.walkable_climb) > u16::from(u8::MAX)
            || !config.cell_height.recip().is_finite()
        {
            return Err(NavBakeError::InvalidSettings);
        }
        let [width, depth] = [config.width, config.height].map(u32::from);
        if width < 2 || depth < 2 {
            return Err(NavBakeError::Empty);
        }
        if tiled {
            let cell = f64::from(config.cell_height);
            config.aabb.min.y = ((f64::from(config.aabb.min.y) / cell).floor() * cell) as f32;
            // The bake context can contain only a few columns of a continuous region.
            // Erosion still enforces agent clearance before the tiles are stitched.
            config.min_region_area = 0;
        }
        config.aabb.max.y += agent_height + config.cell_height;
        let height = (config.aabb.max.y - config.aabb.min.y) / config.cell_height;
        // Recast squares contour diagonals in i32 and stores span elevations in u16.
        let diagonal_squared = u64::from(width).pow(2) + u64::from(depth).pow(2);
        if width
            .checked_mul(depth)
            .is_none_or(|columns| columns > MAX_COLUMNS)
            || diagonal_squared > i32::MAX as u64
            || !(0.0..=65_000.0).contains(&height)
        {
            return Err(NavBakeError::TooLarge);
        }
        Ok(config)
    }
}

fn recast<E: std::error::Error + Send + Sync + 'static>(
    step: &'static str,
) -> impl FnOnce(E) -> NavBakeError {
    move |source| NavBakeError::Recast {
        step,
        source: Box::new(source),
    }
}

#[cfg(test)]
mod tests;
