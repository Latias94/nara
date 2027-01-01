#[cfg(any(feature = "2d", feature = "3d"))]
use crate::LiveEntityAddress;
use crate::{SomDrawKind, SomEntityKey};
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_asset::{
    AlphaMode, TextureRef,
    image::{ImageAsset, ImageColorSpace, ImageFormat, SamplerDescriptor, f16_to_f32},
};
#[cfg(not(any(feature = "2d", feature = "3d")))]
use nara_asset::{
    AlphaMode,
    image::{ImageAsset, SamplerDescriptor},
};
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_core::Color;
use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_render_data::RenderLayers;
use nara_scene::SceneManager;
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_scene::{
    EntityIdentity, Name, SceneMember,
    spatial::{ChildOf, GlobalTransform, InheritedVisibility, Visibility},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[cfg(feature = "2d")]
mod flat;
#[cfg(feature = "3d")]
mod mesh;

#[derive(Clone, Copy)]
pub(crate) struct Vertex {
    pub point: Vec3,
    pub normal: Vec3,
    pub uv: Vec2,
    pub tint: Vec4,
}

#[derive(Clone)]
pub(crate) struct Surface {
    pub image: Option<Arc<ImageAsset>>,
    pub sampler: SamplerDescriptor,
    pub alpha: AlphaMode,
    pub cull: bool,
    pub missing: bool,
    pub max_alpha: f32,
}

#[cfg(any(feature = "2d", feature = "3d"))]
fn decode_surface_rgba8(asset: &ImageAsset) -> Option<ImageAsset> {
    if asset.format().is_hdr() {
        let (extent, bytes): (nara_asset::image::ImageExtent, std::borrow::Cow<'_, [u8]>) =
            if let Some(pixels) = asset.try_resident_base_pixels() {
                (asset.extent(), std::borrow::Cow::Borrowed(pixels))
            } else if let Ok(mip0) = asset.decode_mip(0) {
                (asset.extent(), std::borrow::Cow::Owned(mip0))
            } else {
                let mip = asset.resident_base_mip();
                (mip.extent, std::borrow::Cow::Borrowed(mip.bytes))
            };
        let mut rgba = Vec::with_capacity(extent.pixel_count() as usize * 4);
        for pixel in bytes.as_chunks::<8>().0 {
            let r = f16_to_f32(u16::from_le_bytes([pixel[0], pixel[1]])).max(0.0);
            let g = f16_to_f32(u16::from_le_bytes([pixel[2], pixel[3]])).max(0.0);
            let b = f16_to_f32(u16::from_le_bytes([pixel[4], pixel[5]])).max(0.0);
            let a = f16_to_f32(u16::from_le_bytes([pixel[6], pixel[7]])).clamp(0.0, 1.0);
            let tonemap = |v: f32| {
                let mapped = if v.is_finite() && v > 0.0 {
                    v / (1.0 + v)
                } else {
                    0.0
                };
                (mapped.clamp(0.0, 1.0) * 255.0).round() as u8
            };
            rgba.extend_from_slice(&[
                tonemap(r),
                tonemap(g),
                tonemap(b),
                (a * 255.0).round() as u8,
            ]);
        }
        return ImageAsset::new(extent, ImageFormat::Rgba8, ImageColorSpace::Linear, rgba).ok();
    }
    if let Ok(image) = asset.materialize_base_rgba8() {
        return Some(image);
    }
    let mip = asset.resident_base_mip();
    if asset.format() == ImageFormat::Rgba8 {
        ImageAsset::new(
            mip.extent,
            ImageFormat::Rgba8,
            asset.color_space(),
            mip.bytes.to_vec(),
        )
        .ok()
    } else {
        nara_asset::image::decode_block_compressed_to_rgba8(asset.format(), mip)
            .ok()
            .and_then(|rgba| {
                ImageAsset::new(mip.extent, ImageFormat::Rgba8, asset.color_space(), rgba).ok()
            })
    }
}

// Decode and scan a shared atlas once, independent of sprite and camera counts.
#[cfg(any(feature = "2d", feature = "3d"))]
type CachedImage = (Option<Arc<ImageAsset>>, f32);
#[cfg(any(feature = "2d", feature = "3d"))]
#[derive(Default)]
struct Images(std::collections::HashMap<nara_asset::image::ImageContentHash, CachedImage>);
#[cfg(any(feature = "2d", feature = "3d"))]
impl Images {
    fn surface(
        &mut self,
        world: &World,
        texture: Option<&TextureRef>,
        sampler: SamplerDescriptor,
        alpha: AlphaMode,
        cull: bool,
    ) -> Surface {
        let (image, max_alpha) = texture
            .and_then(|t| t.resolve(world))
            .map(|asset| {
                self.0
                    .entry(asset.content_hash())
                    .or_insert_with(|| {
                        let image = decode_surface_rgba8(asset).map(Arc::new);
                        let alpha = image.as_ref().map_or(1., |i| {
                            i.resident_base_mip()
                                .bytes
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|p| p[3])
                                .max()
                                .unwrap_or(0) as f32
                                / 255.
                        });
                        (image, alpha)
                    })
                    .clone()
            })
            .unwrap_or((None, 1.));
        Surface {
            missing: texture.is_some() && image.is_none(),
            image,
            sampler,
            alpha,
            cull,
            max_alpha,
        }
    }
}
impl Surface {
    pub fn threshold(&self) -> f32 {
        match self.alpha {
            AlphaMode::Opaque => -1.,
            AlphaMode::Mask { cutoff } => cutoff,
            AlphaMode::Blend(_) => 1. / 255.,
        }
    }
}

/// Indexed local geometry is shared across every instance and every view.
#[derive(Clone)]
pub(crate) struct Geometry {
    vertices: Arc<[Vertex]>,
    indices: Arc<[[u32; 3]]>,
    #[cfg(any(feature = "2d", feature = "3d"))]
    bounds: [Vec3; 2],
    model: Mat4,
    color: Vec4,
    reflected: bool,
}
impl Geometry {
    #[cfg(any(feature = "2d", feature = "3d"))]
    fn new(vertices: Vec<Vertex>, indices: Vec<[u32; 3]>) -> Option<Self> {
        if indices.is_empty()
            || vertices.iter().any(|v| {
                !v.point.is_finite()
                    || !v.normal.is_finite()
                    || !v.uv.is_finite()
                    || !v.tint.is_finite()
            })
        {
            return None;
        }
        let mut bounds = [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)];
        for &i in indices.iter().flatten() {
            let p = vertices.get(i as usize)?.point;
            bounds[0] = bounds[0].min(p);
            bounds[1] = bounds[1].max(p);
        }
        if !indices.iter().any(|triangle| {
            let [a, b, c] = triangle.map(|i| vertices[i as usize].point.as_dvec3());
            (b - a).cross(c - a).length_squared() > 0.
        }) {
            return None;
        }
        Some(Self {
            vertices: vertices.into(),
            indices: indices.into(),
            bounds,
            model: Mat4::IDENTITY,
            color: Vec4::ONE,
            reflected: false,
        })
    }
    pub fn vertex_count(&self) -> usize {
        self.indices.len() * 3
    }
    pub fn triangles(&self) -> impl Iterator<Item = [Vertex; 3]> + '_ {
        let normal_matrix = self.model.inverse().transpose();
        self.indices.iter().map(move |&triangle| {
            let mut indices = triangle;
            if self.reflected {
                indices.swap(1, 2);
            }
            let mut tri = indices.map(|i| {
                let v = self.vertices[i as usize];
                Vertex {
                    point: self.model.transform_point3(v.point),
                    normal: normal_matrix
                        .transform_vector3(v.normal)
                        .normalize_or_zero(),
                    tint: v.tint * self.color,
                    ..v
                }
            });
            if tri.iter().any(|v| v.normal == Vec3::ZERO) {
                let face = (tri[1].point - tri[0].point)
                    .cross(tri[2].point - tri[0].point)
                    .normalize_or_zero();
                for v in &mut tri {
                    if v.normal == Vec3::ZERO {
                        v.normal = face;
                    }
                }
            }
            tri
        })
    }
}

