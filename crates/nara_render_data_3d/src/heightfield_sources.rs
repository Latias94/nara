//! Stable heightfield product references and authored terrain/foliage settings.
use nara_asset::{AssetProductRef, AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, PackedU32, Schema, SchemaValue};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Transform;

/// One material in a terrain palette.
///
/// PNGs imported by `nara.image` use `compression: Rgba8` by default. Set `srgb: false`
/// for data maps and `normal_map: true` for normal-map mip filtering. Cooked container
/// compression can stay on `Auto`. Missing images and products with a different pixel format
/// or color space use the layer tint, heightfield normal, or scalar roughness and full ambient
/// visibility for their respective slots. Rust scenes can also supply runtime handles or inline
/// images. Serialized scenes use product references.
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct TerrainLayer3d {
    pub base_color: Color,
    pub roughness: f32,
    pub metallic: f32,
    /// Texture or procedural detail repeats per terrain-local unit.
    #[schema(default = 1.0)]
    pub uv_scale: f32,
    /// Optional sRGB RGBA8 image. Its RGB multiplies `base_color`.
    #[schema(default)]
    pub albedo_texture: Option<AssetSlot<ImageAsset>>,
    /// Optional linear RGBA8 image with tangent-space normals in RGB.
    #[schema(default)]
    pub normal_texture: Option<AssetSlot<ImageAsset>>,
    /// Optional linear RGBA8 image. R is ambient occlusion, G multiplies roughness, and B is
    /// blend height.
    #[schema(default)]
    pub ao_roughness_height_texture: Option<AssetSlot<ImageAsset>>,
    /// Exponent shaping the triplanar projection weights.
    #[schema(default = 4.0)]
    pub triplanar_blend_sharpness: f32,
    /// Center of the blend from XZ to triplanar, measured as `1 - normal.y` in terrain space.
    #[schema(default = 0.35)]
    pub triplanar_slope_threshold: f32,
    /// Maximum triplanar projection contribution on cliffs.
    #[schema(default = 1.0)]
    pub triplanar_cliff_weight: f32,
    /// Adds to the blend height before height contrast is applied.
    #[schema(default)]
    pub height_blend_bias: f32,
    #[schema(default = 1.0)]
    pub snow_receptivity: f32,
    #[schema(default = 1.0)]
    pub wetness_receptivity: f32,
    #[schema(default = 1.0)]
    pub litter_receptivity: f32,
}

impl Default for TerrainLayer3d {
    fn default() -> Self {
        Self {
            base_color: Color::rgb(0.21, 0.33, 0.13),
            roughness: 0.85,
            metallic: 0.0,
            uv_scale: 1.0,
            albedo_texture: None,
            normal_texture: None,
            ao_roughness_height_texture: None,
            triplanar_blend_sharpness: 4.0,
            triplanar_slope_threshold: 0.35,
            triplanar_cliff_weight: 1.0,
            height_blend_bias: 0.0,
            snow_receptivity: 1.0,
            wetness_receptivity: 1.0,
            litter_receptivity: 1.0,
        }
    }
}

/// One indexed splat sample. Byte weights are relative and normalized when sampled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerrainSplatTexel3d {
    pub indices: [u8; 4],
    pub weights: [u8; 4],
}

/// An independent, row-major grid covering the entire terrain footprint. Each sample stores
/// two words containing four palette indices and four weights, low byte first.
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct TerrainMaterialSplat3d {
    pub columns: u32,
    pub rows: u32,
    pub texels: PackedU32,
}

impl TerrainMaterialSplat3d {
    /// Maximum texel count within the packed grid's 65,536-word budget.
    pub const MAX_TEXELS: u32 = 32_768;

    /// Packs exactly `columns * rows` samples. The grid must be nonempty and fit the texel budget.
    pub fn try_new(
        columns: u32,
        rows: u32,
        samples: impl IntoIterator<Item = TerrainSplatTexel3d>,
    ) -> Result<Self, ComponentCodecError> {
        let count = Self::texel_count(columns, rows).ok_or_else(|| {
            ComponentCodecError::invalid_field("splat", "a grid with 1 through 32,768 texels")
        })?;
        let mut samples = samples.into_iter();
        let mut words = Vec::with_capacity(count * 2);
        words.extend(samples.by_ref().take(count).flat_map(|sample| {
            [
                u32::from_le_bytes(sample.indices),
                u32::from_le_bytes(sample.weights),
            ]
        }));
        if words.len() != count * 2 || samples.next().is_some() {
            return Err(ComponentCodecError::invalid_field(
                "splat",
                "exactly columns * rows samples",
            ));
        }
        Ok(Self {
            columns,
            rows,
            texels: PackedU32(words),
        })
    }

    fn texel_count(columns: u32, rows: u32) -> Option<usize> {
        columns
            .checked_mul(rows)
            .filter(|count| (1..=Self::MAX_TEXELS).contains(count))
            .map(|count| count as usize)
    }

    pub fn has_valid_dimensions(&self) -> bool {
        Self::texel_count(self.columns, self.rows)
            .is_some_and(|count| count * 2 == self.texels.0.len())
    }

