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
            &self.layers,
            self.height_blend_sharpness,
            self.splat.as_ref(),
        )
    }
}

fn validate_materials(
    layers: &[TerrainLayer3d],
    sharpness: f32,
    splat: Option<&TerrainMaterialSplat3d>,
) -> Result<(), ComponentCodecError> {
    if !(1..=TerrainMaterialSet3d::MAX_LAYERS).contains(&layers.len()) {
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
    for layer in layers {
        use crate::validation::{color, positive, require, unit};
        color("layers.base_color", layer.base_color)?;
        positive("layers.uv_scale", layer.uv_scale)?;
        positive(
            "layers.triplanar_blend_sharpness",
            layer.triplanar_blend_sharpness,
        )?;
        require(
            "layers.height_blend_bias",
            layer.height_blend_bias.is_finite(),
            "a finite bias",
        )?;
        for (name, value) in [
            ("layers.roughness", layer.roughness),
            ("layers.metallic", layer.metallic),
            (
                "layers.triplanar_slope_threshold",
                layer.triplanar_slope_threshold,
            ),
            (
                "layers.triplanar_cliff_weight",
                layer.triplanar_cliff_weight,
            ),
            ("layers.snow_receptivity", layer.snow_receptivity),
            ("layers.wetness_receptivity", layer.wetness_receptivity),
            ("layers.litter_receptivity", layer.litter_receptivity),
        ] {
            unit(name, value)?;
        }
    }
    if let Some(splat) = splat {
        splat.validate(layers.len())?;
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

/// Absolute XZ footprint with inclusive minima and exclusive maxima.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct WorldRectXz3d {
    pub min_x: f64,
    pub min_z: f64,
    pub max_x: f64,
    pub max_z: f64,
}

impl WorldRectXz3d {
    pub fn is_valid(self) -> bool {
        [self.min_x, self.min_z, self.max_x, self.max_z]
            .into_iter()
            .all(f64::is_finite)
            && self.min_x < self.max_x
            && self.min_z < self.max_z
    }

    pub fn contains(self, [x, z]: [f64; 2]) -> bool {
        (self.min_x..self.max_x).contains(&x) && (self.min_z..self.max_z).contains(&z)
    }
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
    /// Steep projection blend in 1 - normal.y. Equal endpoints at one disable it.
    #[schema(default = 1.0)]
    pub steep_triplanar_start: f32,
    #[schema(default = 1.0)]
    pub steep_triplanar_end: f32,
    /// Repeats per metre.
    #[schema(default = 0.01)]
    pub macro_uv_scale: f32,
    #[schema(default)]
    pub macro_blend_strength: f32,
    /// Zero disables distant heightfield shadow tracing.
    #[schema(default)]
    pub far_shadow_steps: u32,
    #[schema(default = 500.0)]
    pub far_shadow_max_distance: f32,
    #[schema(default = true)]
    pub cast_shadows: bool,
    /// Visual only. Exclude from collision, navigation, scatter and surface accumulation.
    #[schema(default)]
    pub is_vista: bool,
    /// Omit this area of a vista where the foreground terrain is drawn.
    #[schema(default)]
    pub vista_cutout_rect: Option<WorldRectXz3d>,
    /// Additional half-open absolute footprints. The single rectangle counts toward the limit.
    #[schema(default)]
    pub vista_cutout_rects: Vec<WorldRectXz3d>,
    /// Row-major cell bits, least significant first. Empty means solid terrain.
    #[schema(default)]
    pub holes: Vec<u8>,
    pub render_layers: RenderLayers,
}

impl Terrain3dSource {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        self.settings.validate()
    }
}

impl TerrainSettings3d {
    pub const MAX_CUTOUTS: usize = 16;

    pub fn cutouts(&self) -> impl Iterator<Item = WorldRectXz3d> + '_ {
        self.vista_cutout_rect
            .into_iter()
            .chain(self.vista_cutout_rects.iter().copied())
    }

    pub fn needs_coverage(&self) -> bool {
        !self.holes.is_empty() || self.cutouts().next().is_some()
    }

    /// Canonical row-major cell bits. Invalid lengths and empty masks mean solid ground.
    #[must_use]
    pub fn canonical_holes(
        &self,
        rows: usize,
        columns: usize,
    ) -> Option<std::borrow::Cow<'_, [u8]>> {
        if !self.valid_holes(rows, columns) {
            return None;
        }
        let mask = self.holes.as_slice();
        let (&last, prefix) = mask.split_last()?;
        let tail = ((rows - 1) * (columns - 1)) % 8;
        let clean = if tail == 0 {
            last
        } else {
            last & ((1u8 << tail) - 1)
        };
        if clean == 0 && prefix.iter().all(|&b| b == 0) {
            return None;
        }
        let mut bytes = std::borrow::Cow::Borrowed(mask);
        if clean != last {
            bytes.to_mut()[prefix.len()] = clean;
        }
        Some(bytes)
    }

    pub fn valid_holes(&self, rows: usize, columns: usize) -> bool {
        self.holes.is_empty()
            || (rows > 1
                && columns > 1
                && (rows - 1)
                    .checked_mul(columns - 1)
                    .is_some_and(|n| n.div_ceil(8) == self.holes.len()))
    }

    #[must_use]
    pub fn with_material_set(mut self, set: TerrainMaterialSet3d) -> Self {
        self.layers = set.layers;
        self.height_blend_sharpness = set.height_blend_sharpness;
        self.material_splat = set.splat;
        self
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_materials(
            &self.layers,
            self.height_blend_sharpness,
            self.material_splat.as_ref(),
        )?;
        crate::validation::unit("steep_triplanar_start", self.steep_triplanar_start)?;
        crate::validation::unit("steep_triplanar_end", self.steep_triplanar_end)?;
        crate::validation::require(
            "steep_triplanar_end",
            self.steep_triplanar_start <= self.steep_triplanar_end,
            "a slope at or above steep_triplanar_start",
        )?;
        crate::validation::positive("macro_uv_scale", self.macro_uv_scale)?;
        crate::validation::unit("macro_blend_strength", self.macro_blend_strength)?;
        crate::validation::nonnegative_field(
            "far_shadow_max_distance",
            self.far_shadow_max_distance,
        )?;
        crate::validation::require(
            "vista_cutout_rect",
            self.cutouts().count() <= Self::MAX_CUTOUTS
                && self.cutouts().all(WorldRectXz3d::is_valid),
            "up to 16 finite nonempty rectangles",
        )?;
        crate::validation::unit("slope_start", self.slope_start)?;
        crate::validation::unit("slope_end", self.slope_end)?;
        crate::validation::require(
            "slope_end",
            self.slope_start <= self.slope_end,
            "a slope at or above slope_start",
        )?;
        crate::validation::nonnegative_field("skirt_depth", self.skirt_depth)?;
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
            steep_triplanar_start: 1.0,
            steep_triplanar_end: 1.0,
            macro_uv_scale: 0.01,
            macro_blend_strength: 0.0,
            far_shadow_steps: 0,
            far_shadow_max_distance: 500.0,
            cast_shadows: true,
            is_vista: false,
            vista_cutout_rect: None,
            vista_cutout_rects: Vec::new(),
            holes: Vec::new(),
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
    authoring_initial, validate = Self::validate
)]
#[require(Transform)]
pub struct FoliageField3dSource {
    pub heightfield: Option<AssetProductRef>,
    #[schema(default)]
    pub settings: FoliageSettings3d,
}

