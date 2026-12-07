use std::{
    collections::HashMap,
    sync::{RwLock, Weak},
};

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

pub(crate) type PickLiveness = dyn Fn() -> bool + Send + Sync;

pub(crate) struct PresentedTarget2d {
    stamp: RenderPresentationStamp,
    registration: Option<RenderImageRegistration>,
    producer_live: Option<Weak<PickLiveness>>,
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
            producer_live: None,
            canvas: frame.world_canvas(),
            views,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Mat3;
    use nara_ecs::World;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderImageTargets, ViewMapping2d, ViewportRect,
    };
    use std::sync::Arc;

    #[test]
    fn registered_image_picks_are_revoked_with_their_producer_epoch() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let camera = world.spawn_empty().id();
        let extent = Extent2d::new(8, 8).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            target,
            viewport,
            ViewMapping2d::orthographic(Mat3::IDENTITY, 8.0, viewport).unwrap(),
            0,
            Some(nara_core::Color::BLACK),
        );
        let mut views = ExtractedViews::default();
        views.push(view);
        let mut targets = RenderImageTargets::default();
        targets.insert(image);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let snapshot = |index, epoch: &Arc<PickLiveness>| {
            let mut builder = RenderFrameBuilder::new(source, index, &views);
            builder.add_image_targets(&targets);
            let frame = builder.build().unwrap();
            let packet = &frame.packets()[0];
            let mut capture = PresentedTarget2d::capture(
                packet,
                &[PickQuad2d {
                    view_index: 0,
                    entity,
                    center: Vec2::ZERO,
                    x: Vec2::X,
                    y: Vec2::Y,
                }],
            );
            let registration = capture.registration.clone().unwrap();
            capture.set_producer_live(Arc::downgrade(epoch));
            let stamp = packet.presentation_stamp();
            (packet.clone(), capture, stamp, registration)
        };
        let picks = PresentedSpritePicks2d::default();
        let pick = |stamp| {
            picks.pick_target_pixel(target, stamp, view.id, Vec2::splat(4.0), world.entities())
        };
        let epoch: Arc<PickLiveness> = Arc::new(|| true);
        let (packet, capture, old_stamp, registration) = snapshot(1, &epoch);
        picks.publish(&packet, Some(capture));
        assert_eq!(pick(old_stamp).unwrap().entity, entity);
        drop(epoch);
        assert!(registration.is_live());
        assert!(pick(old_stamp).is_none());
        let epoch: Arc<PickLiveness> = Arc::new(|| true);
        let (packet, capture, new_stamp, _) = snapshot(2, &epoch);
        picks.publish(&packet, Some(capture));
        assert!(pick(old_stamp).is_none());
        assert_eq!(pick(new_stamp).unwrap().entity, entity);
    }
}
