use std::{collections::HashMap, sync::RwLock};

use nara_core::Vec2;
use nara_ecs::{Entity, Resource, bevy_ecs::entity::Entities};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImageRegistration, RenderPresentationStamp,
    RenderTarget, RenderViewId, ViewLoadOp, WorldCanvasFrame, viewport_physical_to_clip,
};

use crate::picking::{PointerPickEvent2d, in_viewport};

use super::QueuedSpriteItem;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PickQuad2d {
    view_index: usize,
    entity: Entity,
    center: Vec2,
    x: Vec2,
    y: Vec2,
}

impl PickQuad2d {
    pub(crate) fn from_item(item: &QueuedSpriteItem) -> Self {
        Self {
            view_index: item.view_index,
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

struct PresentedView {
    view: ExtractedView,
    quads: Vec<PickQuad2d>,
}

pub(crate) struct PresentedTarget2d {
    stamp: RenderPresentationStamp,
    registration: Option<RenderImageRegistration>,
    canvas: Option<WorldCanvasFrame>,
    views: HashMap<RenderViewId, PresentedView>,
}

impl PresentedTarget2d {
    pub(crate) fn capture(frame: &RenderFramePacket, quads: &[PickQuad2d]) -> Self {
        let first = frame
            .views()
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let mut views: HashMap<_, _> = frame.views()[first..]
            .iter()
            .filter(|view| view.mapping_2d().is_some())
            .map(|&view| {
                (
                    view.id,
                    PresentedView {
                        view,
                        quads: Vec::new(),
                    },
                )
            })
            .collect();
        for quad in quads {
            if let Some(index) = frame.local_view_index(quad.view_index)
                && let Some(view) = views.get_mut(&frame.views()[index].id)
            {
                view.quads.push(quad.clone());
            }
        }
        Self {
            stamp: frame.presentation_stamp(),
            registration: frame.image_registration().cloned(),
            canvas: frame.world_canvas(),
            views,
        }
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
        let world_position = presented.view.mapping_2d()?.clip_to_world(clip);
        let entity = presented
            .quads
            .iter()
            .rev()
            .find(|quad| entities.contains(quad.entity) && quad.contains(clip))?
            .entity;
        Some(PointerPickEvent2d {
            entity,
            camera: presented.view.camera_entity,
            view,
            screen_position,
            world_position,
        })
    }
}