impl FoliageField3dSource {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        crate::validation::require(
            "settings.splat_channel",
            self.settings
                .splat_channel
                .is_none_or(|channel| channel <= 3),
            "an RGBA channel in 0..=3",
        )
    }
}

/// Procedural ground-cover species selected per blade in a [`FoliageField3dSource`] field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, SchemaValue)]
pub enum FoliageSpeciesKind3d {
    #[default]
    #[schema(discriminant = 0)]
    Grass,
    #[schema(discriminant = 1)]
    Wildflower,
    #[schema(discriminant = 2)]
    Clover,
    #[schema(discriminant = 3)]
    Fern,
    #[schema(discriminant = 4)]
    Reed,
}

/// Per-species distribution weight and morphological overrides in [`FoliageSpeciesMix3d`].
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct FoliageSpeciesWeight3d {
    #[schema(default)]
    pub kind: FoliageSpeciesKind3d,
    /// Relative probability weight (`0.0` disables this slot).
    #[schema(default)]
    pub weight: f32,
    #[schema(default = 1.0)]
    pub height_scale: f32,
    #[schema(default = 1.0)]
    pub width_scale: f32,
    /// Petal, blossom, seed-head, or frond accent tint in linear RGB.
    #[schema(default = Color::WHITE)]
    pub accent_color: Color,
}

impl Default for FoliageSpeciesWeight3d {
    fn default() -> Self {
        Self {
            kind: FoliageSpeciesKind3d::Grass,
            weight: 0.0,
            height_scale: 1.0,
            width_scale: 1.0,
            accent_color: Color::WHITE,
        }
    }
}

