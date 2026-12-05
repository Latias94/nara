//! Geometry-based picking for sprites using the same layer and painter order as drawing.

use nara_core::Vec2;
use nara_ecs::{
    Component, Entity, With, World,
    bevy_ecs::{self, message::Message},
};
use nara_render_core::{ExtractedView, RenderLayers, RenderViewId};
use nara_scene::spatial::{ChildOf, Children, GlobalTransform2d, InheritedVisibility};

use crate::{
    camera::CameraLayers2d,
    sprite::{PainterOrder, Sprite},
};

/// Includes a sprite in point and pointer pick queries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component)]
pub struct Pickable2d;

/// An orthographic pick through a single point on the 2D world plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayPick2d {
    pub world_position: Vec2,
    pub layers: RenderLayers,
}

impl RayPick2d {
    #[must_use]
    pub fn cast(self, world: &World) -> Option<Entity> {
        pick_2d(world, self.world_position, self.layers)
    }

    /// Tests a point in the resolved view's target raster pixels. The camera's captured
    /// projection and layers are used, including zoom and camera rig effects.
    #[must_use]
    pub fn pick_pointer(
        world: &World,
        view: &ExtractedView,
        screen_position: Vec2,
    ) -> Option<PointerPickEvent2d> {
        let viewport = view.viewport;
        let x = f64::from(screen_position.x) - f64::from(viewport.physical_x);
        let y = f64::from(screen_position.y) - f64::from(viewport.physical_y);
        if !(0.0..f64::from(viewport.physical_width)).contains(&x)
            || !(0.0..f64::from(viewport.physical_height)).contains(&y)
        {
            return None;
        }
        let world_position = view.viewport_to_world(screen_position)?;
        let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
            world.get::<RenderLayers>(entity).copied()
        });
        let entity = Self {
            world_position,
            layers,
        }
        .cast(world)?;
        Some(PointerPickEvent2d {
            entity,
            camera: view.camera_entity,
            view: view.id,
            screen_position,
            world_position,
        })
    }
}

/// Result of a successful pointer pick. Input handlers can publish it as a message registered by
/// the sprite render plugin.
#[derive(Debug, Clone, Copy, PartialEq, Message)]
pub struct PointerPickEvent2d {
    pub entity: Entity,
    pub camera: Entity,
    pub view: RenderViewId,
    pub screen_position: Vec2,
    pub world_position: Vec2,
}

/// Returns the topmost visible [`Pickable2d`] sprite containing a world point in its quad.
/// Use after spatial propagation to query the completed transforms and inherited visibility.
#[must_use]
pub fn pick_2d(world: &World, world_position: Vec2, layers: RenderLayers) -> Option<Entity> {
    if !world_position.is_finite() || layers.is_empty() {
        return None;
    }
    let mut sprites = world.try_query_filtered::<(
        Entity,
        &Sprite,
        &GlobalTransform2d,
        Option<&InheritedVisibility>,
    ), With<Pickable2d>>()?;
    sprites
        .iter(world)
        .filter_map(|(entity, sprite, global, visibility)| {
            if visibility.is_some_and(|visibility| !visibility.get())
                || !layers.intersects(
                    world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default(),
                )
                || !global.z().is_finite()
                || !contains(sprite, global, world_position)
            {
                return None;
            }
            Some((
                entity,
                PainterOrder {
                    layer: sprite.layer,
                    z: global.z(),
                    sort_key: sprite.sort_key,
                    sort_y: sprite.world_sort_y(global),
                },
            ))
        })
        .max_by(|(left, left_order), (right, right_order)| {
            left_order.cmp(right_order).then_with(|| {
                hierarchy_order(world, *left)
                    .cmp(&hierarchy_order(world, *right))
                    .then_with(|| left.index_u32().cmp(&right.index_u32()))
            })
        })
        .map(|(entity, _)| entity)
}

fn contains(sprite: &Sprite, global: &GlobalTransform2d, world_position: Vec2) -> bool {
    let affine = global.affine();
    let determinant = affine.matrix2.determinant();
    let half_size = sprite.size.abs() * 0.5;
    if !half_size.is_finite()
        || half_size.min_element() <= 0.0
        || !determinant.is_finite()
        || determinant == 0.0
    {
        return false;
    }
    let relative =
        affine.matrix2.inverse() * (world_position - affine.translation) - sprite.local_center();
    relative.abs().cmple(half_size).all()
}

fn hierarchy_order(world: &World, mut entity: Entity) -> (u32, Vec<usize>) {
    let initial = entity.index_u32();
    let mut path = Vec::new();
    while let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) {
        let Some(index) = world
            .get::<Children>(parent)
            .and_then(|children| children.iter().position(|child| *child == entity))
        else {
            break;
        };
        path.push(index);
        entity = parent;
        if path.len() >= world.entities().len() as usize {
            return (initial, Vec::new());
        }
    }
    path.reverse();
    (entity.index_u32(), path)
}
