use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io,
};

use nara_asset::{
    AssetImporter, AssetPath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    NAV_MESH_EXTENSIONS, NAV_MESH_IMPORTER, NpakEntryKind,
};
use nara_core::{Affine3A, AssetId, Quat, Vec2, Vec3, vfs::AssetPath as VfsAssetPath};
use nara_physics3d::{Collider3d, PhysicsPose3d};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{
    authoring::{SceneDocument, builtin_component_schemas, prefab::expand_prefabs_for_editor},
    components::{Collider3dSource, RigidBody3dSource, Sensor3d},
    spatial::Transform3d,
};
use serde::Deserialize;

use super::{
    NavAreaPolygon2d, NavBake2dInput, NavBake2dSettings, NavBakeGeometry, NavBakeRegion,
    NavBakeSettings, bake_nav_mesh_2d,
};
use crate::{
    NavAreaId, NavMeshAsset, NavMeshError, NavQueryError, OffMeshLink2d, OffMeshLink3d,
    query::{AREA_COUNT, DEFAULT_AREA_COSTS, LinkDeclaration, valid_cost},
};

/// Maximum encoded size of a `.nav.ron` recipe.
pub const MAX_NAV_RECIPE_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECIPE_SCENES: usize = 256;
const MAX_RECIPE_REGIONS: usize = 256;
#[cfg(any(unix, windows))]
const MAX_SCENE_SOURCE_BYTES: usize = 64 * 1024 * 1024;

/// Registers the `.nav.ron` navigation recipe importer for Cook or project-asset loading.
/// A recipe has either 3D fields at the top level or a `two_d` record for an XY mesh.
/// Both use the top-level `area_costs` map and version 1 (the default).
///
/// ```ron
/// (
///     version: 1,
///     two_d: Some((
///         walkable: [[(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
///         settings: (agent_radius: 0.3),
///     )),
/// )
/// ```
pub fn register_nav_importers(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(NavImporter)
}

struct NavImporter;

impl AssetImporter for NavImporter {
    fn id(&self) -> &str {
        NAV_MESH_IMPORTER
    }

    fn version(&self) -> &str {
        "nara.nav-mesh.nnav.v1.xy-xyz"
    }

    fn extensions(&self) -> &[&str] {
        NAV_MESH_EXTENSIONS
    }

    fn uses_source_path(&self) -> bool {
        true
    }

    fn source_limit(&self) -> usize {
        MAX_NAV_RECIPE_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let mut recipe = Recipe::parse(bytes)?;
        let cooked = match recipe.two_d.take() {
            Some(two_d) => {
                if recipe.settings.is_some()
                    || !recipe.scenes.is_empty()
                    || !recipe.geometry.is_empty()
                    || !recipe.regions.is_empty()
                    || !recipe.off_mesh_links.is_empty()
                {
                    return Err(ImportError::adapter(
                        "the two_d recipe cannot include 3D fields",
                    ));
                }
                two_d.bake(decode_area_costs(recipe.area_costs)?)?
            }
            None => bake_3d(recipe, context, &[])?.encode_cooked(),
        };
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::NavMesh,
            cooked,
            Vec::new(),
        ))
    }
}

/// Bakes a `.nav.ron` recipe with optional unsaved replacements for asset-root-relative scene paths.
///
/// Scenes not overridden, and any remaining source prefab instances, use the import context's
/// scoped dependency reader so Cook can invalidate cached output on source changes. Unsaved
/// overrides prevent reuse of the result from the persistent import cache.
///
/// `area_costs` maps area IDs in `0..64` to positive, finite distance multipliers.
/// `regions` contains up to 256 `(min: (x, y, z), max: (x, y, z), area: id)` boxes in world
/// scene units. Later boxes take precedence where they overlap. Recast labels walkable voxels
/// before building the triangle mesh so area boundaries can form portals.
/// `off_mesh_links` contains `(start: (x, y, z), end: (x, y, z), ...)` records. Defaults are
/// `bidirectional: false`, `max_snap_distance: 0.5`, `cost_multiplier: 1.0`, `area: 0`, `tag: 0`.
pub fn bake_recipe_with_scene_overrides(
    bytes: &[u8],
    context: &ImportContext<'_>,
    scene_overrides: &[(&str, &SceneDocument)],
) -> Result<NavMeshAsset, ImportError> {
    let recipe = Recipe::parse(bytes)?;
    if recipe.two_d.is_some() {
        return Err(ImportError::adapter(
            "scene overrides require a 3D navigation recipe",
        ));
    }
    bake_3d(recipe, context, scene_overrides)
}