/// Five-slot procedural ground-cover mix keeping [`FoliageSettings3d`] `Copy` and inspector-friendly.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct FoliageSpeciesMix3d {
    #[schema(default = FoliageSpeciesMix3d::default_grass())]
    pub grass: FoliageSpeciesWeight3d,
    #[schema(default = FoliageSpeciesMix3d::default_wildflower())]
    pub wildflower: FoliageSpeciesWeight3d,
    #[schema(default = FoliageSpeciesMix3d::default_clover())]
    pub clover: FoliageSpeciesWeight3d,
    #[schema(default = FoliageSpeciesMix3d::default_fern())]
    pub fern: FoliageSpeciesWeight3d,
    #[schema(default = FoliageSpeciesMix3d::default_reed())]
    pub reed: FoliageSpeciesWeight3d,
}

impl FoliageSpeciesMix3d {
    #[must_use]
    pub const fn default_grass() -> FoliageSpeciesWeight3d {
        FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Grass,
            weight: 1.0,
            height_scale: 1.0,
            width_scale: 1.0,
            accent_color: Color::WHITE,
        }
    }

    #[must_use]
    pub const fn default_wildflower() -> FoliageSpeciesWeight3d {
        FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Wildflower,
            weight: 0.0,
            height_scale: 0.9,
            width_scale: 1.4,
            accent_color: Color::rgb(0.95, 0.85, 0.35),
        }
    }

    #[must_use]
    pub const fn default_clover() -> FoliageSpeciesWeight3d {
        FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Clover,
            weight: 0.0,
            height_scale: 0.45,
            width_scale: 1.8,
            accent_color: Color::rgb(0.18, 0.44, 0.14),
        }
    }

    #[must_use]
    pub const fn default_fern() -> FoliageSpeciesWeight3d {
        FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Fern,
            weight: 0.0,
            height_scale: 1.15,
            width_scale: 2.1,
            accent_color: Color::rgb(0.12, 0.36, 0.10),
        }
    }

    #[must_use]
    pub const fn default_reed() -> FoliageSpeciesWeight3d {
        FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Reed,
            weight: 0.0,
            height_scale: 1.65,
            width_scale: 0.85,
            accent_color: Color::rgb(0.55, 0.42, 0.22),
        }
    }

    /// Returns all five slots in canonical order `[Grass, Wildflower, Clover, Fern, Reed]`.
    #[must_use]
    pub const fn as_array(&self) -> [FoliageSpeciesWeight3d; 5] {
        [
            self.grass,
            self.wildflower,
            self.clover,
            self.fern,
            self.reed,
        ]
    }
}

