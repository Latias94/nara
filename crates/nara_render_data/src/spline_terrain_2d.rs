use nara_asset::AssetProductRef;
use nara_core::{Color, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum TerrainCornerMode2d {
    #[default]
    #[schema(discriminant = 0)]
    Sharp,
    #[schema(discriminant = 1)]
    Bevel,
    #[schema(discriminant = 2)]
    Smooth,
}
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct TerrainEdgeRange2d {
    pub min_angle_deg: f32,
    pub max_angle_deg: f32,
    pub thickness: f32,
    pub offset: f32,
    pub uv_scale: f32,
    pub sprite_region: Option<Vec4>,
    pub priority: i32,
}
#[derive(Debug, Clone, PartialEq, SchemaValue)]
pub struct TerrainProfile2d {
    pub fill_tint: Color,
    pub fill_image: Option<AssetProductRef>,
    pub edge_image: Option<AssetProductRef>,
    pub fill_uv_scale: Vec2,
    pub edges: Vec<TerrainEdgeRange2d>,
    pub corner_mode: TerrainCornerMode2d,
}
impl Default for TerrainProfile2d {
    fn default() -> Self {
        Self {
            fill_tint: Color::WHITE,
            fill_image: None,
            edge_image: None,
            fill_uv_scale: Vec2::ONE,
            edges: Vec::new(),
            corner_mode: TerrainCornerMode2d::default(),
        }
    }
}
/// Uses the Spline2d on the same entity for the terrain contour.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SplineTerrain2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct SplineTerrain2d {
    pub profile: TerrainProfile2d,
    pub curve_tolerance: f32,
    pub feather_width: f32,
    pub generate_collider: bool,
    pub generate_occluder: bool,
    pub occluder_max_vertices: u16,
    pub layer: i32,
    pub z_order: f32,
}
impl Default for SplineTerrain2d {
    fn default() -> Self {
        Self {
            profile: TerrainProfile2d::default(),
            curve_tolerance: 0.25,
            feather_width: 1.,
            generate_collider: false,
            generate_occluder: false,
            occluder_max_vertices: 64,
            layer: 0,
            z_order: 0.,
        }
    }
}

impl nara_scene::components::SceneAssetLinks for SplineTerrain2d {
    fn visit_asset_links(&self, visit: &mut nara_scene::components::SceneAssetLinkVisitor<'_>) {
        for (field, image) in [
            ("profile.fill_image", self.profile.fill_image),
            ("profile.edge_image", self.profile.edge_image),
        ] {
            if let Some(product) = image {
                visit(field, product, nara_asset::NpakEntryKind::Image);
            }
        }
    }
}