fn bake_3d(
    recipe: Recipe,
    context: &ImportContext<'_>,
    scene_overrides: &[(&str, &SceneDocument)],
) -> Result<NavMeshAsset, ImportError> {
    if recipe.scenes.len() > MAX_RECIPE_SCENES {
        return Err(ImportError::adapter(format!(
            "navigation recipe lists {} scenes, exceeding the limit of {MAX_RECIPE_SCENES}",
            recipe.scenes.len()
        )));
    }
    if recipe.regions.len() > MAX_RECIPE_REGIONS {
        return Err(ImportError::adapter(format!(
            "navigation recipe lists {} regions, exceeding the limit of {MAX_RECIPE_REGIONS}",
            recipe.regions.len()
        )));
    }
    let area_costs = decode_area_costs(recipe.area_costs)?;
    let mut seen = BTreeSet::new();
    for path in &recipe.scenes {
        validate_scene_path(path)?;
        if !seen.insert(path) {
            return Err(ImportError::adapter(format!(
                "duplicate navigation recipe scene '{path}'"
            )));
        }
    }
    let mut overrides = BTreeMap::new();
    for &(path, scene) in scene_overrides {
        validate_scene_path(path)?;
        if overrides.insert(path, scene).is_some() {
            return Err(ImportError::adapter(format!(
                "duplicate navigation scene override '{path}'"
            )));
        }
    }
    #[cfg(any(unix, windows))]
    if !overrides.is_empty()
        && let Some(io) = context.dependency_io()
    {
        io.invalidate_observations();
    }

    let mut geometry = NavBakeGeometry::default();
    for input in recipe.geometry {
        match input {
            Source::Cuboid {
                center,
                half_extents,
            } => geometry.extend_collider(
                &Collider3d::Cuboid {
                    half_extents: Vec3::from_array(half_extents),
                },
                PhysicsPose3d::new(Vec3::from_array(center), Quat::IDENTITY),
            ),
            Source::Triangles { vertices, indices } => {
                let vertices = vertices
                    .into_iter()
                    .map(Vec3::from_array)
                    .collect::<Vec<_>>();
                geometry.extend_triangles(&vertices, &indices, Affine3A::IDENTITY)
            }
        }
        .map_err(ImportError::adapter)?;
    }
    let mut schemas = None;
    for path in &recipe.scenes {
        let scene = match overrides.get(path.as_str()) {
            Some(&scene) => Cow::Borrowed(scene),
            None => Cow::Owned(read_scene(context, path)?),
        };
        if scene.entities.iter().any(|row| row.prefab.is_some()) {
            let schemas = match &mut schemas {
                Some(schemas) => schemas,
                slot => slot.insert(
                    ComponentSchemaCatalog::from_components(
                        builtin_component_schemas().map_err(ImportError::adapter)?,
                    )
                    .map_err(ImportError::adapter)?,
                ),
            };
            let mut load_failure = None;
            let expanded = expand_prefabs_for_editor(&scene, schemas, |id| {
                read_prefab(context, id).map_err(|error| {
                    let message = error.to_string();
                    load_failure = Some(error);
                    message
                })
            })
            .map_err(|error| load_failure.unwrap_or_else(|| ImportError::adapter(error)))?;
            if let Some(edit) = expanded.deferred_overrides.iter().find(|edit| {
                matches!(
                    edit.component.as_str(),
                    Transform3d::COMPONENT_ID
                        | Collider3dSource::COMPONENT_ID
                        | RigidBody3dSource::COMPONENT_ID
                        | Sensor3d::COMPONENT_ID
                )
            }) {
                return Err(ImportError::adapter(format!(
                    "navigation scene '{path}' cannot apply override '{}' on entity {}",
                    edit.address, edit.target
                )));
            }
            geometry.extend_scene_document(&expanded.document)
        } else {
            geometry.extend_scene_document(&scene)
        }
        .map_err(ImportError::adapter)?;
    }
    geometry
        .with_areas(recipe.regions, area_costs)
        .map_err(ImportError::adapter)?
        .bake_with_navigation(
            recipe.settings.unwrap_or_default(),
            recipe
                .off_mesh_links
                .into_iter()
                .map(LinkDeclaration::from)
                .collect(),
        )
        .map_err(ImportError::adapter)
}

