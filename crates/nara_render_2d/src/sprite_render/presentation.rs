use std::{
    collections::HashMap,
    ops::Range,
    sync::{RwLock, Weak},
};

use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, Resource, bevy_ecs::entity::Entities};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImageRegistration, RenderPresentationStamp,
    RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d, WorldCanvasFrame,
    viewport_physical_to_clip,
};

use crate::{
    mesh_picking,
    mesh2d::{Mesh2dAsset, skin::SkinPalette},
    picking::{PointerPickEvent2d, in_viewport},
};
use nara_render_data::RenderLayers;

use super::{
    QueuedSpriteItem,
    clip::{ClipEntry, ViewClip},
};

/// Original batch and instance position, including instances omitted from picking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DrawPosition(pub(crate) usize, pub(crate) usize);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PickQuad2d {
    pub(crate) position: DrawPosition,
    entity: Entity,
    center: Vec2,
    x: Vec2,
    y: Vec2,
}

impl PickQuad2d {
    pub(crate) fn from_item(item: &QueuedSpriteItem, position: DrawPosition) -> Self {
        Self {
            position,
            entity: item.entity,
            center: item.instance.center,
            x: item.instance.x_axis,
            y: item.instance.y_axis,
        }
    }

    fn contains(&self, clip: Vec2) -> bool {
        let x = self.x.as_dvec2();
        let y = self.y.as_dvec2();
        let determinant = x.perp_dot(y).abs();
        let point = clip.as_dvec2() - self.center.as_dvec2();
        determinant.is_finite()
            && determinant > 0.0
            && point.perp_dot(y).abs() <= determinant
            && x.perp_dot(point).abs() <= determinant
    }
}

pub(crate) struct PickMesh2d {
    pub(crate) entity: Entity,
    pub(crate) geometry: Mesh2dAsset,
    pub(crate) affine: Affine2,
    pub(crate) layers: RenderLayers,
    pub(crate) palette: Option<SkinPalette>,
}

pub(crate) enum PresentedPick2d {
    Quad(PickQuad2d),
    Mesh(PickMesh2d),
}

impl PresentedPick2d {
    fn entity(&self) -> Entity {
        match self {
            Self::Quad(quad) => quad.entity,
            Self::Mesh(mesh) => mesh.entity,
        }
    }

    fn contains(&self, clip: Vec2, mapping: ViewMapping2d, layers: RenderLayers) -> bool {
        match self {
            Self::Quad(quad) => quad.contains(clip),
            Self::Mesh(mesh) => {
                let affine = Affine2::from_cols(
                    mapping.world_vector_to_clip(mesh.affine.matrix2.x_axis),
                    mapping.world_vector_to_clip(mesh.affine.matrix2.y_axis),
                    mapping.world_to_clip(mesh.affine.translation),
                );
                layers.intersects(mesh.layers)
                    && mesh_picking::hit(&mesh.geometry, affine, clip, mesh.palette.as_deref())
            }
        }
    }
}

struct PresentedView {
    view: ExtractedView,
    layers: RenderLayers,
    draws: PresentedDraws2d,
}

#[derive(Default)]
pub(crate) struct PresentedDraws2d {
    pub(crate) geometry: Vec<PresentedPick2d>,
    pub(crate) masks: Vec<ClipEntry>,
    pub(crate) clipped_runs: Vec<(Range<usize>, ViewClip)>,
}

impl PresentedDraws2d {
    fn topmost(&self, pixel: Vec2, matches: impl Fn(&PresentedPick2d) -> bool) -> Option<Entity> {
        if self.clipped_runs.is_empty() {
            return self
                .geometry
                .iter()
                .rev()
                .find(|pick| matches(pick))
                .map(PresentedPick2d::entity);
        }
        self.clipped_runs.iter().rev().find_map(|(range, clip)| {
            if !clip.contains(pixel, &self.masks) {
                return None;
            }
            self.geometry[range.clone()]
                .iter()
                .rev()
                .find(|pick| matches(pick))
                .map(PresentedPick2d::entity)
        })
    }
}

pub(crate) type PickLiveness = dyn Fn() -> bool + Send + Sync;

pub(crate) struct PresentedTarget2d {
    stamp: RenderPresentationStamp,
    registration: Option<RenderImageRegistration>,
    producer_live: Option<Weak<PickLiveness>>,
    canvas: Option<WorldCanvasFrame>,
    views: HashMap<RenderViewId, PresentedView>,
}

