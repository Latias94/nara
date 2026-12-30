mod gridmap;
#[cfg(feature = "physics-3d")]
mod scene;
#[cfg(feature = "physics-3d")]
mod source;
mod tiled;
pub use gridmap::{GridMapNavSnapshot, GridMapNavTileBaker};

#[cfg(feature = "physics-3d")]
pub use scene::{NavSceneAssetError, NavSceneGeometryResolver};
#[cfg(feature = "physics-3d")]
pub use source::{
    bake_recipe_with_scene_overrides, bake_recipe_with_scene_overrides_and_resolver,
    register_nav_3d_importer,
};
pub use tiled::RerecastTileBaker;

use glam::Vec3A;
use hodox_bake::{
    AgentProfile, AreaModifier3d, AreaVolume3d, Bake3dSettings, FaceSidedness, RawSurface3d,
    WallClearanceConvention, bake_trimesh_3d_to_bundle,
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
    fn volume(&self, index: usize) -> Result<AreaVolume3d, NavBakeError> {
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
        let [x, y, z] = self.min.map(f64::from);
        let [right, top, back] = self.max.map(f64::from);
        Ok(AreaVolume3d {
            vertices: vec![[x, z], [right, z], [right, back], [x, back]],
            min_y: y,
            max_y: top,
            modifier: AreaModifier3d::Area(hodox_bake::NavAreaId::new(self.area).unwrap()),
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
        let bake = settings.bake_settings(&self.areas)?;
        settings.check_extent(upper - lower, &bake)?;
        let surface = RawSurface3d {
            triangles: self
                .indices
                .into_iter()
                .map(|t| t.to_array().map(|i| self.vertices[i as usize].to_array()))
                .collect(),
            areas: None,
        };
        let bundle = bake_trimesh_3d_to_bundle(&surface, &bake, nara_nav::NAV_SURFACE_GRID)
            .map_err(bake_error)?;
        let mesh = NavMesh3dAsset::from_bundle(bundle)?;
        if links.is_empty() {
            return Ok(mesh);
        }
        let areas = mesh.triangle_areas().to_vec();
        Ok(mesh.with_navigation(areas, self.areas.costs, links)?)
    }
}

pub fn bake_nav_mesh_from_heightfield(
    field: &Heightfield3dAsset,
    transform: Transform,
    settings: NavBake3dSettings,
) -> Result<NavMesh3dAsset, NavBakeError> {
    let mut geometry = NavBake3dGeometry::default();
    geometry.extend_heightfield(field, transform)?;
    geometry.bake(settings)
}

fn bake_error(error: hodox_bake::BakeError) -> NavBakeError {
    use hodox_bake::BakeError;
    match error {
        BakeError::EmptySurface => NavBakeError::Empty,
        BakeError::BudgetExceeded => NavBakeError::TooLarge,
        BakeError::InvalidSettings => NavBakeError::InvalidSettings,
        BakeError::InvalidSurface => NavBakeError::InvalidGeometry,
        BakeError::Cook(error) => NavBakeError::Asset(error.into()),
        error => NavBakeError::Recast {
            step: "surface baking",
            source: Box::new(error),
        },
    }
}

impl NavBake3dSettings {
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

    fn bake_settings(self, areas: &BakeAreas) -> Result<Bake3dSettings, NavBakeError> {
        let radius = self.sampling_radius();
        let cell_size = radius / 3.;
        // Reserve one compact voxel for rounding when a tall agent steps up.
        let cell_height = (radius / 4.).max((self.agent_height + self.max_step_height) / 254.);
        if !cell_size.is_normal()
            || cell_size <= 0.
            || !cell_height.is_normal()
            || !(0. ..self.agent_height).contains(&self.max_step_height)
            || !(self.max_slope_degrees > 0. && self.max_slope_degrees < 90.)
            || (self.agent_height / cell_height).ceil() < 3.
        {
            return Err(NavBakeError::InvalidSettings);
        }
        Ok(Bake3dSettings {
            profile: self.profile()?,
            wall_clearance: self.clearance(),
            face_sidedness: FaceSidedness::UpwardOnly,
            cell_size,
            cell_height,
            min_region_area: 16,
            merge_region_area: 256,
            area_volumes: areas
                .regions
                .iter()
                .enumerate()
                .map(|(i, r)| r.volume(i))
                .collect::<Result<_, _>>()?,
            area_costs: areas.costs.map(f64::from),
            ..Default::default()
        })
    }
    fn check_extent(self, extent: Vec3A, settings: &Bake3dSettings) -> Result<(), NavBakeError> {
        let [width, depth] = [extent.x, extent.z].map(|v| (v / settings.cell_size).round() as u32);
        if width < 2 || depth < 2 {
            return Err(NavBakeError::Empty);
        }
        let height = (extent.y + self.agent_height + settings.cell_height) / settings.cell_height;
        if width.saturating_mul(depth) > MAX_COLUMNS
            || u64::from(width).pow(2) + u64::from(depth).pow(2) > i32::MAX as u64
            || !(0. ..=65_000.).contains(&height)
        {
            return Err(NavBakeError::TooLarge);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