fn decode_area_costs(recipe: BTreeMap<u8, f32>) -> Result<[f32; AREA_COUNT], ImportError> {
    let mut area_costs = DEFAULT_AREA_COSTS;
    for (area, cost) in recipe {
        let slot = area_costs
            .get_mut(usize::from(area))
            .ok_or_else(|| ImportError::adapter(NavQueryError::InvalidArea(NavAreaId(area))))?;
        if !valid_cost(cost) {
            return Err(ImportError::adapter(NavMeshError::InvalidAreaCost(
                NavAreaId(area),
            )));
        }
        *slot = cost;
    }
    Ok(area_costs)
}

fn validate_scene_path(path: &str) -> Result<(), ImportError> {
    VfsAssetPath::new(path)
        .and_then(|_| {
            AssetPath::new(path).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        })
        .map(|_| ())
        .map_err(|source| ImportError::ResolveDependency {
            path: path.to_owned(),
            source,
        })
}

fn read_scene(context: &ImportContext<'_>, path: &str) -> Result<SceneDocument, ImportError> {
    #[cfg(any(unix, windows))]
    {
        let io = context
            .dependency_io()
            .ok_or(ImportError::NoProjectSource)?;
        let bytes = io
            .read_path(path, MAX_SCENE_SOURCE_BYTES)
            .map_err(|source| ImportError::ResolveDependency {
                path: path.to_owned(),
                source,
            })?;
        parse_document(&bytes)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (context, path);
        Err(ImportError::NoProjectSource)
    }
}

