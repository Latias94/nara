pub mod packing;

use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Color, EntityUuid, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCapability, ComponentCodecError, ComponentFieldId, ComponentFieldPath,
    ComponentFieldSchema, ComponentSchema, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueRef, ComponentValueShape, PackedF32, PackedU16, Schema, SchemaValue,
    validate_component_value,
};
use nara_scene::spatial::Transform;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const MAX_LIGHTMAP_LAYERS: usize = 256;
const MAX_HALF: f32 = nara_core::MAX_HALF_FLOAT;

/// Layout of each lightmap set in a v1 atlas. L0 is followed by the three signed
/// directional coefficients (X, Y, Z) when present, then the mixed-light visibility page.
/// Coefficients are pre-scaled by the real SH normalization and cosine kernel.
#[derive(Clone, Debug, Default, PartialEq, Eq, SchemaValue)]
pub struct LightmapPageLayout {
    pub directional: bool,
    /// Stable scene entity UUIDs in RGBA channel order. Unassigned channels are neutral.
    pub shadowmask_lights: Vec<EntityUuid>,
}

impl LightmapPageLayout {
    pub fn pages_per_set(&self) -> u32 {
        1 + 3 * u32::from(self.directional) + u32::from(!self.shadowmask_lights.is_empty())
    }

    fn validate(&self, pages: usize) -> Result<(), LightmapAtlasError> {
        validate_layer_count(pages)?;
        if self.shadowmask_lights.len() > 4
            || self
                .shadowmask_lights
                .iter()
                .enumerate()
                .any(|(i, uuid)| self.shadowmask_lights[..i].contains(uuid))
            || !pages.is_multiple_of(self.pages_per_set() as usize)
        {
            return Err(LightmapAtlasError::InvalidPageLayout);
        }
        Ok(())
    }

    fn channel_range(&self, page: usize) -> (f32, f32) {
        match page % self.pages_per_set() as usize {
            0 => (0.0, MAX_HALF),
            1..=3 if self.directional => (-MAX_HALF, MAX_HALF),
            _ => (0.0, 1.0),
        }
    }
}

/// Immutable baked diffuse irradiance pages. Clones share pixels and the GPU cache identity.
/// RGB stores linear irradiance divided by PI. Pages contain row-major linear RGBA16F texels.
#[derive(Clone, Component)]
pub struct LightmapAtlas3d {
    data: Arc<AtlasPixels>,
}

#[derive(SchemaValue)]
struct AtlasPixels {
    width: u32,
    height: u32,
    pages: Vec<PackedU16>,
    #[schema(default)]
    layout: LightmapPageLayout,
    #[schema(skip)]
    generation: u64,
}

impl Schema for LightmapAtlas3d {
    const COMPONENT_ID: &'static str = "nara.LightmapAtlas3d";

    fn type_schema() -> Result<ComponentSchema, ComponentCodecError> {
        let neutral = Self::default().data.encode()?;
        Ok(ComponentSchema::new(
            ComponentTypeId::new(Self::COMPONENT_ID),
            "LightmapAtlas3d",
            ComponentSchemaVersion::ONE,
        )
        .with_group("Lighting")
        .with_postcard_codec()
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("data"),
            "data",
            ComponentFieldPath::from_fields(["data"]),
            AtlasPixels::value_shape()?,
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::EntityRef,
        ])
        .with_default_value(neutral.clone())])
        .with_authoring_initial_value(ComponentValue::map([("data", neutral)]))
        .with_value_validator(|_, value| Self::validate_value(value)))
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        validate_component_value(&Self::type_schema()?, value)?;
        match value.get("data") {
            Some(data) => {
                Self::from_validated(AtlasPixels::decode(data, "data")?).map_err(atlas_codec_error)
            }
            None => Ok(Self::default()),
        }
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([("data", self.data.encode()?)]))
    }

    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
            let mut bytes = Vec::new();
            nara_reflect::__macro_support::write_postcard_field(&mut bytes, self.data.as_ref(), "data")?;
            Ok(bytes)
        }

        fn decode_postcard(mut bytes: &[u8]) -> Result<Self, ComponentCodecError> {
            let pixels = nara_reflect::__macro_support::read_postcard_field(&mut bytes, "data")?;
            nara_reflect::__macro_support::finish_postcard(bytes)?;
            Self::from_pixels(pixels).map_err(atlas_codec_error)
        }

        fn visit_postcard_references(&self, visit: &mut dyn FnMut(nara_reflect::PostcardReference)) -> Result<(), ComponentCodecError> {
            nara_reflect::__macro_support::visit_postcard_field_references(&self.data.layout, visit)
        }
    }
}

