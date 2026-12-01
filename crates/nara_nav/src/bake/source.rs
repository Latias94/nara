use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
};
use nara_core::{Affine3A, Quat, Vec3};
use nara_physics3d::{Collider3d, PhysicsPose3d};
use serde::Deserialize;

use super::{NavBakeGeometry, NavBakeSettings};

const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;

/// Registers the `.nav.ron` navigation recipe importer for Cook or project-asset loading.
pub fn register_nav_importers(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(NavImporter)
}

struct NavImporter;

impl AssetImporter for NavImporter {
    fn id(&self) -> &str {
        "nara.nav-mesh"
    }

    fn version(&self) -> &str {
        "nara.nav-mesh.nnav.v1.rerecast-1.0.0.bake-v2"
    }

    fn extensions(&self) -> &[&str] {
        &["nav.ron"]
    }

    fn uses_source_path(&self) -> bool {
        false
    }

    fn source_limit(&self) -> usize {
        MAX_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let recipe: Recipe = ron::de::from_bytes(bytes).map_err(ImportError::adapter)?;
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
        let asset = geometry
            .bake(recipe.settings)
            .map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::NavMesh,
            asset.encode_cooked(),
            Vec::new(),
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    #[serde(default)]
    settings: NavBakeSettings,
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
