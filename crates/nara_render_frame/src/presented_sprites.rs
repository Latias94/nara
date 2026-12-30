use crate::presented_targets::PresentedTargets;

use nara_core::Vec2;
use nara_ecs::{Entity, Resource, bevy_ecs::entity::Entities};

use crate::{RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId};

/// Coordinates to sample within a previously submitted sprite target.
#[derive(Clone, Copy, Debug)]
pub enum SpritePickPosition2d {
    /// Pixels in the view's scene raster.
    Raster(Vec2),
    /// Pixels in the final output, including any canvas scaling and bars.
    Target(Vec2),
}

/// A successful intersection with submitted 2D geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentedSpriteHit2d {
    pub entity: Entity,
    pub camera: Entity,
    pub view: RenderViewId,
    pub screen_position: Vec2,
    pub world_position: Vec2,
}

/// A renderer's immutable pick geometry for one successful presentation.
pub trait PresentedSpriteGeometry2d: Send + Sync + 'static {
    fn is_live(&self) -> bool;

    fn pick(
        &self,
        view: RenderViewId,
        position: SpritePickPosition2d,
        entities: &Entities,
    ) -> Option<PresentedSpriteHit2d> {
        self.pick_filtered(view, position, &|entity| entities.contains_spawned(entity))
    }

    /// Traverse front to back, continuing past candidates rejected by the caller.
    fn pick_filtered(
        &self,
        view: RenderViewId,
        position: SpritePickPosition2d,
        eligible: &dyn Fn(Entity) -> bool,
    ) -> Option<PresentedSpriteHit2d>;
}

struct SpriteSnapshot {
    stamp: RenderPresentationStamp,
    geometry: Box<dyn PresentedSpriteGeometry2d>,
}

/// Read-only sprite picking through the geometry of a matching presentation.
#[derive(Default, Resource)]
pub struct PresentedSpritePicks2d(PresentedTargets<SpriteSnapshot>);

impl PresentedSpritePicks2d {
    /// Publishes geometry for a successfully submitted and presented target.
    pub fn publish(
        &self,
        frame: &RenderFramePacket,
        geometry: Option<Box<dyn PresentedSpriteGeometry2d>>,
    ) {
        self.0.publish(
            frame.presentation_stamp().submission_id,
            frame.presentation_target(),
            geometry.map(|geometry| SpriteSnapshot {
                stamp: frame.presentation_stamp(),
                geometry,
            }),
            |entry| entry.geometry.is_live(),
        );
    }
    pub fn invalidate(&self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        self.0.invalidate(target, stamp, |entry| entry.stamp);
    }
    pub fn clear(&self) {
        self.0.clear();
    }

    #[must_use]
    pub fn pick_target_pixel(
        &self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: RenderViewId,
        position: Vec2,
        entities: &Entities,
    ) -> Option<PresentedSpriteHit2d> {
        self.pick_filtered(
            target,
            stamp,
            view,
            SpritePickPosition2d::Target(position),
            entities,
            |_| true,
        )
    }

    #[must_use]
    pub fn pick_raster(
        &self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: RenderViewId,
        position: Vec2,
        entities: &Entities,
    ) -> Option<PresentedSpriteHit2d> {
        self.pick_filtered(
            target,
            stamp,
            view,
            SpritePickPosition2d::Raster(position),
            entities,
            |_| true,
        )
    }

    /// Applies live policy during traversal of the matching submission.
    #[must_use]
    pub fn pick_filtered(
        &self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: RenderViewId,
        position: SpritePickPosition2d,
        entities: &Entities,
        eligible: impl Fn(Entity) -> bool,
    ) -> Option<PresentedSpriteHit2d> {
        let snapshot = self.0.get(target)?;
        if snapshot.stamp != stamp || !snapshot.geometry.is_live() {
            return None;
        }
        let accept = |entity| entities.contains_spawned(entity) && eligible(entity);
        snapshot
            .geometry
            .pick_filtered(view, position, &accept)
            .filter(|hit| accept(hit.entity))
    }
}

#[test]
fn geometry_and_eligibility_can_invalidate_their_snapshot() {
    use std::sync::Arc;
    struct Geometry(Arc<PresentedSpritePicks2d>, Entity);
    impl PresentedSpriteGeometry2d for Geometry {
        fn is_live(&self) -> bool {
            self.0.clear();
            true
        }
        fn pick_filtered(
            &self,
            view: RenderViewId,
            _: SpritePickPosition2d,
            eligible: &dyn Fn(Entity) -> bool,
        ) -> Option<PresentedSpriteHit2d> {
            self.0.clear();
            eligible(self.1).then_some(PresentedSpriteHit2d {
                entity: self.1,
                camera: self.1,
                view,
                screen_position: Vec2::ZERO,
                world_position: Vec2::ZERO,
            })
        }
    }
    impl Drop for Geometry {
        fn drop(&mut self) {
            self.0.clear();
        }
    }
    let mut world = nara_ecs::World::new();
    let entity = world.spawn_empty().id();
    let picks = Arc::new(PresentedSpritePicks2d::default());
    let views = crate::ExtractedViews::default();
    let mut builder = crate::RenderFrameBuilder::new(
        crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(
        crate::RenderImagePacket::new(
            crate::RenderImage2d::allocate_handle().unwrap(),
            crate::Extent2d::new(4, 4).unwrap(),
        )
        .unwrap(),
    );
    let frame = builder.build().unwrap();
    let packet = &frame.packets()[0];
    let view = RenderViewId::try_acquire().unwrap();
    let target = packet.target().logical_id();
    let publish = || picks.publish(packet, Some(Box::new(Geometry(picks.clone(), entity))));
    publish();
    let hit = picks.pick_filtered(
        target,
        packet.presentation_stamp(),
        view,
        SpritePickPosition2d::Raster(Vec2::ZERO),
        world.entities(),
        |_| {
            picks.invalidate(target, None);
            true
        },
    );
    assert_eq!(hit.unwrap().entity, entity);
    publish();
    picks.clear();
}