impl Default for LightmapAtlas3d {
    fn default() -> Self {
        // The reserved generation zero is shared by every default neutral page.
        Self {
            data: Arc::new(AtlasPixels {
                width: 1,
                height: 1,
                pages: vec![PackedU16(vec![0x3c00; 4])],
                layout: LightmapPageLayout::default(),
                generation: 0,
            }),
        }
    }
}

impl LightmapAtlas3d {
    fn validate_value(value: ComponentValueRef<'_>) -> Result<(), ComponentCodecError> {
        let Some(data) = value.get("data") else {
            return Ok(());
        };
        let width = u32::decode(data.field("width")?, "data.width")?;
        let height = u32::decode(data.field("height")?, "data.height")?;
        let pages = data.field("pages")?.as_list().ok_or_else(|| {
            ComponentCodecError::invalid_field("data.pages", "a list of RGBA16F pages")
        })?;
        let layout = data
            .get("layout")
            .map(|value| LightmapPageLayout::decode(value, "data.layout"))
            .transpose()?
            .unwrap_or_default();
        layout.validate(pages.len()).map_err(atlas_codec_error)?;
        let expected = channel_count(ImageExtent::new(width, height)).map_err(atlas_codec_error)?;
        for (layer, page) in pages.iter().enumerate() {
            let ComponentValue::PackedU16(channels) = page.as_value() else {
                return Err(ComponentCodecError::invalid_field(
                    format!("data.pages[{layer}]"),
                    "packed RGBA16F channels",
                ));
            };
            validate_page(layer, channels, expected, &layout).map_err(atlas_codec_error)?;
        }
        Ok(())
    }

    fn from_pixels(pixels: AtlasPixels) -> Result<Self, LightmapAtlasError> {
        pixels.layout.validate(pixels.pages.len())?;
        let expected = channel_count(ImageExtent::new(pixels.width, pixels.height))?;
        for (layer, page) in pixels.pages.iter().enumerate() {
            validate_page(layer, &page.0, expected, &pixels.layout)?;
        }
        Self::from_validated(pixels)
    }