    /// Checks the packed grid against the number of layers that will be sampled.
    pub fn validate(&self, layer_count: usize) -> Result<(), ComponentCodecError> {
        if !self.has_valid_dimensions()
            || self
                .texels
                .0
                .as_chunks::<2>()
                .0
                .iter()
                .any(|[indices, weights]| {
                    indices
                        .to_le_bytes()
                        .into_iter()
                        .zip(weights.to_le_bytes())
                        .any(|(index, weight)| weight != 0 && usize::from(index) >= layer_count)
                })
        {
            return Err(ComponentCodecError::invalid_field(
                "splat",
                "a complete grid with palette indices in range",
            ));
        }
        Ok(())
    }
}

/// A reusable indexed terrain material palette. Apply it to the terrain's settings with
/// [`TerrainSettings3d::with_material_set`].
#[derive(Clone, Debug, PartialEq, Schema)]
#[schema(id = "nara.TerrainMaterialSet3d", version = 1, default, validate = Self::validate)]
pub struct TerrainMaterialSet3d {
    pub layers: Vec<TerrainLayer3d>,
    /// Zero uses normalized splat weights. Higher values favor raised material features.
    pub height_blend_sharpness: f32,
    #[schema(default)]
    pub splat: Option<TerrainMaterialSplat3d>,
}

impl Default for TerrainMaterialSet3d {
    fn default() -> Self {
        Self {
            layers: vec![TerrainLayer3d::default(); 4],
            height_blend_sharpness: 0.0,
            splat: None,
        }
    }
}

impl TerrainMaterialSet3d {
    pub const MAX_LAYERS: usize = 16;

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_materials(
            self.layers.len(),
            self.height_blend_sharpness,
            self.splat.as_ref(),
        )
    }
}

fn validate_materials(
    layers: usize,
    sharpness: f32,
    splat: Option<&TerrainMaterialSplat3d>,
) -> Result<(), ComponentCodecError> {
    if !(1..=TerrainMaterialSet3d::MAX_LAYERS).contains(&layers) {
        return Err(ComponentCodecError::invalid_field(
            "layers",
            "one through 16 layers",
        ));
    }
    if !(0.0..=32.0).contains(&sharpness) {
        return Err(ComponentCodecError::invalid_field(
            "height_blend_sharpness",
            "0 through 32",
        ));
    }
    if let Some(splat) = splat {
        splat.validate(layers)?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Component, Schema, Default)]
#[schema(
    id = "nara.Terrain3dSource",
    version = 1,
    group = "World",
    default,
    authoring_initial,
    validate = Self::validate
)]
#[require(Transform)]
pub struct Terrain3dSource {
    pub heightfield: Option<AssetProductRef>,
    #[schema(default)]
    pub settings: TerrainSettings3d,
}

#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct TerrainSettings3d {
    /// One to 16 layers. The first four map to the heightfield's RGBA splat channels.
    pub layers: Vec<TerrainLayer3d>,
    #[schema(default)]
    pub height_blend_sharpness: f32,
    /// When present, this grid supplies the blend weights across the entire palette.
    #[schema(default)]
    pub material_splat: Option<TerrainMaterialSplat3d>,
    pub slope_layer: Option<u8>,
    /// Start of the cliff blend, measured as `1 - dot(normal, terrain_up)`.
    pub slope_start: f32,
    pub slope_end: f32,
    /// Clamped to 1 through 6. The center grid is the first level.
    pub lod_rings: u32,
    /// Quads per ring edge, rounded up to a multiple of four in 16 through 128.
    pub ring_grid_resolution: u32,
    /// Depth of each rim's vertical skirt in local units.
    pub skirt_depth: f32,
    pub render_layers: RenderLayers,
}

impl Terrain3dSource {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        self.settings.validate()
    }
}

impl TerrainSettings3d {
    #[must_use]
    pub fn with_material_set(mut self, set: TerrainMaterialSet3d) -> Self {
        self.layers = set.layers;
        self.height_blend_sharpness = set.height_blend_sharpness;
        self.material_splat = set.splat;
        self
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_materials(
            self.layers.len(),
            self.height_blend_sharpness,
            self.material_splat.as_ref(),
        )?;
        if self
            .slope_layer
            .is_some_and(|layer| usize::from(layer) >= self.layers.len())
        {
            return Err(ComponentCodecError::invalid_field(
                "slope_layer",
                "a palette index in range",
            ));
        }
        Ok(())
    }
}

