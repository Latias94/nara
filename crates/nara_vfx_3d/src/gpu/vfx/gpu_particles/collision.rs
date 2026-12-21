use std::collections::HashMap;

use nara_core::Mat4;
use nara_ecs::{Entity, World};
use nara_render_3d::{Camera3d, CameraCut3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    RenderFramePacket, RenderFrameSourceGeneration, RenderPresentationStamp, RenderTarget,
    RenderViewId, ViewportRect, gpu::GpuAllocation,
};
use nara_render_data::RenderLayers;

use crate::vfx::gpu_origin::ParticleOrigin;

use super::Emitter;

#[derive(Clone, Copy)]
pub(super) struct ParticleCamera {
    pub clip: Mat4,
    pub viewport: ViewportRect,
    pub origin: [f64; 3],
}

impl ParticleCamera {
    pub fn new(view: &RenderFeature3dView<'_>) -> Self {
        Self {
            clip: view.raster_relative_world_to_clip,
            viewport: view.viewport,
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

impl CollisionCameras {
    pub fn extract(&mut self, world: &World, frames: &[&RenderFramePacket], emitters: &[Emitter]) {
        self.0.clear();
        for emitter in emitters {
            if let Some(camera) = emitter.settings.collision_camera
                && let Ok(entity) = world.get_entity(camera)
            {
                let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
                if emitter.layers.intersects(layers) {
                    self.0.entry(camera).or_insert_with(|| {
                        let origin = ParticleOrigin::capture(world, camera);
                        CollisionCamera {
                            identity: CameraIdentity {
                                layers,
                                cut: entity
                                    .get::<Camera3d>()
                                    .and_then(|camera| camera.history_cut)
                                    .into_iter()
                                    .chain(entity.get::<CameraCut3d>().copied())
                                    .map(CameraCut3d::revision)
                                    .max(),
                                exempt: origin.exempt,
                            },
                            origin,
                            source: None,
                        }
                    });
                }
            }
        }
        for frame in frames {
            for view in frame.views() {
                if let Some(camera) = self.0.get_mut(&view.camera_entity)
                    && view.mapping_3d().is_some()
                    && camera.source.is_none_or(|source| view.id < source.view)
                {
                    camera.source = Some(Source::new(frame, view.id));
                }
            }
        }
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
        (sample.identity == camera.identity
            && emitter.layers.intersects(sample.identity.layers)
            && camera.source.is_none_or(|source| source == sample.source))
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
    ) {
        let entity = view.view.camera_entity;
        let source = Source::new(context.frame_packet(), view.view.id);
        let Some(camera) = self
            .0
            .get(&entity)
            .filter(|camera| camera.source == Some(source))
        else {
            return;
        };
        let frames = depths.0.entry(entity).or_default();
        let input = depth.texture();
        let extent = input.size();
        let texture = frames
            .spare
            .take()
            .map(|sample| sample.texture)
            .filter(|depth| depth.view.texture().size() == extent)
            .unwrap_or_else(|| {
                let texture = context.create_texture(&wgpu::TextureDescriptor {
                    label: Some("nara_particle_collision_depth"),
                    size: extent,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: input.format(),
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                });
                CollisionTexture {
                    view: texture.create_view(&Default::default()),
                    allocation: GpuAllocation::default(),
                }
            });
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
    }
}

pub(super) struct CollisionTexture {
    pub view: wgpu::TextureView,
    pub allocation: GpuAllocation,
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
    spare: Option<CollisionSample>,
}

#[derive(Default)]
pub(super) struct CollisionDepths(HashMap<Entity, CollisionFrames>);

impl CollisionDepths {
    pub fn prune(&mut self, cameras: &CollisionCameras) {
        self.0.retain(|entity, _| cameras.0.contains_key(entity));
    }

    pub fn finish(&mut self, target: Option<RenderTarget>, submitted: bool) {
        for frames in self.0.values_mut() {
            let matches = frames
                .pending
                .as_ref()
                .is_some_and(|sample| target.is_none_or(|target| sample.source.target == target));
            if matches && let Some(pending) = frames.pending.take() {
                frames.spare = if submitted {
                    frames.committed.replace(pending)
                } else {
                    Some(pending)
                };
            }
        }
    }

    pub fn retire(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.0.retain(|_, frames| {
            let samples = [
                &mut frames.committed,
                &mut frames.pending,
                &mut frames.spare,
            ];
            for slot in samples {
                if slot
                    .as_ref()
                    .is_some_and(|sample| retired(sample.source.target, sample.stamp))
                {
                    *slot = None;
                }
            }
            frames.committed.is_some() || frames.pending.is_some() || frames.spare.is_some()
        });
    }
}