    fn from_validated(mut pixels: AtlasPixels) -> Result<Self, LightmapAtlasError> {
        static GENERATION: AtomicU64 = AtomicU64::new(0);
        pixels.generation = GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| LightmapAtlasError::GenerationExhausted)?
            + 1;
        Ok(Self {
            data: Arc::new(pixels),
        })
    }

    /// Creates an atlas from 1 to 256 uncompressed RGBA8 images of identical extent.
    /// Pages can mix linear and sRGB encodings. RGB is decoded to linear before filtering.
    pub fn from_images(images: impl Into<Arc<[ImageAsset]>>) -> Result<Self, LightmapAtlasError> {
        let images = images.into();
        validate_layer_count(images.len())?;
        let extent = images[0].extent();
        let mut pages = Vec::with_capacity(images.len());
        for (layer, image) in images.iter().enumerate() {
            if image.extent() != extent {
                return Err(LightmapAtlasError::MismatchedExtent {
                    layer,
                    expected: extent,
                    actual: image.extent(),
                });
            }
            if image.format() != ImageFormat::Rgba8 {
                return Err(LightmapAtlasError::UnsupportedFormat {
                    layer,
                    format: image.format(),
                });
            }
            let Some(pixels) = image.try_resident_base_pixels() else {
                return Err(LightmapAtlasError::NonResidentImage { layer });
            };
            let rgb = &channel_table(image.color_space()).half;
            let linear = &channel_table(ImageColorSpace::Linear).half;
            pages.push(PackedU16(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, b, a]| {
                        [
                            rgb[r as usize],
                            rgb[g as usize],
                            rgb[b as usize],
                            linear[a as usize],
                        ]
                    })
                    .collect(),
            ));
        }
        Self::new(extent, pages, LightmapPageLayout::default())
    }

    /// Creates an RGBA16F atlas from tightly packed, top-to-bottom linear RGBA pixels.
    pub fn from_hdr_pixels(
        extent: ImageExtent,
        layers: Vec<Vec<[f32; 4]>>,
    ) -> Result<Self, LightmapAtlasError> {
        Self::from_gi_pages(extent, LightmapPageLayout::default(), layers)
    }

    /// Creates full sets of linear RGBA16F pages with the same extent and page layout.
    pub fn from_gi_pages(
        extent: ImageExtent,
        layout: LightmapPageLayout,
        layers: Vec<Vec<[f32; 4]>>,
    ) -> Result<Self, LightmapAtlasError> {
        layout.validate(layers.len())?;
        let expected = usize::try_from(extent.pixel_count())
            .ok()
            .filter(|&count| count != 0)
            .ok_or(LightmapAtlasError::InvalidExtent(extent))?;
        let mut pages = Vec::with_capacity(layers.len());
        for (layer, pixels) in layers.into_iter().enumerate() {
            if pixels.len() != expected {
                return Err(LightmapAtlasError::TexelCount {
                    layer,
                    expected,
                    actual: pixels.len(),
                });
            }
            let mut packed = Vec::with_capacity(expected * 4);
            let (min, max) = layout.channel_range(layer);
            for (texel, rgba) in pixels.into_iter().enumerate() {
                if !rgba.iter().all(|value| (min..=max).contains(value)) {
                    return Err(LightmapAtlasError::InvalidHdrTexel { layer, texel });
                }
                packed.extend(rgba.map(|value| {
                    positive_half(value.abs()) | if value < 0.0 { 0x8000 } else { 0 }
                }));
            }
            pages.push(PackedU16(packed));
        }
        Self::new(extent, pages, layout)
    }

    fn new(
        extent: ImageExtent,
        pages: Vec<PackedU16>,
        layout: LightmapPageLayout,
    ) -> Result<Self, LightmapAtlasError> {
        Self::from_pixels(AtlasPixels {
            width: extent.width,
            height: extent.height,
            pages,
            layout,
            generation: 0,
        })
    }
    #[must_use]
    pub fn extent(&self) -> ImageExtent {
        ImageExtent::new(self.data.width, self.data.height)
    }
    #[must_use]
    pub fn layer_count(&self) -> u32 {
        self.data.pages.len() as u32
    }
    pub fn page_layout(&self) -> &LightmapPageLayout {
        &self.data.layout
    }
    /// First physical page of a logical set. Out-of-range sets select the last full set.
    pub fn first_page(&self, set: u32) -> u32 {
        let count = self.data.layout.pages_per_set();
        set.min(self.layer_count() / count - 1) * count
    }
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.data.generation
    }
    /// Returns the already packed, linear RGBA16F texels in one atlas page.
    /// Out-of-range layers have no texels.
    pub fn half_pixels(&self, layer: u32) -> &[[u16; 4]] {
        self.data
            .pages
            .get(layer as usize)
            .map_or(&[], |page| page.0.as_chunks::<4>().0)
    }
}
impl std::fmt::Debug for LightmapAtlas3d {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LightmapAtlas3d")
            .field("extent", &self.extent())
            .field("layer_count", &self.layer_count())
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

/// Invalid baked atlas data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LightmapAtlasError {
    #[error("lightmap atlas requires 1 to {MAX_LIGHTMAP_LAYERS} layers, got {0}")]
    LayerCount(usize),
    #[error("invalid lightmap extent {0:?}")]
    InvalidExtent(ImageExtent),
    #[error("lightmap layer {layer} has extent {actual:?}, expected {expected:?}")]
    MismatchedExtent {
        layer: usize,
        expected: ImageExtent,
        actual: ImageExtent,
    },
    #[error("lightmap layer {layer} uses {format:?}; expected uncompressed RGBA8")]
    UnsupportedFormat { layer: usize, format: ImageFormat },
    #[error("lightmap layer {layer} does not have mip 0 resident in CPU memory")]
    NonResidentImage { layer: usize },
    #[error("lightmap layer {layer} has {actual} texels, expected {expected}")]
    TexelCount {
        layer: usize,
        expected: usize,
        actual: usize,
    },
    #[error("lightmap layer {layer} has {actual} packed channels, expected {expected}")]
    ChannelCount {
        layer: usize,
        expected: usize,
        actual: usize,
    },
    #[error(
        "lightmap texel {texel} on layer {layer} is outside the finite channel range for its page role"
    )]
    InvalidHdrTexel { layer: usize, texel: usize },
    #[error(
        "lightmap layout requires complete page sets and at most four distinct mixed-light UUIDs"
    )]
    InvalidPageLayout,
    #[error("lightmap atlas generations exhausted")]
    GenerationExhausted,
}