pub(crate) struct Draw {
    pub entity: Entity,
    pub name: Option<String>,
    pub key: Option<SomEntityKey>,
    pub id: u32,
    pub kind: SomDrawKind,
    pub layers: u64,
    pub visible: bool,
    pub bounds: [Vec3; 2],
    pub geometry: Geometry,
    pub surface: Surface,
    #[cfg(feature = "2d")]
    order: Option<nara_render_2d::sprite::PainterOrder>,
}
impl Draw {
    pub fn flat(&self) -> bool {
        matches!(
            self.kind,
            SomDrawKind::Sprite2d | SomDrawKind::Tilemap2d | SomDrawKind::Mesh2d
        )
    }
    pub fn mapped(&self) -> bool {
        self.id != 0 && !self.surface.missing
    }
}

#[cfg(any(feature = "2d", feature = "3d"))]
struct Source<'a> {
    world: &'a World,
    entity: Entity,
    model: Mat4,
    epoch: u64,
    address_of: &'a dyn Fn(Entity) -> Option<nara_scene::LiveEntityAddress>,
}
#[cfg(any(feature = "2d", feature = "3d"))]
impl Source<'_> {
    fn draw(&self, kind: SomDrawKind, geometry: Geometry, surface: Surface) -> Draw {
        let world = self.world;
        let entity = self.entity;
        // Imported model primitives can inherit the owning scene entity's identity.
        #[cfg(feature = "3d")]
        let primitive = matches!(
            kind,
            SomDrawKind::Mesh3dOpaque | SomDrawKind::Mesh3dCutout | SomDrawKind::Mesh3dSkinned
        ) && world
            .get::<nara_render_data_3d::model_scene::ModelPrimitiveKey>(entity)
            .is_some();
        #[cfg(not(feature = "3d"))]
        let primitive = false;
        let owner = std::iter::successors(Some(entity), |&e| {
            world.get::<ChildOf>(e).map(ChildOf::parent)
        })
        .take(if primitive {
            world.entities().len() as usize
        } else {
            1
        })
        .find_map(|e| {
            if let Some(live) = (self.address_of)(e) {
                return Some((live.instance.raw(), live.entity, None));
            }
            let uuid = world.get::<EntityIdentity>(e)?.0;
            Some((
                world.get::<SceneMember>(e).map_or(0, |m| m.0.raw()),
                uuid,
                Some(e.to_bits()),
            ))
        });
        let key = owner.map(
            |(scene_instance_id, uuid, diagnostic_entity)| SomEntityKey {
                identity_verified: diagnostic_entity.is_none(),
                diagnostic_entity,
                session_epoch: self.epoch,
                address: LiveEntityAddress {
                    scene_instance_id,
                    entity_uuid: uuid.to_string(),
                },
                instance_index: 0,
                instance_revision: 0,
            },
        );
        Draw {
            entity,
            key,
            id: 0,
            name: world.get::<Name>(entity).map(|n| n.0.clone()),
            kind,
            visible: self.visible(),
            layers: world
                .get::<RenderLayers>(entity)
                .copied()
                .unwrap_or_default()
                .bits(),
            bounds: geometry.bounds,
            geometry,
            surface,
            #[cfg(feature = "2d")]
            order: None,
        }
    }
}
#[cfg(any(feature = "2d", feature = "3d"))]
fn rgba(c: Color) -> Vec4 {
    Vec4::new(c.r, c.g, c.b, c.a)
}

