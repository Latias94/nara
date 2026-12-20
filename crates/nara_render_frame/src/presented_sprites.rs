use std::{collections::HashMap, sync::RwLock};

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
pub struct PresentedSpritePicks2d(RwLock<HashMap<RenderTarget, SpriteSnapshot>>);

impl PresentedSpritePicks2d {
    /// Publishes geometry for a successfully submitted and presented target.
    pub fn publish(
        &self,
        frame: &RenderFramePacket,
        geometry: Option<Box<dyn PresentedSpriteGeometry2d>>,
    ) {
        let Ok(mut snapshots) = self.0.write() else {
            return;
        };
        snapshots.retain(|_, snapshot| snapshot.geometry.is_live());
        let target = frame.target().logical_id();
        if let Some(geometry) = geometry {
            snapshots.insert(
                target,
                SpriteSnapshot {
                    stamp: frame.presentation_stamp(),
                    geometry,
                },
            );
        } else {
            snapshots.remove(&target);
        }
    }

    pub fn invalidate(&self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        if let Ok(mut snapshots) = self.0.write()
            && stamp.is_none_or(|stamp| {
                snapshots
                    .get(&target)
                    .is_some_and(|snapshot| snapshot.stamp == stamp)
            })
        {
            snapshots.remove(&target);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut snapshots) = self.0.write() {
            snapshots.clear();
        }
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
        let snapshots = self.0.read().ok()?;
        let snapshot = snapshots.get(&target)?;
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