fn atlas_codec_error(error: LightmapAtlasError) -> ComponentCodecError {
    let field = match error {
        LightmapAtlasError::InvalidExtent(extent) if extent.width == 0 => "data.width".into(),
        LightmapAtlasError::InvalidExtent(extent) if extent.height == 0 => "data.height".into(),
        LightmapAtlasError::LayerCount(_) => "data.pages".into(),
        LightmapAtlasError::InvalidPageLayout => "data.layout".into(),
        LightmapAtlasError::ChannelCount { layer, .. }
        | LightmapAtlasError::InvalidHdrTexel { layer, .. } => format!("data.pages[{layer}]"),
        _ => "data".into(),
    };
    ComponentCodecError::invalid_field(field, error.to_string())
}

fn channel_count(extent: ImageExtent) -> Result<usize, LightmapAtlasError> {
    extent
        .pixel_count()
        .checked_mul(4)
        .and_then(|count| usize::try_from(count).ok())
        .filter(|&count| count != 0)
        .ok_or(LightmapAtlasError::InvalidExtent(extent))
}

fn validate_page(
    layer: usize,
    channels: &[u16],
    expected: usize,
    layout: &LightmapPageLayout,
) -> Result<(), LightmapAtlasError> {
    if channels.len() != expected {
        return Err(LightmapAtlasError::ChannelCount {
            layer,
            expected,
            actual: channels.len(),
        });
    }
    let (min, max) = layout.channel_range(layer);
    let max = positive_half(max);
    if let Some(index) = channels
        .iter()
        .position(|&channel| channel & 0x7fff > max || (min == 0.0 && channel > max))
    {
        return Err(LightmapAtlasError::InvalidHdrTexel {
            layer,
            texel: index / 4,
        });
    }
    Ok(())
}

fn validate_layer_count(layers: usize) -> Result<(), LightmapAtlasError> {
    if (1..=MAX_LIGHTMAP_LAYERS).contains(&layers) {
        Ok(())
    } else {
        Err(LightmapAtlasError::LayerCount(layers))
    }
}

pub(crate) struct ChannelTable {
    pub linear: [f32; 256],
    pub half: [u16; 256],
}