/// Owns all raster inputs, including posed vertices and immutable texture bytes.
#[derive(Default)]
pub struct FrozenCaptureSnapshot {
    pub(crate) draws: Vec<Draw>,
    ids: BTreeMap<SomEntityKey, u32>,
    skipped: Vec<Skipped>,
}
struct Skipped {
    flat: bool,
    layers: u64,
    instances: u32,
}
#[cfg(any(feature = "2d", feature = "3d"))]
impl Source<'_> {
    fn visible(&self) -> bool {
        match self
            .world
            .get::<Visibility>(self.entity)
            .copied()
            .unwrap_or_default()
        {
            Visibility::Hidden => false,
            Visibility::Visible => true,
            Visibility::Inherited => self
                .world
                .get::<InheritedVisibility>(self.entity)
                .is_none_or(|v| v.get()),
        }
    }
    fn valid(model: Mat4) -> bool {
        let det = model.determinant();
        model.is_finite() && det.is_finite() && det.abs() > 1e-12
    }
    fn skip(
        &self,
        snapshot: &mut FrozenCaptureSnapshot,
        flat: bool,
        instances: usize,
        fallback: RenderLayers,
    ) {
        if self.visible() {
            snapshot.skipped.push(Skipped {
                flat,
                layers: self
                    .world
                    .get::<RenderLayers>(self.entity)
                    .copied()
                    .unwrap_or(fallback)
                    .bits(),
                instances: u32::try_from(instances).unwrap_or(u32::MAX),
            });
        }
    }
}
impl FrozenCaptureSnapshot {
    pub(crate) fn coverage(&self, flat: bool, mask: u64) -> crate::SomCoverageStats {
        let mut stats = crate::SomCoverageStats::default();
        for skip in &self.skipped {
            if skip.flat == flat && skip.layers & mask != 0 {
                // Each flat cell is an individual draw. MultiMesh instances share one draw.
                stats.skipped_draws =
                    stats
                        .skipped_draws
                        .saturating_add(if flat { skip.instances } else { 1 });
                stats.skipped_instances = stats.skipped_instances.saturating_add(skip.instances);
            }
        }
        stats
    }
    pub fn extract(world: &World, session_epoch: u64) -> Self {
        let manager = world.get_resource::<SceneManager>();
        Self::extract_with(world, session_epoch, |entity| {
            manager?.address_of(world, entity)
        })
    }
    pub(crate) fn extract_with(
        world: &World,
        session_epoch: u64,
        address_of: impl Fn(Entity) -> Option<nara_scene::LiveEntityAddress>,
    ) -> Self {
        #[cfg(not(any(feature = "2d", feature = "3d")))]
        let _ = (world, session_epoch, &address_of);
        let mut snapshot = Self::default();
        #[cfg(any(feature = "2d", feature = "3d"))]
        {
            let poses = world.get_resource::<nara_render_data::CameraPresentationPoses>();
            let mut images = Images::default();
            for entity in world.iter_entities() {
                let model = poses
                    .and_then(|p| p.get(entity.id()))
                    .map(Mat4::from)
                    .or_else(|| entity.get::<GlobalTransform>().map(|t| t.matrix()))
                    .unwrap_or(Mat4::ZERO);
                let source = Source {
                    world,
                    entity: entity.id(),
                    model,
                    epoch: session_epoch,
                    address_of: &address_of,
                };
                #[cfg(feature = "2d")]
                source.flat(&mut snapshot, &mut images);
                #[cfg(feature = "3d")]
                source.meshes(&mut snapshot, &mut images);
            }
        }
        let draws = &mut snapshot.draws;
        let keys: BTreeSet<_> = draws.iter().filter_map(|d| d.key.as_ref()).collect();
        let ids: BTreeMap<_, _> = keys.into_iter().cloned().zip(1..=u32::MAX).collect();
        for draw in draws.iter_mut() {
            draw.id = draw
                .key
                .as_ref()
                .and_then(|k| ids.get(k))
                .copied()
                .unwrap_or(0);
        }
        // Match the renderer's hierarchy traversal for equal painter keys.
        // Stable sorting preserves the cell order within one map.
        #[cfg(feature = "2d")]
        let paths = {
            let mut hierarchy = nara_render_2d::sprite::PainterHierarchyIndex::default();
            let mut paths = std::collections::HashMap::new();
            for draw in draws.iter().filter(|d| d.flat()) {
                paths.entry(draw.entity).or_insert_with(|| {
                    let mut path = Vec::new();
                    let root = hierarchy.root(world, draw.entity, &mut path);
                    (root, path)
                });
            }
            paths
        };
        draws.sort_by(|a, b| {
            #[cfg(feature = "2d")]
            if let (Some(left), Some(right)) = (&a.order, &b.order) {
                return left
                    .compare(right)
                    .then_with(|| paths[&a.entity].cmp(&paths[&b.entity]));
            }
            a.flat().cmp(&b.flat()).then(a.entity.cmp(&b.entity))
        });
        snapshot.ids = ids;
        snapshot
    }
    pub fn ids(&self) -> &BTreeMap<SomEntityKey, u32> {
        &self.ids
    }
}

