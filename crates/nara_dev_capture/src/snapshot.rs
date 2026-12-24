use crate::{LiveEntityAddress, SomDrawKind, SomEntityKey};
use nara_asset::{
    AlphaMode, TextureRef,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_core::{Color, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_render_data::RenderLayers;
use nara_scene::{
    EntityIdentity, Name, SceneManager, SceneMember,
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

// Decode and scan a shared atlas once, independent of sprite and camera counts.
type CachedImage = (Option<Arc<ImageAsset>>, f32);
#[derive(Default)]
struct Images(std::collections::HashMap<nara_asset::image::ImageContentHash, CachedImage>);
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
                        let image = asset.clone().decode_base_rgba8().ok().map(Arc::new);
                        let alpha = image.as_ref().map_or(1., |i| {
                            i.pixels()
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

pub(crate) struct Draw {
    pub entity: Entity,
    pub name: Option<String>,
    pub key: Option<SomEntityKey>,
    pub id: u32,
    pub kind: SomDrawKind,
    pub layers: u64,
    pub visible: bool,
    pub bounds: [Vec3; 2],
    pub vertices: Vec<Vertex>,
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

struct Source<'a> {
    world: &'a World,
    entity: Entity,
    model: Mat4,
    epoch: u64,
}
impl Source<'_> {
    fn draw(&self, kind: SomDrawKind, vertices: Vec<Vertex>, surface: Surface) -> Draw {
        let world = self.world;
        let entity = self.entity;
        // Imported model primitives can inherit the owning scene entity's identity.
        let manager = world.get_resource::<SceneManager>();
        let owner = std::iter::successors(Some(entity), |&e| {
            world.get::<ChildOf>(e).map(ChildOf::parent)
        })
        .take(world.entities().len() as usize)
        .find_map(|e| {
            if let Some(live) = manager.and_then(|m| m.address_of(world, e)) {
                return Some((live.instance.raw(), live.entity));
            }
            let uuid = world.get::<EntityIdentity>(e)?.0;
            Some((world.get::<SceneMember>(e).map_or(0, |m| m.0.raw()), uuid))
        });
        let key = owner.map(|(scene_instance_id, uuid)| SomEntityKey {
            session_epoch: self.epoch,
            address: LiveEntityAddress {
                scene_instance_id,
                entity_uuid: uuid.to_string(),
            },
            instance_index: 0,
            instance_revision: 0,
        });
        let mut bounds = [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)];
        for v in &vertices {
            bounds[0] = bounds[0].min(v.point);
            bounds[1] = bounds[1].max(v.point);
        }
        let visible = match world.get::<Visibility>(entity).copied().unwrap_or_default() {
            Visibility::Hidden => false,
            Visibility::Visible => true,
            Visibility::Inherited => world
                .get::<InheritedVisibility>(entity)
                .is_none_or(|v| v.get()),
        };
        Draw {
            entity,
            key,
            id: 0,
            name: world.get::<Name>(entity).map(|n| n.0.clone()),
            kind,
            visible,
            layers: world
                .get::<RenderLayers>(entity)
                .copied()
                .unwrap_or_default()
                .bits(),
            bounds,
            vertices,
            surface,
            #[cfg(feature = "2d")]
            order: None,
        }
    }
}
fn rgba(c: Color) -> Vec4 {
    Vec4::new(c.r, c.g, c.b, c.a)
}

/// Owns all raster inputs, including posed vertices and immutable texture bytes.
#[derive(Default)]
pub struct FrozenCaptureSnapshot {
    pub(crate) draws: Vec<Draw>,
    ids: BTreeMap<SomEntityKey, u32>,
}
impl FrozenCaptureSnapshot {
    pub fn extract(world: &World, session_epoch: u64) -> Self {
        let mut draws: Vec<Draw> = Vec::new();
        let mut images = Images::default();
        for entity in world.iter_entities() {
            let Some(transform) = entity.get::<GlobalTransform>() else {
                continue;
            };
            let source = Source {
                world,
                entity: entity.id(),
                model: transform.matrix(),
                epoch: session_epoch,
            };
            #[cfg(feature = "2d")]
            source.flat(&mut draws, &mut images);
            #[cfg(feature = "3d")]
            source.meshes(&mut draws, &mut images);
        }
        draws.retain(|d| !d.vertices.is_empty() && d.vertices.iter().all(|v| v.point.is_finite()));
        let keys: BTreeSet<_> = draws.iter().filter_map(|d| d.key.clone()).collect();
        let ids: BTreeMap<_, _> = keys.into_iter().zip(1..=u32::MAX).collect();
        for draw in &mut draws {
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
            let mut paths = BTreeMap::new();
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
            a.flat()
                .cmp(&b.flat())
                .then_with(|| a.key.cmp(&b.key))
                .then(a.entity.cmp(&b.entity))
        });
        Self { draws, ids }
    }
    pub fn ids(&self) -> &BTreeMap<SomEntityKey, u32> {
        &self.ids
    }
}
