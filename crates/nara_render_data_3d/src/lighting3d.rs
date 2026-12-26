use nara_asset::{
    AssetProductRef, AssetSlot, Handle,
    image::{ImageAsset, ImageContentHash, ImageExtent, ImageFlags, ImageFormat},
};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};
use nara_scene::spatial::{GlobalTransform, Transform};

use nara_render_data::RenderLayers;

use crate::lightmap3d::positive_half;

/// Requests a lighting history reset on the next submitted frame for this camera.
/// Insert a fresh component when lighting changes discontinuously.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Component)]
pub struct CameraLightingCut3d(u64);

impl Default for CameraLightingCut3d {
    fn default() -> Self {
        Self(nara_render_data::CameraCut3d::default().revision())
    }
}

impl CameraLightingCut3d {
    pub const fn revision(self) -> u64 {
        self.0
    }
}

/// Projects a color image from the directional, spot, or point light on this entity.
/// RGB multiplies direct lighting in linear space. The image uses a top-left origin.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightCookie3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct LightCookie3d {
    /// An uncompressed RGBA8 color image product. An unavailable product leaves the light unfiltered.
    #[schema(default)]
    pub texture: Option<AssetSlot<ImageAsset>>,
    /// Directional projection repeats over this many world units along the light's local X and Y.
    /// The light position anchors the center of a tile.
    #[schema(default = Vec2::ONE)]
    pub directional_tile_size: Vec2,
    /// Scale and offset in the projected image's top-left UV space. Negative scale mirrors an axis.
    #[schema(default = Vec2::ONE)]
    pub uv_scale: Vec2,
    #[schema(default)]
    pub uv_offset: Vec2,
    /// Blend from unfiltered light at zero to the full RGB filter at one.
    #[schema(default = 1.0, range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub intensity: f32,
}

impl Default for LightCookie3d {
    fn default() -> Self {
        Self {
            texture: None,
            directional_tile_size: Vec2::ONE,
            uv_scale: Vec2::ONE,
            uv_offset: Vec2::ZERO,
            intensity: 1.0,
        }
    }
}

impl LightCookie3d {
    #[must_use]
    pub fn from_asset(image: AssetProductRef) -> Self {
        Self {
            texture: Some(AssetSlot::product(image)),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn from_image(texture: ImageAsset) -> Self {
        Self {
            texture: Some(AssetSlot::inline(texture)),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn from_handle(image_handle: Handle<ImageAsset>) -> Self {
        Self {
            texture: Some(AssetSlot::handle(image_handle)),
            ..Self::default()
        }
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if self.directional_tile_inverse().is_none() {
            return Err(ComponentCodecError::invalid_field(
                "directional_tile_size",
                "positive finite dimensions with finite reciprocals",
            ));
        }
        if !self.uv_scale.is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "uv_scale",
                "finite UV scale",
            ));
        }
        if !self.uv_offset.is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "uv_offset",
                "finite UV offset",
            ));
        }
        Ok(())
    }

    /// Returns a finite repeat frequency for each directional projection axis.
    #[must_use]
    pub fn directional_tile_inverse(&self) -> Option<Vec2> {
        let size = self.directional_tile_size;
        let inverse = size.recip();
        (size.is_finite() && size.cmpgt(Vec2::ZERO).all() && inverse.is_finite()).then_some(inverse)
    }

    /// Resolves the active filter image, including replacements in an existing asset slot.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub fn resolve<'a>(&'a self, world: &'a nara_ecs::World) -> Option<&'a ImageAsset> {
        if !(self.intensity > 0.0 && self.intensity <= 1.0)
            || !self.uv_scale.is_finite()
            || !self.uv_offset.is_finite()
        {
            return None;
        }
        nara_asset::AssetResolver::resolve(world, self.texture.as_ref())
            .value
            .filter(|image| is_cookie_image(image))
    }

    /// Returns an orthonormal projection frame with the light's roll and local `-Z` forward.
    #[must_use]
    pub fn projector_axes(transform: &GlobalTransform) -> Option<[Vec3; 3]> {
        let affine = transform.affine();
        let forward = affine.transform_vector3(Vec3::NEG_Z).try_normalize()?;
        let right = affine.transform_vector3(Vec3::X).try_normalize()?;
        let up = right.cross(forward).try_normalize()?;
        Some([forward.cross(up), up, forward])
    }
}

