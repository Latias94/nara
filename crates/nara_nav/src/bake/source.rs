use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io,
};

use nara_asset::{
    AssetImporter, AssetPath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    NAV_MESH_EXTENSIONS, NAV_MESH_IMPORTER, NpakEntryKind,
};
use nara_core::{Affine3A, AssetId, Quat, Vec3, vfs::AssetPath as VfsAssetPath};
use nara_physics3d::{Collider3d, PhysicsPose3d};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{
    authoring::{SceneDocument, builtin_component_schemas, prefab::expand_prefabs_for_editor},
    components::{Collider3dSource, RigidBody3dSource, Sensor3d},
    spatial::Transform3d,
};
use serde::Deserialize;

use super::{NavBakeGeometry, NavBakeSettings};
use crate::NavMeshAsset;

/// Maximum encoded size of a `.nav.ron` recipe.
pub const MAX_NAV_RECIPE_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECIPE_SCENES: usize = 256;
#[cfg(any(unix, windows))]
const MAX_SCENE_SOURCE_BYTES: usize = 64 * 1024 * 1024;

/// Registers the `.nav.ron` navigation recipe importer for Cook or project-asset loading.
pub fn register_nav_importers(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(NavImporter)
}

struct NavImporter;

impl AssetImporter for NavImporter {
    fn id(&self) -> &str {
        NAV_MESH_IMPORTER
    }

    fn version(&self) -> &str {
        "nara.nav-mesh.nnav.v1.rerecast-1.0.0"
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
        let asset = bake_recipe_with_scene_overrides(bytes, context, &[])?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::NavMesh,
            asset.encode_cooked(),
            Vec::new(),
        ))
    }
}

/// Bakes a `.nav.ron` recipe with optional unsaved replacements for asset-root-relative scene paths.
///
/// Scenes not overridden, and any remaining source prefab instances, use the import context's
/// scoped dependency reader so Cook can invalidate cached output on source changes. Unsaved
/// overrides prevent reuse of the result from the persistent import cache.
pub fn bake_recipe_with_scene_overrides(
    bytes: &[u8],
    context: &ImportContext<'_>,
    scene_overrides: &[(&str, &SceneDocument)],
) -> Result<NavMeshAsset, ImportError> {
    if bytes.len() > MAX_NAV_RECIPE_SOURCE_BYTES {
        return Err(ImportError::SourceTooLarge {
            actual: bytes.len(),
            limit: MAX_NAV_RECIPE_SOURCE_BYTES,
        });
    }
    let recipe: Recipe = ron::de::from_bytes(bytes).map_err(ImportError::adapter)?;
    if recipe.scenes.len() > MAX_RECIPE_SCENES {
        return Err(ImportError::adapter(format!(
            "navigation recipe lists {} scenes, exceeding the limit of {MAX_RECIPE_SCENES}",
            recipe.scenes.len()
        )));
    }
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
            let expanded =
                expand_prefabs_for_editor(&scene, schemas, |id| read_prefab(context, id))
                    .map_err(ImportError::adapter)?;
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
    geometry.bake(recipe.settings).map_err(ImportError::adapter)
}

fn validate_scene_path(path: &str) -> Result<(), ImportError> {
    VfsAssetPath::new(path)
        .and_then(|_| AssetPath::new(path).map_err(io::Error::other))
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
    #[serde(default)]
    settings: NavBakeSettings,
    #[serde(default)]
    scenes: Vec<String>,
    #[serde(default)]
    geometry: Vec<Source>,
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