pub(crate) fn channel_table(space: ImageColorSpace) -> &'static ChannelTable {
    static TABLES: std::sync::OnceLock<[ChannelTable; 2]> = std::sync::OnceLock::new();
    let tables = TABLES.get_or_init(|| {
        [false, true].map(|srgb| {
            let linear = std::array::from_fn(|code| {
                if srgb {
                    Color::from_srgb_u8(code as u8, 0, 0, 255).r
                } else {
                    code as f32 / 255.0
                }
            });
            ChannelTable {
                linear,
                half: linear.map(positive_half),
            }
        })
    });
    &tables[usize::from(space == ImageColorSpace::Srgb)]
}

/// Restrict tightly packed pixels to a checked row range on native and Wasm targets.
pub(crate) fn pixel_rows<T>(
    pixels: &[T],
    width: u32,
    height: u32,
    rows: std::ops::Range<u32>,
) -> &[T] {
    let offset = |row: u32| (row.min(height) as usize).checked_mul(width as usize);
    offset(rows.start)
        .zip(offset(rows.end))
        .and_then(|(start, end)| pixels.get(start..end))
        .unwrap_or_default()
}

// Canonicalize negative zero and saturate before conversion to finite binary16.
pub(crate) fn positive_half(value: f32) -> u16 {
    nara_asset::image::f32_to_f16(
        crate::sanitize::clamp_finite(value, 0.0, nara_core::MAX_HALF_FLOAT).abs(),
    )
}

/// A chart rectangle in normalized page coordinates, with a top-left origin.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct LightmapUvRect {
    pub offset: Vec2,
    pub scale: Vec2,
}

impl LightmapUvRect {
    pub const FULL: Self = Self {
        offset: Vec2::ZERO,
        scale: Vec2::ONE,
    };

    #[must_use]
    pub fn new(offset: Vec2, scale: Vec2) -> Option<Self> {
        let rect = Self { offset, scale };
        rect.is_valid().then_some(rect)
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        let end = self.offset + self.scale;
        self.offset.is_finite()
            && self.scale.is_finite()
            && self.offset.cmpge(Vec2::ZERO).all()
            && self.scale.cmpgt(Vec2::ZERO).all()
            && end.cmpgt(self.offset).all()
            && end.cmple(Vec2::ONE).all()
    }
}

impl Default for LightmapUvRect {
    fn default() -> Self {
        Self::FULL
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum LightmapUvSet {
    #[schema(discriminant = 0)]
    Uv0,
    #[default]
    #[schema(discriminant = 1)]
    Uv1,
}

/// Applies baked diffuse GI to a mesh or to the child meshes of a model scene or model node.
/// A mesh attachment takes precedence over its nearest model ancestor's attachment.
#[derive(Clone, Debug, Component)]
pub struct Lightmap3d {
    pub atlas: Arc<LightmapAtlas3d>,
    /// Logical page set index, clamped to the atlas's last set at render time.
    pub layer: u32,
    pub uv_rect: LightmapUvRect,
    pub uv_set: LightmapUvSet,
    /// Finite, nonnegative multiplier of the baked diffuse lighting.
    pub intensity: f32,
    /// Replaces camera diffuse IBL while retaining direct and specular lighting.
    pub replaces_diffuse_ibl: bool,
}

impl Lightmap3d {
    #[must_use]
    pub fn new(atlas: impl Into<Arc<LightmapAtlas3d>>, layer: u32) -> Self {
        Self {
            atlas: atlas.into(),
            layer,
            uv_rect: LightmapUvRect::FULL,
            uv_set: LightmapUvSet::default(),
            intensity: 1.0,
            replaces_diffuse_ibl: true,
        }
    }
}

/// Binds a mesh or model ancestor to a baked atlas in the same scene instance.
#[derive(Clone, Copy, Debug, Component, Schema)]
#[schema(id = "nara.Lightmap3dSource", version = 1, group = "Lighting", default, authoring_initial, validate = Self::validate_schema)]
pub struct Lightmap3dSource {
    /// Entity carrying `LightmapAtlas3d`. An unbound source contributes no baked light.
    pub atlas: Option<EntityUuid>,
    /// Logical page set index, clamped to the atlas's last set at render time.
    pub layer: u32,
    pub uv_rect: LightmapUvRect,
    pub uv_set: LightmapUvSet,
    pub intensity: f32,
    pub replaces_diffuse_ibl: bool,
}

impl Default for Lightmap3dSource {
    fn default() -> Self {
        Self {
            atlas: None,
            layer: 0,
            uv_rect: LightmapUvRect::FULL,
            uv_set: LightmapUvSet::default(),
            intensity: 1.0,
            replaces_diffuse_ibl: true,
        }
    }
}

impl Lightmap3dSource {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.uv_rect.is_valid() {
            return Err(ComponentCodecError::invalid_field(
                "uv_rect",
                "a positive rectangle within the unit UV square",
            ));
        }
        if !self.intensity.is_finite() || self.intensity < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "intensity",
                "a finite nonnegative multiplier",
            ));
        }
        Ok(())
    }
}

