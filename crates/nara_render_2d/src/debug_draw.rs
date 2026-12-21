//! World-space overlays for 2D lighting.

use nara_core::Color;
use nara_ecs::World;
use nara_render_core::DebugDraw2d;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::lighting::{PointLight2d, SpotLight2d, valid_light_range};

/// Appends influence circles and cones for visible 2D point lights and enabled spotlights.
/// The world-space radius is independent of transform scale and light intensity.
pub fn lights_2d(draw: &mut DebugDraw2d, world: &World, color: Color) {
    if let Some(mut lights) =
        world.try_query::<(&PointLight2d, &GlobalTransform, &InheritedVisibility)>()
    {
        for (light, transform, visibility) in lights.iter(world) {
            let position = transform.translation().truncate();
            if visibility.get() && valid_light_range(position, light.radius) {
                draw.circle(position, light.radius, color);
            }
        }
    }
    if let Some(mut lights) =
        world.try_query::<(&SpotLight2d, &GlobalTransform, &InheritedVisibility)>()
    {
        for (light, transform, visibility) in lights.iter(world) {
            if visibility.get() {
                light.outline(transform, |from, to| draw.line(from, to, color));
            }
        }
    }
}