fn read_prefab(context: &ImportContext<'_>, id: AssetId) -> Result<SceneDocument, ImportError> {
    #[cfg(any(unix, windows))]
    {
        parse_document(&context.read_dependency_source(id, MAX_SCENE_SOURCE_BYTES)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = context;
        Err(ImportError::NoDependencySource(id))
    }
}

#[cfg(any(unix, windows))]
fn parse_document(bytes: &[u8]) -> Result<SceneDocument, ImportError> {
    let source = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
    SceneDocument::parse(source).map_err(ImportError::adapter)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    #[serde(default = "recipe_version")]
    version: u16,
    #[serde(default, deserialize_with = "read_settings")]
    settings: Option<NavBakeSettings>,
    #[serde(default)]
    two_d: Option<Recipe2d>,
    #[serde(default)]
    scenes: Vec<String>,
    #[serde(default)]
    geometry: Vec<Source>,
    #[serde(default)]
    area_costs: BTreeMap<u8, f32>,
    #[serde(default)]
    regions: Vec<NavBakeRegion>,
    #[serde(default)]
    off_mesh_links: Vec<OffMeshLinkSource<3>>,
}

impl Recipe {
    fn parse(bytes: &[u8]) -> Result<Self, ImportError> {
        if bytes.len() > MAX_NAV_RECIPE_SOURCE_BYTES {
            return Err(ImportError::SourceTooLarge {
                actual: bytes.len(),
                limit: MAX_NAV_RECIPE_SOURCE_BYTES,
            });
        }
        let recipe: Self = ron::Options::default()
            .with_recursion_limit(32)
            .from_bytes(bytes)
            .map_err(ImportError::adapter)?;
        if recipe.version != recipe_version() {
            return Err(ImportError::adapter(format!(
                "unsupported navigation recipe version {}",
                recipe.version
            )));
        }
        Ok(recipe)
    }
}

const fn recipe_version() -> u16 {
    1
}

fn read_settings<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<NavBakeSettings>, D::Error> {
    NavBakeSettings::deserialize(input).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe2d {
    walkable: Vec<Vec<[f32; 2]>>,
    #[serde(default)]
    holes: Vec<Vec<[f32; 2]>>,
    #[serde(default)]
    settings: NavBake2dSettings,
    #[serde(default)]
    regions: Vec<Region2dSource>,
    #[serde(default)]
    off_mesh_links: Vec<OffMeshLinkSource<2>>,
}

impl Recipe2d {
    fn bake(self, area_costs: [f32; AREA_COUNT]) -> Result<Vec<u8>, ImportError> {
        let polygon = |points: Vec<[f32; 2]>| points.into_iter().map(Vec2::from_array).collect();
        let input = NavBake2dInput {
            walkable: self.walkable.into_iter().map(polygon).collect(),
            holes: self.holes.into_iter().map(polygon).collect(),
            regions: self
                .regions
                .into_iter()
                .map(|region| NavAreaPolygon2d {
                    vertices: polygon(region.vertices),
                    area: NavAreaId(region.area),
                })
                .collect(),
            off_mesh_links: self
                .off_mesh_links
                .into_iter()
                .map(OffMeshLink2d::from)
                .collect(),
            area_costs,
        };
        Ok(bake_nav_mesh_2d(input, self.settings)
            .map_err(ImportError::adapter)?
            .encode_cooked())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Region2dSource {
    vertices: Vec<[f32; 2]>,
    area: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "[f32; N]: Deserialize<'de>"))]
struct OffMeshLinkSource<const N: usize> {
    start: [f32; N],
    end: [f32; N],
    #[serde(default)]
    bidirectional: bool,
    #[serde(default = "default_link_cost")]
    cost_multiplier: f32,
    #[serde(default)]
    area: u8,
    #[serde(default)]
    tag: u32,
    #[serde(default = "default_link_snap_distance")]
    max_snap_distance: f32,
}

impl From<OffMeshLinkSource<3>> for LinkDeclaration {
    fn from(source: OffMeshLinkSource<3>) -> Self {
        Self {
            link: OffMeshLink3d {
                start: Vec3::from_array(source.start),
                end: Vec3::from_array(source.end),
                bidirectional: source.bidirectional,
                cost_multiplier: source.cost_multiplier,
                area: NavAreaId(source.area),
                tag: source.tag,
            },
            max_snap_distance: source.max_snap_distance,
        }
    }
}

impl From<OffMeshLinkSource<2>> for OffMeshLink2d {
    fn from(source: OffMeshLinkSource<2>) -> Self {
        Self {
            start: Vec2::from_array(source.start),
            end: Vec2::from_array(source.end),
            bidirectional: source.bidirectional,
            cost_multiplier: source.cost_multiplier,
            area: NavAreaId(source.area),
            tag: source.tag,
            max_snap_distance: source.max_snap_distance,
        }
    }
}

fn default_link_cost() -> f32 {
    1.0
}

fn default_link_snap_distance() -> f32 {
    0.5
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Source {
    Cuboid {
        center: [f32; 3],
        half_extents: [f32; 3],
    },
    Triangles {
        vertices: Vec<[f32; 3]>,
        indices: Vec<[u32; 3]>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_recipe_imports_xy_geometry_without_changing_the_product_kind() {
        let meta = nara_asset::AssetMeta::from_ron(
            r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000043", importer: "nara.nav-mesh", settings: ())"#,
        ).unwrap();
        let context = ImportContext::new(&meta, "test");
        let mut registry = ImporterRegistry::default();
        register_nav_importers(&mut registry).unwrap();
        let recipe = br#"(
            version: 1,
            area_costs: {3: 2.0},
            two_d: Some((
                walkable: [[(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
                holes: [[(3.0, 3.0), (5.0, 3.0), (5.0, 5.0), (3.0, 5.0)]],
                regions: [(vertices: [(0.0, 0.0), (2.0, 0.0), (2.0, 8.0), (0.0, 8.0)], area: 3)],
                off_mesh_links: [(start: (2.0, 4.0), end: (6.0, 4.0), area: 3, tag: 7)],
                settings: (agent_radius: 0.25),
            )),
        )"#;
        let bundle = registry.import(recipe, &context).unwrap();
        let product = bundle.primary();
        assert_eq!(product.kind, NpakEntryKind::NavMesh);
        let mesh = crate::NavMesh2dAsset::from_cooked(&product.bytes).unwrap();
        assert_eq!(mesh.area_cost(NavAreaId(3)), Some(2.0));
        assert!(mesh.triangle_areas().contains(&NavAreaId(3)));
        assert_eq!(mesh.off_mesh_links().next().unwrap().tag, 7);
        assert_eq!(registry.import(recipe, &context).unwrap(), bundle);
    }
}