/// Real spherical harmonic coefficients through L2, in the PBR irradiance basis.
/// Each coefficient stores linear RGB irradiance divided by PI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IrradianceSh3d {
    coefficients: [[f32; 3]; 9],
}

impl IrradianceSh3d {
    pub const ZERO: Self = Self::from_coefficients([[0.0; 3]; 9]);

    #[must_use]
    pub const fn from_coefficients(coefficients: [[f32; 3]; 9]) -> Self {
        Self { coefficients }
    }

    #[must_use]
    pub const fn coefficients(&self) -> &[[f32; 3]; 9] {
        &self.coefficients
    }

    /// Creates direction-independent irradiance equal to the color's linear RGB.
    #[must_use]
    pub fn from_constant(color: Color) -> Self {
        let mut sh = Self::ZERO;
        sh.coefficients[0] = (rgb(color) / SH_DC).to_array();
        sh
    }

    /// Projects and cosine-convolves a uniform sky (+Y) and uniform ground (-Y).
    #[must_use]
    pub fn from_hemisphere(sky: Color, ground: Color) -> Self {
        let sky = rgb(sky);
        let ground = rgb(ground);
        let mut sh = Self::ZERO;
        sh.coefficients[0] = ((sky * 0.5 + ground * 0.5) / SH_DC).to_array();
        sh.coefficients[1] = ((sky * 0.5 - ground * 0.5) / SH_L1).to_array();
        sh
    }

    /// Projects incoming directional radiance and convolves it with the Lambertian cosine lobe.
    /// `direction` points toward the light. A zero or non-finite direction yields zero irradiance.
    #[must_use]
    pub fn from_directional(direction: Vec3, radiance: Vec3) -> Self {
        let largest = direction.abs().max_element();
        if !direction.is_finite() || largest == 0.0 {
            return Self::ZERO;
        }
        let direction = Vec3::new(
            direction.x / largest,
            direction.y / largest,
            direction.z / largest,
        )
        .normalize();
        let band_weights = [
            1.0,
            2.0 / 3.0,
            2.0 / 3.0,
            2.0 / 3.0,
            0.25,
            0.25,
            0.25,
            0.25,
            0.25,
        ];
        let basis = irradiance_basis(direction);
        Self::from_coefficients(std::array::from_fn(|index| {
            (radiance * (basis[index] * band_weights[index] / std::f32::consts::PI)).to_array()
        }))
    }

