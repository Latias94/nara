use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use nara_asset::model::{MaterialAlphaMode, MeshAsset};
use nara_core::{Affine3A, Vec2};
use nara_ecs::{Entity, Resource, World};
use nara_render_core::{
    PresentedRay3d, RenderFramePacket, RenderImageRegistration, RenderPresentationStamp,
    RenderTarget, RenderViewId, ViewLoadOp, frame::PresentationEpoch,
};
use nara_render_data::RenderLayers;

use super::instances::InstanceTable;

/// Geometry and material state captured for one submitted view.
pub struct PresentedMeshDraw {
    entity: Entity,
    mesh: Arc<MeshAsset>,
    transform: Affine3A,
    layers: RenderLayers,
    alpha: MaterialAlphaMode,
    double_sided: bool,
    fade: f32,
}

impl PresentedMeshDraw {
    pub fn entity(&self) -> Entity {
        self.entity
    }
    pub fn mesh(&self) -> &MeshAsset {
        &self.mesh
    }
    pub fn transform(&self) -> Affine3A {
        self.transform
    }
    pub fn layers(&self) -> RenderLayers {
        self.layers
    }
    pub fn alpha(&self) -> MaterialAlphaMode {
        self.alpha
    }
    pub fn double_sided(&self) -> bool {
        self.double_sided
    }

    pub fn covers_pixel(&self, position: Vec2) -> bool {
        if self.fade == 0.0 {
            return true;
        }
        // Match clip_lod in the mesh shader, including its whole-pixel coordinates.
        let position = position.floor();
        let fract = |value: f32| value - value.floor();
        let noise = fract(52.982_918 * fract(position.dot(Vec2::new(0.067_110_56, 0.005_837_15))));
        (noise < self.fade.abs()) != (self.fade > 0.0)
    }
}

type ViewDraws = HashMap<RenderViewId, Vec<PresentedMeshDraw>>;
type TargetStamp = (RenderTarget, RenderPresentationStamp);

struct TargetMeshes {
    stamp: RenderPresentationStamp,
    views: ViewDraws,
    registration: Option<RenderImageRegistration>,
    epoch: Option<PresentationEpoch>,
}

impl TargetMeshes {
    fn is_live(&self) -> bool {
        self.epoch.as_ref().is_none_or(PresentationEpoch::is_live)
            && self
                .registration
                .as_ref()
                .is_none_or(RenderImageRegistration::is_live)
    }
}

/// Opt-in snapshot of the meshes actually submitted and presented for each live view.
#[derive(Default, Resource)]
pub struct PresentedMeshes3d(RwLock<HashMap<RenderTarget, TargetMeshes>>);

impl PresentedMeshes3d {
    /// Reads the submitted geometry only when the view and presentation stamp are current.
    pub fn with_view<T>(
        &self,
        ray: PresentedRay3d,
        query: impl FnOnce(&[PresentedMeshDraw]) -> T,
    ) -> Option<T> {
        let targets = self.0.read().ok()?;
        let target = targets.get(&ray.target)?;
        if target.stamp != ray.presentation || !target.is_live() {
            return None;
        }
        Some(query(target.views.get(&ray.view)?))
    }

    fn publish(&self, target: RenderTarget, capture: TargetMeshes) {
        let Ok(mut targets) = self.0.write() else {
            return;
        };
        targets.retain(|_, entry| entry.is_live());
        targets.insert(target, capture);
    }
}

#[derive(Default)]
pub(super) struct MeshPresentation {
    enabled: bool,
    recorded: HashMap<TargetStamp, ViewDraws>,
    pending: HashMap<TargetStamp, TargetMeshes>,
}

impl MeshPresentation {
    pub(super) fn set_enabled(&mut self, world: &World) {
        self.enabled = world.contains_resource::<PresentedMeshes3d>();
    }

    pub(super) fn abort_recording(&mut self) {
        self.recorded.clear();
    }

    pub(super) fn record(
        &mut self,
        frame: &RenderFramePacket,
        view: RenderViewId,
        instances: &InstanceTable,
        slots: impl Iterator<Item = usize>,
    ) {
        if !self.enabled {
            return;
        }
        let draws = slots.map(|slot| {
            let draw = &instances.draws[slot];
            PresentedMeshDraw {
                entity: draw.entity,
                mesh: Arc::clone(&draw.mesh.0),
                transform: draw.transform,
                layers: draw.layers,
                alpha: instances.materials.get(draw.material).alpha_mode(),
                double_sided: draw.double_sided,
                fade: instances.data[slot].lod_fade(),
            }
        });
        self.recorded
            .entry(key(frame))
            .or_default()
            .insert(view, draws.collect());
    }

    fn capture(&mut self, frame: &RenderFramePacket) -> TargetMeshes {
        let mut recorded = self.recorded.remove(&key(frame)).unwrap_or_default();
        let views = frame.views();
        let start = views
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let views: ViewDraws = views[start..]
            .iter()
            .filter(|view| view.mapping_3d().is_some())
            .map(|view| (view.id, recorded.remove(&view.id).unwrap_or_default()))
            .collect();
        TargetMeshes {
            stamp: frame.presentation_stamp(),
            views,
            registration: frame.image_registration().cloned(),
            epoch: frame.presentation_epoch().cloned(),
        }
    }

    pub(super) fn window_submitted(&mut self, frame: &RenderFramePacket) {
        if self.enabled {
            let capture = self.capture(frame);
            self.pending.insert(key(frame), capture);
        }
    }

    pub(super) fn discard(&mut self, target: RenderTarget, stamp: RenderPresentationStamp) {
        self.pending.remove(&(target, stamp));
    }

    pub(super) fn present_window(&mut self, world: &World, frame: &RenderFramePacket) {
        let key = key(frame);
        if let Some(capture) = self.pending.remove(&key)
            && let Some(presented) = world.get_resource::<PresentedMeshes3d>()
        {
            presented.publish(key.0, capture);
        }
    }

    pub(super) fn submit_image(&mut self, world: &World, frame: &RenderFramePacket) {
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            let capture = self.capture(frame);
            presented.publish(frame.target().logical_id(), capture);
        }
    }

    pub(super) fn invalidate(
        &mut self,
        world: &World,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        self.pending.retain(|(window, _), _| *window != target);
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>()
            && let Ok(mut targets) = presented.0.write()
            && stamp.is_none_or(|stamp| {
                targets
                    .get(&target)
                    .is_some_and(|entry| entry.stamp == stamp)
            })
        {
            targets.remove(&target);
        }
    }

    pub(super) fn detach(&mut self, world: &World) {
        self.pending.clear();
        self.recorded.clear();
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>()
            && let Ok(mut targets) = presented.0.write()
        {
            targets.clear();
        }
    }
}

fn key(frame: &RenderFramePacket) -> TargetStamp {
    (frame.target().logical_id(), frame.presentation_stamp())
}