impl Default for FoliageSpeciesMix3d {
    fn default() -> Self {
        Self {
            grass: Self::default_grass(),
            wildflower: Self::default_wildflower(),
            clover: Self::default_clover(),
            fern: Self::default_fern(),
            reed: Self::default_reed(),
        }
    }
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
    /// Voronoi macro-clump world cell size in meters (`0.0` disables clumping).
    #[schema(default = 1.8)]
    pub clump_scale: f32,
    /// Modulation strength of Voronoi clump height and tint variation (`0.0..=1.0`).
    #[schema(default = 0.45)]
    pub clump_strength: f32,
    /// Coherence of blade lean direction within each Voronoi clump (`0.0..=1.0`).
    #[schema(default = 0.55)]
    pub clump_lean_coherence: f32,
    /// Blends blade root albedo toward the underlying terrain surface color (`0.0..=1.0`).
    #[schema(default = 0.55)]
    pub terrain_root_blend: f32,
    /// Weight blending terrain normal into the blade root normal (`0.0..=1.0`).
    #[schema(default = 0.36)]
    pub terrain_normal_blend: f32,
    /// Enables the camera-following persistent GPU grass trampling trail map.
    #[schema(default)]
    pub trail_enabled: bool,
    /// World-space side length covered by the persistent grass trail ring buffer in meters.
    #[schema(default = 48.0)]
    pub trail_extent_m: f32,
    /// Seconds for a trampled grass trail to recover to 5% residual crush (`exp(-2.995732 * dt / s)`).
    #[schema(default = 4.5)]
    pub trail_recovery_seconds: f32,
    /// Five-slot procedural ground-cover species mix (`Grass`, `Wildflower`, `Clover`, `Fern`, `Reed`).
    #[schema(default)]
    pub species_mix: FoliageSpeciesMix3d,
    /// Cubic Bézier blade arch curvature (`0.0` = quadratic, `1.0` = lush sweeping arch).
    #[schema(default = 0.45)]
    pub blade_arch: f32,
    /// Edge-on view-space blade tilt strength (`0.0..=1.0`, disabled in shadow passes).
    #[schema(default = 0.45)]
    pub view_tilt: f32,
    /// Distance-thinned blade width compensation (`0.0..=1.0`, up to `2.25x` in far field).
    #[schema(default = 0.85)]
    pub width_compensation: f32,
    /// Phase-locked macro wind-wave upper-tip warmth and sheen strength (`0.0..=1.0`).
    #[schema(default = 0.40)]
    pub wind_wave_sheen: f32,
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
            blade_width: 0.085,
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
            clump_scale: 1.8,
            clump_strength: 0.45,
            clump_lean_coherence: 0.55,
            terrain_root_blend: 0.55,
            terrain_normal_blend: 0.36,
            trail_enabled: false,
            trail_extent_m: 48.0,
            trail_recovery_seconds: 4.5,
            species_mix: FoliageSpeciesMix3d::default(),
            blade_arch: 0.45,
            view_tilt: 0.45,
            width_compensation: 0.85,
            wind_wave_sheen: 0.40,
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
            clump_scale: 0.0,
            clump_strength: 0.0,
            terrain_root_blend: 0.0,
            blade_arch: 0.0,
            view_tilt: 0.0,
            width_compensation: 0.0,
            wind_wave_sheen: 0.0,
            ..Self::default()
        }
    }

    /// Returns a sunlit mixed meadow preset with clustered wildflowers and clover.
    #[must_use]
    pub fn meadow_preset() -> Self {
        Self {
            spacing: 0.24,
            blade_width: 0.088,
            blade_height_min: 0.34,
            blade_height_max: 0.78,
            clump_scale: 1.8,
            clump_strength: 0.55,
            clump_lean_coherence: 0.62,
            terrain_root_blend: 0.60,
            terrain_normal_blend: 0.42,
            blade_arch: 0.55,
            view_tilt: 0.50,
            width_compensation: 0.88,
            wind_wave_sheen: 0.52,
            species_mix: FoliageSpeciesMix3d {
                grass: FoliageSpeciesWeight3d {
                    weight: 0.74,
                    ..FoliageSpeciesMix3d::default_grass()
                },
                wildflower: FoliageSpeciesWeight3d {
                    weight: 0.14,
                    ..FoliageSpeciesMix3d::default_wildflower()
                },
                clover: FoliageSpeciesWeight3d {
                    weight: 0.12,
                    ..FoliageSpeciesMix3d::default_clover()
                },
                ..FoliageSpeciesMix3d::default()
            },
            ..Self::default()
        }
    }

    /// Returns a lush painterly Ghibli-style valley carpet preset (pure `Grass` for Early-Z).
    #[must_use]
    pub fn ghibli_meadow_preset() -> Self {
        Self {
            spacing: 0.20,
            blade_width: 0.072,
            blade_height_min: 0.28,
            blade_height_max: 0.62,
            root_color: Color::rgb(0.032, 0.088, 0.024),
            tip_color: Color::rgb(0.20, 0.44, 0.068),
            dry_tip_color: Color::rgb(0.46, 0.44, 0.11),
            subsurface_color: Color::rgb(0.26, 0.39, 0.065),
            clump_scale: 1.6,
            clump_strength: 0.62,
            clump_lean_coherence: 0.68,
            terrain_root_blend: 0.65,
            terrain_normal_blend: 0.46,
            blade_arch: 0.68,
            view_tilt: 0.55,
            width_compensation: 0.90,
            wind_wave_sheen: 0.78,
            species_mix: FoliageSpeciesMix3d::default(),
            ..Self::default()
        }
    }

    /// Returns a wind-swept golden steppe preset with tall arching dry blades.
    #[must_use]
    pub fn dry_steppe_preset() -> Self {
        Self {
            spacing: 0.28,
            blade_width: 0.068,
            blade_height_min: 0.32,
            blade_height_max: 0.88,
            root_color: Color::rgb(0.11, 0.095, 0.035),
            tip_color: Color::rgb(0.44, 0.37, 0.12),
            dry_tip_color: Color::rgb(0.62, 0.49, 0.18),
            subsurface_color: Color::rgb(0.48, 0.38, 0.11),
            wind_strength: 0.42,
            clump_scale: 2.4,
            clump_strength: 0.70,
            clump_lean_coherence: 0.75,
            terrain_root_blend: 0.62,
            terrain_normal_blend: 0.38,
            blade_arch: 0.72,
            view_tilt: 0.48,
            width_compensation: 0.85,
            wind_wave_sheen: 0.62,
            species_mix: FoliageSpeciesMix3d::default(),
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
        "clump_scale",
        "clump_strength",
        "clump_lean_coherence",
        "terrain_root_blend",
        "terrain_normal_blend",
        "trail_enabled",
        "trail_extent_m",
        "trail_recovery_seconds",
        "species_mix",
        "blade_arch",
        "view_tilt",
        "width_compensation",
        "wind_wave_sheen",
    ] {
        assert!(settings.remove(name).is_some());
    }
    let decoded =
        FoliageField3dSource::decode_component((&ComponentValue::Map(fields)).into()).unwrap();
    assert_eq!(decoded, source);
}
