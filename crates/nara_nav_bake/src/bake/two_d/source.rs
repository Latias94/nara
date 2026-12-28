use std::collections::BTreeMap;

use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    NAV_MESH_2D_EXTENSIONS, NAV_MESH_2D_IMPORTER, NpakEntryKind,
};
use nara_core::Vec2;
use nara_nav::{NavAreaId, OffMeshLink2d};
use serde::Deserialize;

use super::{NavAreaPolygon2d, NavBake2dInput, NavBake2dSettings, bake_nav_mesh_2d};
use crate::bake::recipe::{
    MAX_NAV_RECIPE_SOURCE_BYTES, OffMeshLinkSource, decode_area_costs, parse_recipe,
    recipe_version, validate_version,
};

/// Registers the `.nav2d.ron` recipe importer for Cook or project-asset loading.
pub fn register_nav_2d_importer(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(NavImporter2d)
}

struct NavImporter2d;

impl AssetImporter for NavImporter2d {
    fn id(&self) -> &str {
        NAV_MESH_2D_IMPORTER
    }

    fn version(&self) -> &str {
        "nara.nav-mesh-2d.hodxbn.v1"
    }

    fn extensions(&self) -> &[&str] {
        NAV_MESH_2D_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        MAX_NAV_RECIPE_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let recipe: Recipe2d = parse_recipe(bytes)?;
        validate_version(recipe.version)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::NavMesh2d,
            recipe.bake()?,
            Vec::new(),
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe2d {
    #[serde(default = "recipe_version")]
    version: u16,
    #[serde(default)]
    area_costs: BTreeMap<u8, f32>,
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
    fn bake(self) -> Result<Vec<u8>, ImportError> {
        let polygon = |points: Vec<[f32; 2]>| points.into_iter().map(Vec2::from_array).collect();
        let input = NavBake2dInput {
            grid: None,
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
            area_costs: decode_area_costs(self.area_costs)?,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_recipe_cooks_xy_geometry_with_annotations() {
        let meta = nara_asset::AssetMeta::from_ron(
            r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000043", importer: "nara.nav-mesh-2d", settings: ())"#,
        ).unwrap();
        let context = ImportContext::new(&meta, "test");
        let mut registry = ImporterRegistry::default();
        register_nav_2d_importer(&mut registry).unwrap();
        assert_eq!(
            registry.get(NAV_MESH_2D_IMPORTER).unwrap().version(),
            "nara.nav-mesh-2d.hodxbn.v1"
        );
        let recipe = br#"(
            version: 1,
            area_costs: {3: 2.0},
            walkable: [[(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
            holes: [[(3.0, 3.0), (5.0, 3.0), (5.0, 5.0), (3.0, 5.0)]],
            regions: [(vertices: [(0.0, 0.0), (2.0, 0.0), (2.0, 8.0), (0.0, 8.0)], area: 3)],
            off_mesh_links: [(start: (2.0, 4.0), end: (6.0, 4.0), area: 3, tag: 7)],
            settings: (agent_radius: 0.25),
        )"#;
        let bundle = registry.import(recipe, &context).unwrap();
        let product = bundle.primary();
        assert_eq!(product.kind, NpakEntryKind::NavMesh2d);
        let mesh = nara_nav::NavMesh2dAsset::from_cooked(&product.bytes).unwrap();
        assert_eq!(mesh.area_cost(NavAreaId(3)), Some(2.0));
        assert!(mesh.triangle_areas().contains(&NavAreaId(3)));
        assert_eq!(mesh.off_mesh_links().next().unwrap().tag, 7);
        assert_eq!(registry.import(recipe, &context).unwrap(), bundle);
    }
}