impl Default for TerrainSettings3d {
    fn default() -> Self {
        Self {
            layers: vec![TerrainLayer3d::default(); 4],
            height_blend_sharpness: 0.0,
            material_splat: None,
            slope_layer: None,
            slope_start: 0.15,
            slope_end: 0.45,
            lod_rings: 4,
            ring_grid_resolution: 32,
            skirt_depth: 1.0,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Component, Schema, Default)]
#[schema(
    id = "nara.FoliageField3dSource",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct FoliageField3dSource {
    pub heightfield: Option<AssetProductRef>,
    #[schema(default)]
    pub settings: FoliageSettings3d,
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct FoliageSettings3d {
    /// Requested visible blades per view. Zero disables this field. The renderer limits
    /// the 48-byte instances by storage binding, buffer size and the cull grid's scan
    /// capacity. `with_quality_tier` applies the WebGPU Core baseline. Device limits
    /// can only reduce that tier-adjusted budget further.
    pub max_blades: u32,
    pub view_distance: f32,
    #[schema(default = true)]
    pub cast_shadows: bool,
    /// Last directional shadow cascade to populate, counting from zero.
    #[schema(default = 0)]
    pub shadow_max_cascade: u32,
    /// Defaults to 24 meters, capped by the field's view distance.
    #[schema(default)]
    pub shadow_distance: Option<f32>,
    /// Nonpositive scales omit the field from planar reflections.
    #[schema(default = 0.45)]
    pub reflection_distance_scale: f32,
    pub lod_distance: f32,
    pub spacing: f32,
    pub blade_width: f32,
    pub blade_height_min: f32,
    pub blade_height_max: f32,
    /// Minimum world-space Y of a blade's root.
    pub min_elevation: f32,
    /// Minimum cosine between the sampled normal and world up.
    pub max_slope_cos: f32,
    /// Optional normalized heightfield weight channel in `0..=3`.
    pub splat_channel: Option<u8>,
    pub splat_threshold: f32,
    pub root_color: Color,
    pub tip_color: Color,
    pub dry_tip_color: Color,
    pub subsurface_color: Color,
    /// Use the global wind velocity field. Set to `false` to author a local breeze.
    pub use_world_wind: bool,
    /// Local breeze direction when `use_world_wind` is `false`.
    pub wind_direction: Vec2,
    /// Relative blade bend under either wind source. Zero disables wind displacement.
    pub wind_strength: f32,
    /// Local breeze angular speed and spatial frequency.
    pub wind_speed: f32,
    pub wind_gust_scale: f32,
    pub seed: u32,
    pub enabled: bool,
    /// Renders stylized HD-2D pixel-card tufts with stepped lighting and quantized breeze sway.
    #[schema(default)]
    pub pixel_card_mode: bool,
    /// Quantizes direct sunlight wrap shading into discrete bands (`0` = smooth).
    #[schema(default)]
    pub lighting_bands: u32,
    /// Steps wind phase/displacement at discrete intervals (`0.0` = continuous).
    #[schema(default)]
    pub sway_quantize_steps: f32,
}

impl Default for FoliageSettings3d {
    fn default() -> Self {
        Self {
            max_blades: 262_144,
            view_distance: 85.0,
            cast_shadows: true,
            shadow_max_cascade: 0,
            shadow_distance: None,
            reflection_distance_scale: 0.45,
            lod_distance: 35.0,
            spacing: 0.30,
            blade_width: 0.07,
            blade_height_min: 0.38,
            blade_height_max: 0.85,
            min_elevation: 0.35,
            max_slope_cos: 0.78,
            splat_channel: None,
            splat_threshold: 0.25,
            root_color: Color::rgb(0.037, 0.105, 0.022),
            tip_color: Color::rgb(0.15, 0.38, 0.062),
            dry_tip_color: Color::rgb(0.47, 0.40, 0.115),
            subsurface_color: Color::rgb(0.34, 0.45, 0.085),
            use_world_wind: true,
            wind_direction: Vec2::new(0.85, 0.52).normalize(),
            wind_strength: 0.30,
            wind_speed: 1.8,
            wind_gust_scale: 0.42,
            seed: 0,
            enabled: true,
            pixel_card_mode: false,
            lighting_bands: 0,
            sway_quantize_steps: 0.0,
        }
    }
}

impl FoliageSettings3d {
    /// Returns an HD-2D pixel-card grass preset with quantized breeze and stepped wrap lighting.
    #[must_use]
    pub fn pixel_card_preset() -> Self {
        Self {
            spacing: 0.36,
            blade_width: 0.18,
            blade_height_min: 0.32,
            blade_height_max: 0.58,
            wind_strength: 0.22,
            wind_speed: 1.4,
            pixel_card_mode: true,
            lighting_bands: 3,
            sway_quantize_steps: 6.0,
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[test]
fn foliage_settings_decode_scenes_without_shadow_or_reflection_controls() {
    use nara_reflect::ComponentValue;
    let mut source = FoliageField3dSource::default();
    source.settings.seed = 42;
    let ComponentValue::Map(mut fields) = source.encode_component().unwrap() else {
        panic!("expected a foliage record")
    };
    let Some(ComponentValue::Map(settings)) = fields.get_mut("settings") else {
        panic!("expected nested foliage settings")
    };
    for name in [
        "cast_shadows",
        "shadow_max_cascade",
        "shadow_distance",
        "reflection_distance_scale",
    ] {
        assert!(settings.remove(name).is_some());
    }
    let decoded =
        FoliageField3dSource::decode_component((&ComponentValue::Map(fields)).into()).unwrap();
    assert_eq!(decoded, source);
}
