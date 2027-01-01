#[cfg(feature = "physics-2d")]
use super::hierarchy::visible_on;
use super::world::pick_with_translation;
use super::{Pick2dPolicy, PickLocked2d, RayPickHit2d, pick_2d, pick_2d_with_policy};
use nara_core::Vec2;
use nara_ecs::{Entity, World};
use nara_render_2d::camera::parallax;
use nara_render_data::RenderLayers;
use nara_render_frame::{ExtractedView, PresentedSpritePicks2d, RenderViewId};

/// An orthographic pick query through a single point on the 2D world plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayPickQuery2d {
    pub world_position: Vec2,
    pub layers: RenderLayers,
}

impl RayPickQuery2d {
    #[must_use]
    pub fn cast(self, world: &World) -> Option<Entity> {
        pick_2d(world, self.world_position, self.layers)
    }

    /// Casts using an explicit [`Pick2dPolicy`] instead of the world resource or default policy.
    #[must_use]
    pub fn cast_with_policy(self, world: &World, policy: Pick2dPolicy) -> Option<Entity> {
        pick_2d_with_policy(world, self.world_position, self.layers, policy)
    }

    /// Finds the first visible collider containing this point on the selected render layers.
    #[cfg(feature = "physics-2d")]
    #[must_use]
    pub fn cast_colliders(
        self,
        world: &World,
        filter: nara_physics2d::PhysicsQueryFilter2d,
    ) -> Option<Entity> {
        world
            .get_resource::<nara_physics2d::PhysicsWorld2d>()?
            .colliders_at_point(self.world_position, filter)
            .ok()?
            .into_iter()
            .find(|&entity| {
                crate::enabled_entity(world, entity)
                    .is_some_and(|entity| visible_on(self.layers, entity.get(), entity.get()))
            })
    }

    /// Tests a point in the resolved view's target raster pixels. The camera's captured
    /// projection and layers are used, including zoom and camera rig effects.
    #[must_use]
    pub fn pick_pointer(
        world: &World,
        view: &ExtractedView,
        screen_position: Vec2,
    ) -> Option<RayPickHit2d> {
        let policy = world
            .get_resource::<Pick2dPolicy>()
            .copied()
            .unwrap_or_default();
        Self::pick_pointer_with_policy(world, view, screen_position, policy)
    }

    /// Tests a point in the resolved view's target raster pixels under an explicit [`Pick2dPolicy`].
    #[must_use]
    pub fn pick_pointer_with_policy(
        world: &World,
        view: &ExtractedView,
        screen_position: Vec2,
        policy: Pick2dPolicy,
    ) -> Option<RayPickHit2d> {
        let mapping = view.mapping_2d()?;
        in_viewport(view, screen_position)?;
        let world_position = view.viewport_to_world(screen_position)?;
        let layers = RenderLayers::from(view.view_layers);
        let parallax = parallax::enabled(world, view);
        let entity = pick_with_translation(
            world,
            world_position,
            layers,
            |entity| {
                parallax
                    .then(|| parallax::world_placement(world, entity, mapping))
                    .flatten()
            },
            policy,
        )?;
        Some(RayPickHit2d {
            entity,
            camera: view.camera_entity,
            view: view.id,
            screen_position,
            world_position,
        })
    }

    /// Check the capture epoch of an externally retained packet before picking its frozen geometry.
    pub fn try_pick_presented_pointer(
        world: &World,
        target: nara_render_frame::RenderTarget,
        stamp: nara_render_frame::RenderPresentationStamp,
        view: RenderViewId,
        screen_position: Vec2,
        epoch: u64,
    ) -> Result<Option<RayPickHit2d>, crate::PickUnavailable> {
        world
            .get_resource::<crate::OriginHistory>()
            .ok_or(crate::PickUnavailable::MissingPresentation)?
            .validate(target, stamp, view, epoch)?;
        world
            .get_resource::<PresentedSpritePicks2d>()
            .ok_or(crate::PickUnavailable::MissingPresentation)?;
        Ok(Self::pick_presented_pointer(
            world,
            target,
            stamp,
            view,
            screen_position,
        ))
    }

    /// Picks submitted geometry from a successfully rendered 2D view, including an offscreen image.
    /// Tile geometry is frozen at extraction or first observation of a manual packet.
    /// Despawns, disabled entities and pick locks apply in painter order.
    /// Use the physical target and stamp from the render report or image lease, and pass
    /// pixels in the final output, including any canvas scale and letterboxing.
    #[must_use]
    pub fn pick_presented_pointer(
        world: &World,
        target: nara_render_frame::RenderTarget,
        stamp: nara_render_frame::RenderPresentationStamp,
        view: RenderViewId,
        screen_position: Vec2,
    ) -> Option<RayPickHit2d> {
        let policy = world
            .get_resource::<Pick2dPolicy>()
            .copied()
            .unwrap_or_default();
        let eligible = |entity| {
            crate::enabled_entity(world, entity)
                .is_some_and(|e| !policy.skip_locked || !e.contains::<PickLocked2d>())
        };
        let position = nara_render_frame::SpritePickPosition2d::Target(screen_position);
        let sprite = world
            .get_resource::<PresentedSpritePicks2d>()
            .and_then(|picks| {
                picks.pick_filtered(target, stamp, view, position, world.entities(), eligible)
            });
        let history = world.get_resource::<crate::OriginHistory>();
        let mut hit = match history.and_then(|h| h.flat_frame(target, stamp, view)) {
            Some((frame, canvas)) => {
                frame.observe(world);
                frame.pick(canvas, position, policy, sprite, eligible)
            }
            None => sprite,
        }?;
        let current = world
            .get_resource::<nara_scene::WorldOriginOffset3d>()
            .map_or([0.0; 3], |origin| origin.accumulated_offset);
        let shift = match history.map(|h| h.flat_shift(target, stamp, view, current)) {
            Some(Ok(Some(shift))) => shift,
            Some(Err(_)) => return None,
            // Without a capture, only a world that has never rebased has a known zero shift.
            Some(Ok(None)) | None
                if current == [0.0; 3] && history.is_none_or(|h| !h.has_rebased()) =>
            {
                Default::default()
            }
            Some(Ok(None)) | None => return None,
        };
        hit.world_position = shift_point(hit.world_position, shift.for_entity(hit.entity, world));
        hit.world_position.is_finite().then_some(hit)
    }
}

pub(super) fn shift_point(point: Vec2, shift: [f64; 3]) -> Vec2 {
    Vec2::new(
        (f64::from(point.x) + shift[0]) as f32,
        (f64::from(point.y) + shift[1]) as f32,
    )
}

pub(super) fn in_viewport(view: &ExtractedView, screen_position: Vec2) -> Option<()> {
    nara_render_frame::view::viewport_contains_pixel(view.viewport, screen_position).then_some(())
}