    #[must_use]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        Self::from_coefficients(std::array::from_fn(|index| {
            Vec3::from_array(self.coefficients[index])
                .lerp(Vec3::from_array(other.coefficients[index]), t)
                .to_array()
        }))
    }

    #[must_use]
    pub fn scale(self, scale: f32) -> Self {
        Self::from_coefficients(self.coefficients.map(|rgb| rgb.map(|value| value * scale)))
    }

    /// Reconstructs irradiance for a unit normal. The signed result preserves the SH expansion.
    #[must_use]
    pub fn evaluate(self, normal: Vec3) -> Vec3 {
        self.coefficients
            .iter()
            .zip(irradiance_basis(normal))
            .fold(Vec3::ZERO, |result, (&rgb, basis)| {
                result + Vec3::from_array(rgb) * basis
            })
    }
}

const SH_DC: f32 = 0.282_094_8;
const SH_L1: f32 = 0.488_602_52;

fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
}

// First nine terms of pbr/irradiance.wesl, in the same order and normalization.
fn irradiance_basis(d: Vec3) -> [f32; 9] {
    let Vec3 { x, y, z } = d;
    [
        SH_DC,
        SH_L1 * y,
        SH_L1 * z,
        SH_L1 * x,
        1.092_548_5 * x * y,
        1.092_548_5 * y * z,
        0.315_391_57 * (3.0 * z * z - 1.0),
        1.092_548_5 * x * z,
        0.546_274_24 * (x * x - y * y),
    ]
}

/// Provides world-space diffuse irradiance within the entity's oriented box volume.
/// Probe coefficients are evaluated with the world-space surface normal.
#[derive(Clone, Debug, Component, Schema)]
#[schema(
    id = "nara.IrradianceProbe3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform)]
pub struct IrradianceProbe3d {
    /// Distances from the center to the faces in the entity's local coordinates.
    pub half_extents: Vec3,
    /// World-space distance from the box faces over which influence fades. Zero is a hard edge.
    pub blend_distance: f32,
    /// Higher priorities composite first, with entity order breaking ties.
    pub priority: i32,
    /// Finite, nonnegative multiplier of the SH irradiance.
    pub intensity: f32,
    pub sh: IrradianceSh3d,
    pub enabled: bool,
}

impl IrradianceProbe3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        crate::validation::require(
            "half_extents",
            self.half_extents.is_finite() && self.half_extents.min_element() > 0.0,
            "finite positive box half extents",
        )?;
        crate::validation::nonnegative_field("blend_distance", self.blend_distance)?;
        crate::validation::nonnegative_field("intensity", self.intensity)?;
        if self
            .sh
            .coefficients
            .as_flattened()
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(ComponentCodecError::invalid_field(
                "sh",
                "27 finite RGB coefficients",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn new(half_extents: Vec3, sh: IrradianceSh3d) -> Self {
        Self {
            half_extents,
            blend_distance: 0.25,
            priority: 0,
            intensity: 1.0,
            sh,
            enabled: true,
        }
    }
}

impl Default for IrradianceProbe3d {
    fn default() -> Self {
        Self::new(Vec3::ONE, IrradianceSh3d::ZERO)
    }
}

impl SchemaValue for IrradianceSh3d {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        PackedF32::value_shape()
    }
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.packed().encode()
    }
    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        Self::from_packed(PackedF32::decode(value, field)?)
    }
}
impl IrradianceSh3d {
    fn packed(&self) -> PackedF32 {
        PackedF32(self.coefficients.as_flattened().to_vec())
    }
    fn from_packed(packed: PackedF32) -> Result<Self, ComponentCodecError> {
        let coefficients: [f32; 27] = packed
            .0
            .try_into()
            .map_err(|_| ComponentCodecError::invalid_field("sh", "27 finite RGB coefficients"))?;
        Ok(Self::from_coefficients(std::array::from_fn(|index| {
            std::array::from_fn(|channel| coefficients[index * 3 + channel])
        })))
    }
}
nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for IrradianceSh3d {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(&self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<S::Ok, S::Error> {
            nara_reflect::PostcardField::write(&self.packed(), serializer, depth, budget)
        }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<Self, D::Error> {
            Self::from_packed(<PackedF32 as nara_reflect::PostcardField>::read(deserializer, depth, budget)?).map_err(nara_reflect::__macro_support::postcard_serde::de::Error::custom)
        }
    }
}