/// A rectangular emitter in the entity's local XY plane, facing local `-Z`.
/// A two-sided emitter illuminates both sides of the same rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.AreaLight3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform)]
pub struct AreaLight3d {
    #[schema(default = Color::WHITE)]
    pub color: Color,
    #[schema(default = 1.0, range(min_inclusive = 0.0))]
    pub intensity: f32,
    /// Influence fades to zero this far from a point on the rectangle.
    #[schema(default = 10.0, range(min_exclusive = 0.0))]
    pub range: f32,
    /// Full width along local X, before the entity transform.
    #[schema(default = 1.0, range(min_exclusive = 0.0))]
    pub width: f32,
    /// Full height along local Y, before the entity transform.
    #[schema(default = 1.0, range(min_exclusive = 0.0))]
    pub height: f32,
    #[schema(default)]
    pub two_sided: bool,
    /// Enables light emission subject to the entity's inherited visibility.
    #[schema(default = true)]
    pub visible: bool,
    /// Layers illuminated by this emitter. A separate `RenderLayers` component overrides them.
    #[schema(default)]
    pub layers: RenderLayers,
}

impl Default for AreaLight3d {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            range: 10.0,
            width: 1.0,
            height: 1.0,
            two_sided: false,
            visible: true,
            layers: RenderLayers::DEFAULT,
        }
    }
}

/// World-space geometry of a valid rectangular emitter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AreaLightRect3d {
    pub center: Vec3,
    pub right: Vec3,
    pub up: Vec3,
    pub normal: Vec3,
    pub quarter_area: f32,
    pub cluster_radius: f32,
}

impl AreaLight3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !Vec3::new(self.color.r, self.color.g, self.color.b).is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "color",
                "finite RGB channels",
            ));
        }
        Ok(())
    }

    /// Resolves the emitter geometry and a conservative enclosing sphere for clustered lighting.
    #[must_use]
    pub fn world_rect(self, transform: &GlobalTransform) -> Option<AreaLightRect3d> {
        let center = transform.translation();
        let half_extents = Vec2::new(self.width, self.height) * 0.5;
        if !(center.is_finite()
            && half_extents.is_finite()
            && half_extents.cmpgt(Vec2::ZERO).all()
            && self.range > 0.0
            && self.range.is_finite())
        {
            return None;
        }
        let affine = transform.affine();
        let right = affine.transform_vector3(Vec3::X) * half_extents.x;
        let up = affine.transform_vector3(Vec3::Y) * half_extents.y;
        let area = up.as_dvec3().cross(right.as_dvec3());
        let quarter_area = area.length() as f32;
        if !quarter_area.is_normal() {
            return None;
        }
        let forward = affine.transform_vector3(Vec3::NEG_Z);
        if !forward.is_finite() {
            return None;
        }
        let mut normal = area.try_normalize()?;
        if normal.dot(forward.as_dvec3()) < 0.0 {
            normal = -normal;
        }
        let right64 = right.as_dvec3();
        let up64 = up.as_dvec3();
        let radius =
            f64::from(self.range) + (right64 + up64).length().max((right64 - up64).length());
        let mut cluster_radius = radius as f32;
        if f64::from(cluster_radius) < radius {
            cluster_radius = cluster_radius.next_up();
        }
        cluster_radius.is_finite().then_some(AreaLightRect3d {
            center,
            right,
            up,
            normal: normal.as_vec3(),
            quarter_area,
            cluster_radius,
        })
    }
}