#[cfg(all(test, any(feature = "2d", feature = "3d")))]
mod hdr_snapshot_tests {
    use super::*;
    use nara_asset::image::{ImageExtent, f32_to_f16};

    #[test]
    fn hdr_rgba16f_surface_tonemaps_to_rgba8_and_preserves_max_alpha() {
        let pixels: Vec<u8> = [12.0_f32, 0.0, 1.0, 0.25]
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
        let world = World::new();
        let texture = TextureRef::inline(hdr);
        let mut images = Images::default();
        let surface = images.surface(
            &world,
            Some(&texture),
            SamplerDescriptor::LINEAR_CLAMP,
            AlphaMode::Opaque,
            false,
        );
        assert!(!surface.missing);
        let rgba8 = surface.image.as_ref().unwrap();
        assert_eq!(rgba8.format(), ImageFormat::Rgba8);
        assert!(rgba8.pixels()[0] > 230 && rgba8.pixels()[1] == 0);
        assert!((surface.max_alpha - 0.25).abs() < 0.02);
    }

    #[test]
    fn streamable_ldr_and_hdr_surfaces_decode_and_fallback_without_oob() {
        use nara_asset::image::{
            ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
            StreamableImageDescriptor,
        };

        struct StaticProvider(Option<Vec<u8>>);
        impl ImageMipProvider for StaticProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                match (&self.0, level) {
                    (Some(bytes), 0) => Ok(bytes.clone()),
                    _ => Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                        "unavailable mip {level}"
                    )))),
                }
            }
        }

        let extent = ImageExtent::new(16, 16);
        let mip_count = extent.mip_level_count();
        let mut ldr_tail = Vec::new();
        for level in 2..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            for _ in 0..ext.pixel_count() {
                ldr_tail.extend_from_slice(&[20, 40, 200, 128]);
            }
        }
        // Materializes mip 0 when provider supplies it.
        let mip0_ldr = [10, 200, 30, 255].repeat(extent.pixel_count() as usize);
        let streamable_ok = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                ImageFlags::empty(),
                mip_count,
                2,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    ImageFlags::empty(),
                    mip_count,
                    [31; 32],
                    b"capture-ok",
                ),
                ldr_tail.clone(),
                Arc::new(StaticProvider(Some(mip0_ldr))),
            )
            .unwrap(),
        );
        let decoded_ok = decode_surface_rgba8(&streamable_ok).unwrap();
        assert_eq!(decoded_ok.extent(), extent);
        assert_eq!(&decoded_ok.pixels()[..4], &[10, 200, 30, 255]);

        // Falls back cleanly to resident 4x4 tail when provider fails.
        let streamable_fallback = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                ImageFlags::empty(),
                mip_count,
                2,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    ImageFlags::empty(),
                    mip_count,
                    [32; 32],
                    b"capture-fb",
                ),
                ldr_tail,
                Arc::new(StaticProvider(None)),
            )
            .unwrap(),
        );
        let decoded_fb = decode_surface_rgba8(&streamable_fallback).unwrap();
        assert_eq!(decoded_fb.extent(), ImageExtent::new(4, 4));
        assert_eq!(&decoded_fb.pixels()[..4], &[20, 40, 200, 128]);

        // Streamable HDR image falls back cleanly to resident 4x4 tail when provider fails.
        let mut hdr_tail = Vec::new();
        for level in 2..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            for _ in 0..ext.pixel_count() {
                for lane in [12.0_f32, 0.0, 0.0, 0.5] {
                    hdr_tail.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
                }
            }
        }
        let streamable_hdr = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba16Float,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                mip_count,
                2,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba16Float,
                    ImageColorSpace::Linear,
                    ImageFlags::empty(),
                    mip_count,
                    [33; 32],
                    b"capture-hdr",
                ),
                hdr_tail,
                Arc::new(StaticProvider(None)),
            )
            .unwrap(),
        );
        let decoded_hdr = decode_surface_rgba8(&streamable_hdr).unwrap();
        assert_eq!(decoded_hdr.extent(), ImageExtent::new(4, 4));
        assert!(decoded_hdr.pixels()[0] > 230 && decoded_hdr.pixels()[1] == 0);
        assert!((decoded_hdr.pixels()[3] as i32 - 128).abs() <= 1);
    }
}
