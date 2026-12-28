use std::collections::HashMap;

use super::super::{CaptureRequest, cache::IblCache, capture::CaptureKey};
use nara_core::Vec3;
use nara_ecs::{Allow, CachedQuery, Disabled, Entity, EntityRef, World};
use nara_render_data_3d::{ReflectionCapture3d, ReflectionCaptureMode};
use nara_scene::{
    WorldOriginOffset3d, components::ReflectionProbe3dSource, spatial::is_origin_exempt,
};

use super::ReflectionProbe3d;

/// A capture request and the frame basis for positions in its probe's origin domain.
/// Cached request positions use absolute coordinates for movable probes and local coordinates
/// for exempt probes, so both pending faces and completed parallax retain the same domain.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct ProbeCapture {
    request: CaptureRequest,
    basis: WorldOriginOffset3d,
}

impl ProbeCapture {
    pub(super) fn new(
        world: &World,
        entity: Entity,
        origin: Vec3,
        settings: Option<&ReflectionCapture3d>,
    ) -> Option<Self> {
        let settings = *settings?;
        if settings.mode == ReflectionCaptureMode::Static {
            return None;
        }
        let basis = if is_origin_exempt(world, entity) {
            WorldOriginOffset3d::default()
        } else {
            world
                .get_resource::<WorldOriginOffset3d>()
                .copied()
                .unwrap_or_default()
        };
        let request = CaptureRequest::try_new(
            (world.id(), entity),
            basis.local_to_world_f64(origin),
            settings,
        )
        .ok()?;
        Some(Self { request, basis })
    }

    /// Returns the request whose position is expressed in this probe's origin domain.
    pub(in crate::gpu) const fn request(self) -> CaptureRequest {
        self.request
    }

    /// Converts a position from a locked request or a completed capture to the current frame.
    pub(in crate::gpu) fn local_origin(self, origin: [f64; 3]) -> Vec3 {
        self.basis.world_f64_to_local(origin)
    }
}

#[derive(Default)]
pub(super) struct CaptureDomains {
    probes: CachedQuery<(EntityRef<'static>, &'static ReflectionCapture3d), Allow<Disabled>>,
    previous: HashMap<CaptureKey, bool>,
    current: HashMap<CaptureKey, bool>,
}

impl CaptureDomains {
    pub(super) fn sync(&mut self, world: &World, cache: Option<&mut IblCache>) {
        self.current.clear();
        self.current.extend(
            self.probes
                .iter(world)
                .filter(|(entity, capture)| {
                    (entity.contains::<ReflectionProbe3d>()
                        || entity.contains::<ReflectionProbe3dSource>())
                        && capture.mode != ReflectionCaptureMode::Static
                        && capture.validate().is_ok()
                })
                .map(|(entity, _)| {
                    (
                        (world.id(), entity.id()),
                        is_origin_exempt(world, entity.id()),
                    )
                }),
        );
        if let Some(cache) = cache {
            cache.prune_captures(
                |&(owner, entity)| owner == world.id() && world.get_entity(entity).is_ok(),
                |key| {
                    self.current
                        .get(&key)
                        .is_some_and(|domain| self.previous.get(&key) == Some(domain))
                },
            );
        }
        std::mem::swap(&mut self.previous, &mut self.current);
    }
}