#[cfg(test)]
mod hdr_guard_tests {
    use super::*;
    use nara_asset::image::f32_to_f16;

    #[test]
    fn from_images_rejects_rgba16f_instead_of_misreading_as_rgba8() {
        let pixels: Vec<u8> = [4.0_f32, 2.0, 1.0, 1.0]
            .into_iter()
            .flat_map(|v| f32_to_f16(v).to_le_bytes())
            .collect();
        let hdr = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        assert_eq!(
            LightmapAtlas3d::from_images([hdr]).unwrap_err(),
            LightmapAtlasError::UnsupportedFormat {
                layer: 0,
                format: ImageFormat::Rgba16Float,
            }
        );
    }

    #[test]
    fn from_images_rejects_non_resident_streamable_images_with_typed_error() {
        use nara_asset::image::{
            ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
            StreamableImageDescriptor,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider(AtomicUsize);
        impl ImageMipProvider for CountingProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                    "unexpected mip {level}"
                ))))
            }
        }

        let extent = ImageExtent::new(64, 64);
        let mip_count = extent.mip_level_count();
        let tail_base_mip = 2;
        let mut tail = Vec::new();
        for level in tail_base_mip..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            tail.resize(tail.len() + ext.pixel_count() as usize * 4, 128);
        }
        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
        let streamable = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                mip_count,
                tail_base_mip,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    ImageFlags::empty(),
                    mip_count,
                    [13; 32],
                    b"lightmap",
                ),
                tail,
                Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
            )
            .unwrap(),
        );
        assert_eq!(
            LightmapAtlas3d::from_images([streamable]).unwrap_err(),
            LightmapAtlasError::NonResidentImage { layer: 0 }
        );
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn half_conversion_matches_reference_bits() {
    fn srgb_channel(value: f32) -> f32 {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }

    // Convert a validated nonnegative f32 to IEEE 754 binary16 with round-to-nearest-even.
    fn reference_half(value: f32) -> u16 {
        const F32_HALF_MIN_NORMAL: u32 = 113 << 23;
        let bits = value.to_bits() & 0x7fff_ffff;
        if bits < F32_HALF_MIN_NORMAL {
            // A binary16 subnormal is an integer multiple of 2^-24.
            return (value * 16_777_216.0).round_ties_even() as u16;
        }
        let rebased = bits - (112 << 23);
        let retained_lsb = (rebased >> 13) & 1;
        ((rebased + 0x0fff + retained_lsb) >> 13) as u16
    }

    assert_eq!(positive_half(f32::MAX), 0x7bff);
    assert_eq!(positive_half(65536.0), 0x7bff);
    let linear_table = &channel_table(ImageColorSpace::Linear).half;
    let srgb_table = &channel_table(ImageColorSpace::Srgb).half;
    for code in 0..=255u8 {
        let linear = f32::from(code) / 255.0;
        let srgb = nara_core::Color::from_srgb_u8(code, 0, 0, 255).r;
        assert_eq!(srgb.to_bits(), srgb_channel(linear).to_bits());
        assert_eq!(linear_table[code as usize], reference_half(linear));
        assert_eq!(srgb_table[code as usize], reference_half(srgb));
    }
    for value in [
        -0.0,
        f32::from_bits(1),
        2f32.powi(-25),
        2f32.powi(-24),
        3.0 * 2f32.powi(-25),
        2f32.powi(-14),
        1.0 + 2f32.powi(-11),
        1.0 + 3.0 * 2f32.powi(-11),
        nara_core::MAX_HALF_FLOAT,
    ] {
        assert_eq!(reference_half(value), positive_half(value));
    }
}
