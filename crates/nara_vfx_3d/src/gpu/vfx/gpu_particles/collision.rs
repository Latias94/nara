use std::collections::{HashMap, VecDeque};

use nara_core::Mat4;
use nara_ecs::{Entity, World};
use nara_render_3d::{Camera, CameraCut3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::view::CameraViewIdentity;
use nara_render_core::{
    RenderFramePacket, RenderFrameSourceGeneration, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{GpuByteBudget, MeteredAllocation, WgpuRenderError},
};
use nara_render_data::{CameraBinding, RenderLayers};
use nara_scene::spatial::InheritedVisibility;

use crate::vfx::rebase::ParticleOrigin;

use super::Emitter;

#[derive(Clone, Copy)]
pub(super) struct ParticleCamera {
    pub clip: Mat4,
    pub region: nara_render_core::gpu::RegionUniform,
    pub origin: [f64; 3],
}

impl ParticleCamera {
    pub fn new(view: &RenderFeature3dView<'_>) -> Self {
        Self {
            clip: view.raster_relative_world_to_clip,
            region: view.render_region(),
            origin: view.raster_origin().as_dvec3().to_array(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Source {
    view: RenderViewId,
    target: RenderTarget,
    generation: RenderFrameSourceGeneration,
}

impl Source {
    fn new(frame: &RenderFramePacket, view: RenderViewId) -> Self {
        Self {
            view,
            target: frame.temporal_target(),
            generation: frame.source_generation(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CameraIdentity {
    physical: Option<(u64, Option<RenderViewId>)>,
    layers: RenderLayers,
    cut: Option<u64>,
    exempt: bool,
}

struct CollisionCamera {
    identity: CameraIdentity,
    origin: ParticleOrigin,
    source: Option<Source>,
}

#[derive(Default)]
pub(super) struct CollisionCameras(HashMap<Entity, CollisionCamera>);

impl CollisionCamera {
    fn resolve(world: &World, entity: Entity, frames: &[&RenderFramePacket]) -> Option<Self> {
        let physical = world.get::<Camera>(entity);
        let identity = world.get::<CameraViewIdentity<Camera>>(entity);
        if let Some(camera) = physical {
            identity?;
            camera.pbr()?;
            if !camera.is_active(
                world.get::<CameraBinding>(entity),
                world.get::<InheritedVisibility>(entity),
                world.get::<nara_ecs::Disabled>(entity).is_some(),
            ) {
                return None;
            }
        } else if identity.is_some() || !world.entities().contains(entity) {
            // The required identity may survive removal of the physical camera.
            return None;
        }
        let assigned = identity.and_then(CameraViewIdentity::id);
        let mut present = false;
        let matched = frames
            .iter()
            .flat_map(|frame| frame.views().iter().map(move |view| (*frame, view)))
            .filter(|(_, view)| view.camera_entity == entity)
            .inspect(|_| present = true)
            .filter(|(_, view)| {
                view.mapping_3d().is_some() && assigned.is_none_or(|id| id == view.id)
            })
            .min_by_key(|(_, view)| view.id);
        let (source, layers) = match matched {
            Some((frame, view)) => (
                Some(Source::new(frame, view.id)),
                RenderLayers::from_mask(view.view_layers),
            ),
            // Busy destinations may be absent. Only a live physical camera can vouch for its mask.
            None if !present => (None, physical?.render_layers),
            None => return None,
        };
        let origin = ParticleOrigin::capture(world, entity);
        Some(Self {
            identity: CameraIdentity {
                physical: identity.map(|id| (id.incarnation(), assigned)),
                layers,
                cut: physical
                    .and_then(Camera::pbr)
                    .and_then(|pbr| pbr.history_cut)
                    .into_iter()
                    .chain(world.get::<CameraCut3d>(entity).copied())
                    .map(CameraCut3d::revision)
                    .max(),
                exempt: origin.exempt,
            },
            origin,
            source,
        })
    }

    fn accepts(&self, identity: CameraIdentity, source: Source) -> bool {
        identity == self.identity && self.source.is_none_or(|current| current == source)
    }
}

impl CollisionCameras {
    pub fn extract(&mut self, world: &World, frames: &[&RenderFramePacket], emitters: &[Emitter]) {
        self.0.clear();
        for emitter in emitters {
            if let Some(entity) = emitter.settings.collision_camera
                && let std::collections::hash_map::Entry::Vacant(entry) = self.0.entry(entity)
                && let Some(camera) = CollisionCamera::resolve(world, entity, frames)
                && emitter.layers.intersects(camera.identity.layers)
            {
                entry.insert(camera);
            }
        }
    }

    pub fn has_active_camera(&self, emitter: &Emitter) -> bool {
        emitter
            .settings
            .collision_camera
            .and_then(|entity| self.0.get(&entity))
            .is_some_and(|camera| emitter.layers.intersects(camera.identity.layers))
    }

    pub fn previous<'a>(
        &self,
        depths: &'a CollisionDepths,
        emitter: &Emitter,
        global_origin: [f64; 3],
    ) -> Option<(&'a CollisionSample, ParticleCamera)> {
        let entity = emitter.settings.collision_camera?;
        let camera = self.0.get(&entity)?;
        let sample = depths.0.get(&entity)?.committed.as_ref()?;
        (camera.accepts(sample.identity, sample.source)
            && emitter.layers.intersects(sample.identity.layers))
        .then(|| {
            let basis = camera.origin.basis(global_origin);
            let origin = std::array::from_fn(|axis| {
                sample.pose.origin[axis] + (sample.basis[axis] - basis[axis])
            });
            (
                sample,
                ParticleCamera {
                    origin,
                    ..sample.pose
                },
            )
        })
    }

    pub fn capture(
        &self,
        depths: &mut CollisionDepths,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        depth: &wgpu::TextureView,
        pose: ParticleCamera,
        budget: &GpuByteBudget,
    ) -> Result<(), WgpuRenderError> {
        let entity = view.view.camera_entity;
        let source = Source::new(context.frame_packet(), view.view.id);
        let Some(camera) = self
            .0
            .get(&entity)
            .filter(|camera| camera.source == Some(source))
        else {
            return Ok(());
        };
        let frames = depths.0.entry(entity).or_default();
        let input = depth.texture();
        let extent = input.size();
        let texture = loop {
            match frames.spares.pop_front() {
                Some(sample)
                    if sample.texture.view.texture().size() == extent
                        && sample.texture.view.texture().format() == input.format() =>
                {
                    break sample.texture;
                }
                Some(_) => continue,
                None => {
                    let allocation = match context.uploads().create_texture(
                        &wgpu::TextureDescriptor {
                            label: Some("nara_particle_collision_depth"),
                            size: extent,
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: input.format(),
                            usage: wgpu::TextureUsages::COPY_DST
                                | wgpu::TextureUsages::TEXTURE_BINDING,
                            view_formats: &[],
                            texture_binding_view_dimension: None,
                        },
                        Some(budget),
                    ) {
                        Ok(texture) => texture,
                        Err(WgpuRenderError::ByteBudget { .. }) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                    break CollisionTexture {
                        view: allocation
                            .get(context.gpu_context().epoch())?
                            .create_view(&Default::default()),
                        allocation,
                    };
                }
            }
        };
        context.uploads().retain_charge(&texture.allocation);
        context.encoder().copy_texture_to_texture(
            input.as_image_copy(),
            texture.view.texture().as_image_copy(),
            extent,
        );
        frames.pending = Some(CollisionSample {
            texture,
            pose,
            basis: camera.origin.basis(view.temporal.world_origin_offset),
            source,
            stamp: context.frame_packet().presentation_stamp(),
            identity: camera.identity,
        });
        Ok(())
    }
}

pub(super) struct CollisionTexture {
    pub view: wgpu::TextureView,
    pub allocation: MeteredAllocation<wgpu::Texture>,
}

pub(super) struct CollisionSample {
    pub texture: CollisionTexture,
    pose: ParticleCamera,
    basis: [f64; 3],
    source: Source,
    stamp: RenderPresentationStamp,
    identity: CameraIdentity,
}

#[derive(Default)]
struct CollisionFrames {
    committed: Option<CollisionSample>,
    pending: Option<CollisionSample>,
    spares: VecDeque<CollisionSample>,
}

impl CollisionFrames {
    fn push_spare(&mut self, sample: CollisionSample) {
        while self.spares.len() >= 2 {
            self.spares.pop_front();
        }
        self.spares.push_back(sample);
    }
}

#[derive(Default)]
pub(super) struct CollisionDepths(HashMap<Entity, CollisionFrames>);

impl CollisionDepths {
    pub(super) fn release_idle(&mut self) {
        for frames in self.0.values_mut() {
            frames.spares.clear();
            frames.committed = None;
        }
    }
    pub fn resident_bytes(&self) -> u64 {
        self.0
            .values()
            .flat_map(|frames| {
                frames
                    .committed
                    .iter()
                    .chain(&frames.pending)
                    .chain(&frames.spares)
            })
            .map(|sample| sample.texture.allocation.bytes())
            .sum()
    }

    pub fn prune(&mut self, cameras: &CollisionCameras) {
        self.0.retain(|entity, frames| {
            let Some(camera) = cameras.0.get(entity) else {
                return false;
            };
            if frames
                .committed
                .as_ref()
                .is_some_and(|sample| !camera.accepts(sample.identity, sample.source))
                && let Some(stale) = frames.committed.take()
            {
                frames.push_spare(stale);
            }
            true
        });
    }

    pub fn finish(&mut self, target: Option<RenderTarget>, submitted: bool) {
        for frames in self.0.values_mut() {
            let matches = frames
                .pending
                .as_ref()
                .is_some_and(|sample| target.is_none_or(|target| sample.source.target == target));
            if matches && let Some(pending) = frames.pending.take() {
                if submitted {
                    if let Some(previous) = frames.committed.replace(pending) {
                        frames.push_spare(previous);
                    }
                } else {
                    frames.push_spare(pending);
                }
            }
        }
    }

    pub fn retire(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.0.retain(|_, frames| {
            for slot in [&mut frames.committed, &mut frames.pending] {
                if slot
                    .as_ref()
                    .is_some_and(|sample| retired(sample.source.target, sample.stamp))
                {
                    *slot = None;
                }
            }
            frames
                .spares
                .retain(|sample| !retired(sample.source.target, sample.stamp));
            frames.committed.is_some() || frames.pending.is_some() || !frames.spares.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderImage2d, RenderImagePacket,
        build_image_render_frame_packet,
    };

    #[test]
    fn collision_uses_the_frozen_view_mask_without_a_layer_component() {
        let mut world = World::new();
        let layers = RenderLayers::layer(3);
        let camera = Camera::pbr_3d().with_render_layers(layers);
        let entity = world.spawn(camera).id();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap();
        let viewport = nara_render_core::ViewportRect::from_extent(image.extent()).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            entity,
            layers.mask(),
            RenderTarget::Image(image.image()),
            viewport,
            camera.mapping_3d(Mat4::IDENTITY, viewport).unwrap(),
            0,
            Some(nara_core::Color::BLACK),
        ));
        let packet = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            0,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        assert!(world.get::<RenderLayers>(entity).is_none());
        world.get_mut::<Camera>(entity).unwrap().render_layers = RenderLayers::DEFAULT;
        let captured = CollisionCamera::resolve(&world, entity, &[&packet]).unwrap();
        assert_eq!(captured.identity.layers, layers);
        let source = captured.source.unwrap();
        let busy = CollisionCamera::resolve(&world, entity, &[]).unwrap();
        assert!(!busy.accepts(captured.identity, source));
        world.get_mut::<Camera>(entity).unwrap().render_layers = layers;
        assert!(
            CollisionCamera::resolve(&world, entity, &[])
                .unwrap()
                .accepts(captured.identity, source)
        );
    }

    #[test]
    fn busy_collision_camera_retires_on_flat_switch_and_reincarnation() {
        let mut world = World::new();
        let entity = world.spawn(Camera::pbr_3d()).id();
        let original = CollisionCamera::resolve(&world, entity, &[]).unwrap();
        *world.get_mut::<Camera>(entity).unwrap() = Camera::flat_2d();
        assert!(CollisionCamera::resolve(&world, entity, &[]).is_none());
        world.entity_mut(entity).remove::<Camera>();
        assert!(CollisionCamera::resolve(&world, entity, &[]).is_none());
        world.entity_mut(entity).insert(Camera::pbr_3d());
        let replacement = CollisionCamera::resolve(&world, entity, &[]).unwrap();
        assert_ne!(original.identity.physical, replacement.identity.physical);
    }
}