/// An image rectangle in a layer of the shared lightmap array, in physical texels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CookieAtlasRegion {
    pub layer: u32,
    pub rect: [u32; 4],
}

impl CookieAtlasRegion {
    /// Locates a mip inside this cookie's reserved rectangle. Matches `cookie_mip_rect` in WESL.
    #[must_use]
    pub fn mip_rect(self, level: u32) -> Option<[u32; 4]> {
        let [mut x, mut y, width, height] = self.rect;
        let extent = ImageExtent::new(width, height).mip_extent(level)?;
        if level > 0 {
            let offset: u32 = (1..level).map(|i| width.max(height) >> i).sum();
            if width >= height {
                x += offset;
                y += height;
            } else {
                x += width;
                y += offset;
            }
        }
        Some([x, y, extent.width, extent.height])
    }
}

fn cookie_footprint(extent: ImageExtent) -> ImageExtent {
    let Some(mip) = extent.mip_extent(1) else {
        return extent;
    };
    if extent.width >= extent.height {
        ImageExtent::new(extent.width, extent.height.saturating_add(mip.height))
    } else {
        ImageExtent::new(extent.width.saturating_add(mip.width), extent.height)
    }
}

/// Bounds for the entire array, including its lightmap layers.
#[derive(Debug, Clone, Copy)]
pub struct CookieAtlasLimits {
    pub max_dimension: u32,
    pub max_layers: u32,
    pub max_texels: u64,
}

/// Packs unique cookie images and their mip tails into shelves after the lightmap layers.
pub struct CookieAtlasLayout {
    pub extent: ImageExtent,
    pub layers: u32,
    pub regions: Vec<(ImageContentHash, CookieAtlasRegion)>,
    images: Vec<(ImageContentHash, ImageExtent)>,
}

impl Default for CookieAtlasLayout {
    fn default() -> Self {
        Self {
            extent: ImageExtent::new(1, 1),
            layers: 0,
            regions: Vec::new(),
            images: Vec::new(),
        }
    }
}

impl CookieAtlasLayout {
    /// The caller supplies unique images in a stable order for equal-size placements.
    pub fn pack(
        &mut self,
        images: impl Iterator<Item = (ImageContentHash, ImageExtent)>,
        base: ImageExtent,
        lightmap_layers: u32,
        limits: CookieAtlasLimits,
    ) {
        self.extent = base;
        self.layers = 0;
        self.images.clear();
        self.regions.clear();
        if lightmap_layers >= limits.max_layers
            || base.width.max(base.height) > limits.max_dimension
            || base.pixel_count() == 0
        {
            return;
        }
        let page_budget = limits.max_texels / (u64::from(lightmap_layers) + 1);
        let mut pixels = 0u64;
        for (key, image) in images {
            let footprint = cookie_footprint(image);
            let combined = encompass(base, footprint);
            if image.pixel_count() == 0
                || footprint.width.max(footprint.height) > limits.max_dimension
                || combined.pixel_count() > page_budget
            {
                continue;
            }
            self.images.push((key, image));
            pixels = pixels.saturating_add(footprint.pixel_count());
        }
        if self.images.is_empty() {
            return;
        }
        self.images.sort_by_key(|&(_, size)| {
            let footprint = cookie_footprint(size);
            std::cmp::Reverse((footprint.height, footprint.width))
        });
        let mut extent = base;
        for &(_, size) in &self.images {
            let combined = encompass(extent, cookie_footprint(size));
            if combined.pixel_count() <= page_budget {
                extent = combined;
            }
        }
        let edge = (pixels.saturating_sub(1).isqrt() + 1).next_power_of_two();
        extent.width = extent.width.max(
            edge.min(u64::from(limits.max_dimension))
                .min(page_budget / u64::from(extent.height)) as u32,
        );
        let rows = pixels
            .div_ceil(u64::from(extent.width))
            .checked_next_power_of_two()
            .unwrap_or(u64::MAX);
        extent.height = extent.height.max(
            rows.min(u64::from(limits.max_dimension))
                .min(page_budget / u64::from(extent.width)) as u32,
        );
        let capacity = (limits.max_texels / extent.pixel_count()).min(u64::from(limits.max_layers))
            as u32
            - lightmap_layers;
        let (mut x, mut y, mut height, mut layer) = (0u32, 0u32, 0u32, 0u32);
        for &(key, image) in &self.images {
            let size = cookie_footprint(image);
            if size.width > extent.width || size.height > extent.height {
                continue;
            }
            let (mut left, mut top, mut shelf) = (x, y, height);
            let mut page = layer;
            if size.width > extent.width - left {
                (left, top, shelf) = (0, top + shelf, 0);
            }
            if size.height > extent.height - top {
                (left, top, shelf, page) = (0, 0, 0, page + 1);
            }
            if page >= capacity {
                continue;
            }
            self.regions.push((
                key,
                CookieAtlasRegion {
                    layer: page,
                    rect: [left, top, image.width, image.height],
                },
            ));
            (x, y, height, layer) = (left + size.width, top, shelf.max(size.height), page);
        }
        if !self.regions.is_empty() {
            self.extent = extent;
            self.layers = layer + 1;
        }
    }
}

