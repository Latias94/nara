use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io,
};

use nara_asset::{
    AssetImporter, AssetPath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    NAV_MESH_3D_EXTENSIONS, NAV_MESH_3D_IMPORTER, NpakEntryKind,
};
use nara_core::{Affine3A, AssetId, Quat, Vec3, vfs::VfsPath};
use nara_nav::{
    NavAreaId, NavMesh3dAsset, OffMeshLink3d, OffMeshLinkDeclaration3d as LinkDeclaration,
};
use nara_physics3d::{Collider3d, PhysicsPose3d};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{
    authoring::{SceneDocument, builtin_component_schemas, prefab::expand_prefabs_for_editor},
    components::{Collider3dSource, ModelScene3dSource, RigidBody3d, Sensor3d},
    spatial::Transform,
};
use serde::Deserialize;

use super::scene::reject_retired_transforms;
use super::{NavBake3dGeometry, NavBake3dSettings, NavBakeRegion, NavSceneGeometryResolver};
use crate::bake::recipe::{
    MAX_NAV_RECIPE_SOURCE_BYTES, OffMeshLinkSource, decode_area_costs, parse_recipe,
    recipe_version, validate_version,
};

const MAX_RECIPE_SCENES: usize = 256;
const MAX_RECIPE_REGIONS: usize = 256;
#[cfg(any(unix, windows))]
const MAX_SCENE_SOURCE_BYTES: usize = 64 * 1024 * 1024;

/// Registers the `.nav3d.ron` recipe importer for Cook or project-asset loading.
pub fn register_nav_3d_importer(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(NavImporter3d)
}

struct NavImporter3d;

impl AssetImporter for NavImporter3d {
    fn id(&self) -> &str {
        NAV_MESH_3D_IMPORTER
    }

    fn version(&self) -> &str {
        "nara.nav-mesh-3d.hodxbn.v1.1"
    }

    fn extensions(&self) -> &[&str] {
        NAV_MESH_3D_EXTENSIONS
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
        let mesh = bake_recipe_with_scene_overrides(bytes, context, &[])?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::NavMesh3d,
            mesh.encode_cooked(),
            Vec::new(),
        ))
    }
}

/// Bakes a `.nav3d.ron` recipe with optional unsaved replacements for asset-root-relative scene paths.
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
) -> Result<NavMesh3dAsset, ImportError> {
    let recipe: Recipe = parse_recipe(bytes)?;
    validate_version(recipe.version)?;
    bake_3d(recipe, context, scene_overrides, None)
}

/// Bakes a `.nav3d.ron` recipe with optional unsaved scene replacements and a GPU-free resolver
/// for model, mesh, and convex-hull collision products referenced by authored scenes.
pub fn bake_recipe_with_scene_overrides_and_resolver(
    bytes: &[u8],
    context: &ImportContext<'_>,
    scene_overrides: &[(&str, &SceneDocument)],
    resolver: &mut dyn NavSceneGeometryResolver,
) -> Result<NavMesh3dAsset, ImportError> {
    let recipe: Recipe = parse_recipe(bytes)?;
    validate_version(recipe.version)?;
    bake_3d(recipe, context, scene_overrides, Some(resolver))
}

fn bake_3d<'r>(
    recipe: Recipe,
    context: &ImportContext<'_>,
    scene_overrides: &[(&str, &SceneDocument)],
    mut resolver: Option<&mut (dyn NavSceneGeometryResolver + 'r)>,
) -> Result<NavMesh3dAsset, ImportError> {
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

    let mut geometry = NavBake3dGeometry::default();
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
            reject_retired_transforms(&scene).map_err(ImportError::adapter)?;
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
                    Transform::COMPONENT_ID
                        | Collider3dSource::COMPONENT_ID
                        | ModelScene3dSource::COMPONENT_ID
                        | RigidBody3d::COMPONENT_ID
                        | Sensor3d::COMPONENT_ID
                )
            }) {
                return Err(ImportError::adapter(format!(
                    "navigation scene '{path}' cannot apply override '{}' on entity {}",
                    edit.address, edit.target
                )));
            }
            geometry.extend_scene_document_inner(&expanded.document, resolver.as_deref_mut())
        } else {
            geometry.extend_scene_document_inner(&scene, resolver.as_deref_mut())
        }
        .map_err(ImportError::adapter)?;
    }
    geometry
        .with_areas(recipe.regions, area_costs)
        .map_err(ImportError::adapter)?
        .bake_with_navigation(
            recipe.settings,
            recipe
                .off_mesh_links
                .into_iter()
                .map(LinkDeclaration::from)
                .collect(),
        )
        .map_err(ImportError::adapter)
}

fn validate_scene_path(path: &str) -> Result<(), ImportError> {
    VfsPath::new(path)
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
        let prefab = parse_document(&context.read_dependency_source(id, MAX_SCENE_SOURCE_BYTES)?)?;
        reject_retired_transforms(&prefab).map_err(ImportError::adapter)?;
        Ok(prefab)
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
    #[serde(default)]
    settings: NavBake3dSettings,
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