impl PresentedTarget2d {
    pub(crate) fn capture(frame: &RenderFramePacket) -> Self {
        let first = frame
            .views()
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let views = frame.views()[first..]
            .iter()
            .filter(|view| view.mapping_2d().is_some())
            .map(|&view| {
                (
                    view.id,
                    PresentedView {
                        view,
                        layers: RenderLayers::default(),
                        draws: PresentedDraws2d::default(),
                    },
                )
            })
            .collect();
        Self {
            stamp: frame.presentation_stamp(),
            registration: frame.image_registration().cloned(),
            producer_live: None,
            canvas: frame.world_canvas(),
            views,
        }
    }

    pub(crate) fn pick_list(
        &mut self,
        view: RenderViewId,
        layers: RenderLayers,
    ) -> Option<&mut PresentedDraws2d> {
        let presented = self.views.get_mut(&view)?;
        presented.layers = layers;
        Some(&mut presented.draws)
    }

    pub(crate) fn set_producer_live(&mut self, live: Weak<PickLiveness>) {
        self.producer_live = Some(live);
    }
}

#[derive(Default, Resource)]
pub(crate) struct PresentedSpritePicks2d(RwLock<HashMap<RenderTarget, PresentedTarget2d>>);

impl PresentedSpritePicks2d {
    pub(crate) fn publish(&self, frame: &RenderFramePacket, capture: Option<PresentedTarget2d>) {
        let Ok(mut targets) = self.0.write() else {
            return;
        };
        targets.retain(|_, value| value.is_live());
        let target = frame.target().logical_id();
        if let Some(capture) = capture {
            targets.insert(target, capture);
        } else {
            targets.remove(&target);
        }
    }

    pub(crate) fn invalidate(&self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        if let Ok(mut targets) = self.0.write()
            && stamp.is_none_or(|stamp| {
                targets
                    .get(&target)
                    .is_some_and(|entry| entry.stamp == stamp)
            })
        {
            targets.remove(&target);
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut targets) = self.0.write() {
            targets.clear();
        }
    }

    pub(crate) fn pick_target_pixel(
        &self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: RenderViewId,
        position: Vec2,
        entities: &Entities,
    ) -> Option<PointerPickEvent2d> {
        let targets = self.0.read().ok()?;
        let presented = targets.get(&target).filter(|entry| entry.matches(stamp))?;
        let raster_position = if let Some(canvas) = presented.canvas {
            let mapping = canvas.mapping();
            let logical = position / mapping.pixels_per_point();
            Vec2::from_array(mapping.panel_to_target(logical.to_array())?)
        } else {
            position
        };
        presented.pick(view, raster_position, position, entities)
    }

    #[cfg(feature = "picking-input")]
    pub(crate) fn pick_raster(
        &self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: RenderViewId,
        screen_position: Vec2,
        entities: &Entities,
    ) -> Option<PointerPickEvent2d> {
        let targets = self.0.read().ok()?;
        let target = targets
            .get(&target)
            .filter(|target| target.matches(stamp))?;
        target.pick(view, screen_position, screen_position, entities)
    }
}

impl PresentedTarget2d {
    fn is_live(&self) -> bool {
        self.registration
            .as_ref()
            .is_none_or(RenderImageRegistration::is_live)
            && self
                .producer_live
                .as_ref()
                .is_none_or(|live| live.upgrade().is_some_and(|live| live()))
    }

    fn matches(&self, stamp: RenderPresentationStamp) -> bool {
        self.stamp == stamp && self.is_live()
    }

    fn pick(
        &self,
        view: RenderViewId,
        raster_position: Vec2,
        screen_position: Vec2,
        entities: &Entities,
    ) -> Option<PointerPickEvent2d> {
        let presented = self.views.get(&view)?;
        in_viewport(&presented.view, raster_position)?;
        let clip = viewport_physical_to_clip(presented.view.viewport, raster_position)?;
        let mapping = presented.view.mapping_2d()?;
        let world_position = mapping.clip_to_world(clip);
        let pixel_center = raster_position.floor() + Vec2::splat(0.5);
        let entity = presented.draws.topmost(pixel_center, |pick| {
            entities.contains(pick.entity()) && pick.contains(clip, mapping, presented.layers)
        })?;
        Some(PointerPickEvent2d {
            entity,
            camera: presented.view.camera_entity,
            view,
            screen_position,
            world_position,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sprite_render/presentation/tests.rs"]
mod tests;