fn encompass(left: ImageExtent, right: ImageExtent) -> ImageExtent {
    ImageExtent::new(left.width.max(right.width), left.height.max(right.height))
}

fn is_cookie_image(image: &ImageAsset) -> bool {
    image.format() == ImageFormat::Rgba8
        && !image.flags().contains(ImageFlags::NORMAL_MAP)
        && image.try_resident_base_pixels().is_some()
}

/// Converts rows from an RGBA8 cookie to linear RGBA16F. Cookie sampling uses RGB.
pub struct CookiePixels<'a> {
    image: &'a ImageAsset,
    pixels: &'a [u8],
    rgb: [u16; 256],
    linear: [f32; 256],
}

impl<'a> CookiePixels<'a> {
    #[must_use]
    pub fn new(image: &'a ImageAsset) -> Option<Self> {
        use nara_asset::image::ImageColorSpace;

        if !is_cookie_image(image) {
            return None;
        }
        let pixels = image.try_resident_base_pixels()?;
        let linear = std::array::from_fn(|index| {
            if image.color_space() == ImageColorSpace::Srgb {
                Color::from_srgb_u8(index as u8, 0, 0, 255).r
            } else {
                index as f32 / 255.0
            }
        });
        Some(Self {
            image,
            pixels,
            rgb: linear.map(positive_half),
            linear,
        })
    }

    pub fn rows(&self, rows: std::ops::Range<u32>) -> impl Iterator<Item = [u16; 4]> + '_ {
        let stride = self.image.extent().width as usize * 4;
        let start = rows.start.min(self.image.extent().height) as usize * stride;
        let end = rows.end.min(self.image.extent().height) as usize * stride;
        self.pixels[start..end.max(start)]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, _]| {
                [
                    self.rgb[r as usize],
                    self.rgb[g as usize],
                    self.rgb[b as usize],
                    0x3c00,
                ]
            })
    }

    /// Streams each mip in linear RGBA16F. Alpha does not affect the projected radiance.
    pub fn visit_mips(&self, mut visit: impl FnMut(u32, &mut dyn Iterator<Item = [u16; 4]>)) {
        let base = self.image.extent();
        visit(0, &mut self.rows(0..base.height));
        let Some(first) = base.mip_extent(1) else {
            return;
        };
        let original = self.pixels.as_chunks::<4>().0;
        let mut pixels = Vec::with_capacity(first.pixel_count() as usize);
        let mut previous = base;
        for level in 1..base.mip_level_count() {
            let extent = base.mip_extent(level).expect("valid cookie mip");
            for y in 0..extent.height {
                for x in 0..extent.width {
                    let sample = |index: usize| {
                        if level == 1 {
                            let [r, g, b, _] = original[index];
                            Vec3::new(
                                self.linear[r as usize],
                                self.linear[g as usize],
                                self.linear[b as usize],
                            )
                        } else {
                            pixels[index]
                        }
                    };
                    let mut sum = Vec3::ZERO;
                    for (row, wy) in cookie_taps(y, previous.height, extent.height) {
                        for (column, wx) in cookie_taps(x, previous.width, extent.width) {
                            sum += sample(row * previous.width as usize + column) * (wy * wx);
                        }
                    }
                    if level == 1 {
                        pixels.push(sum);
                    } else {
                        // Earlier output indices precede every source tap of the current texel.
                        pixels[(y * extent.width + x) as usize] = sum;
                    }
                }
            }
            pixels.truncate(extent.pixel_count() as usize);
            visit(
                level,
                &mut pixels
                    .iter()
                    .map(|value| value.extend(1.0).to_array().map(positive_half)),
            );
            previous = extent;
        }
    }
}

