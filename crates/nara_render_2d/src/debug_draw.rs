//! World-space overlays for 2D lighting.

use nara_core::Color;
use nara_ecs::World;
use nara_render_core::DebugDraw2d;
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use crate::lighting::{PointLight2d, SpotLight2d};

/// Appends influence circles and cones for visible 2D point lights and enabled spotlights.
/// The world-space radius is independent of transform scale and light intensity.
pub fn lights_2d(draw: &mut DebugDraw2d, world: &World, color: Color) {
    if let Some(mut lights) =
        world.try_query::<(&PointLight2d, &GlobalTransform2d, &InheritedVisibility)>()
    {
        for (light, transform, visibility) in lights.iter(world) {
            if visibility.get() && light.radius.is_finite() && light.radius > 0.0 {
                draw.circle(transform.translation(), light.radius, color);
            }
        }
    }
    if let Some(mut lights) =
        world.try_query::<(&SpotLight2d, &GlobalTransform2d, &InheritedVisibility)>()
    {
        for (light, transform, visibility) in lights.iter(world) {
            if visibility.get() {
                light.outline(transform, |from, to| draw.line(from, to, color));
            }
        }
    }
}