fn cookie_taps(index: u32, source: u32, destination: u32) -> impl Iterator<Item = (usize, f32)> {
    let (source, destination) = (u64::from(source), u64::from(destination));
    let start = u64::from(index) * source;
    let end = start + source;
    (start / destination..end.div_ceil(destination)).map(move |tap| {
        let overlap = end.min((tap + 1) * destination) - start.max(tap * destination);
        (tap as usize, overlap as f32 / source as f32)
    })
}

#[cfg(test)]
mod hdr_cookie_tests {
    use super::*;
    use nara_asset::image::{ImageColorSpace, f32_to_f16};

    #[test]
    fn cookie_pixels_and_resolve_reject_rgba16f_hdr_images() {
        let pixels: Vec<u8> = [6.0_f32, 2.0, 1.0, 1.0]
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
        assert!(!is_cookie_image(&hdr));
        assert!(CookiePixels::new(&hdr).is_none());
        #[cfg(feature = "runtime")]
        {
            let world = nara_ecs::World::new();
            let cookie = LightCookie3d::from_image(hdr);
            assert!(cookie.resolve(&world).is_none());
        }
    }

    #[test]
    fn cookie_pixels_rejects_non_resident_streamable_images_without_panicking() {
        use nara_asset::image::{ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountingProvider(AtomicUsize);
        impl ImageMipProvider for CountingProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                    "unexpected mip {level}"
                ))))
            }
        }

        let make_streamable =
            |extent: ImageExtent, tail_base_mip: u32, provider: Arc<CountingProvider>| {
                let mip_count = extent.mip_level_count();
                let mut tail = Vec::new();
                for level in tail_base_mip..mip_count {
                    let ext = extent.mip_extent(level).unwrap();
                    tail.resize(tail.len() + ext.pixel_count() as usize * 4, 200);
                }
                ImageAsset::from_streamable(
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
                            [11; 32],
                            b"cookie",
                        ),
                        tail,
                        provider,
                    )
                    .unwrap(),
                )
            };

        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
        let non_resident = make_streamable(ImageExtent::new(64, 64), 2, Arc::clone(&provider));
        assert!(!is_cookie_image(&non_resident));
        assert!(CookiePixels::new(&non_resident).is_none());
        #[cfg(feature = "runtime")]
        {
            let world = nara_ecs::World::new();
            let cookie = LightCookie3d::from_image(non_resident);
            assert!(cookie.resolve(&world).is_none());
        }
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);

        // Streamable with mip 0 resident (`tail_base_mip == 0`) works cleanly.
        let resident = make_streamable(ImageExtent::new(8, 8), 0, Arc::clone(&provider));
        assert!(is_cookie_image(&resident));
        let cookie_pixels = CookiePixels::new(&resident).unwrap();
        let mut visited_levels = Vec::new();
        cookie_pixels.visit_mips(|level, iter| {
            visited_levels.push((level, iter.count()));
        });
        assert_eq!(visited_levels, vec![(0, 64), (1, 16), (2, 4), (3, 1)]);
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
    }
}
