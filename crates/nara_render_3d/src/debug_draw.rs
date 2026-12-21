//! World-space overlays for 3D lighting and skeletal poses.

use nara_animation::MeshSkin3d;
use nara_core::{Color, Ray3d, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::entity::EntityHashSet};
use nara_render_core::DebugDraw3d;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::{DirectionalLight, PointLight, SpotLight};

/// Appends world-space markers for visible 3D lights using their propagated transforms.
///
/// Point lights use three range circles. Spotlights use the outer cone's rim at the radial
/// cutoff and four spokes from the origin. Both markers show the authored range independently
/// of intensity. A positive, finite `directional_length` draws rays for directional lights.
/// Ambient lighting has no world-space geometry.
pub fn lights_3d(draw: &mut DebugDraw3d, world: &World, directional_length: f32, color: Color) {
    let presentation = world.get_resource::<nara_render_data::CameraPresentationPoses3d>();
    let resolve = |entity, global: &GlobalTransform| {
        GlobalTransform::from_affine(
            presentation.map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
        )
    };
    if let Some(mut lights) = world.try_query::<(
        Entity,
        &PointLight,
        &GlobalTransform,
        Option<&InheritedVisibility>,
    )>() {
        for (entity, light, transform, visibility) in lights.iter(world) {
            let transform = resolve(entity, transform);
            if visibility.is_none_or(|visibility| visibility.get())
                && light.range.is_finite()
                && light.range > 0.0
            {
                let axes = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| axis * light.range);
                draw.ellipsoid(transform.translation(), axes, color);
            }
        }
    }
    if let Some(mut lights) = world.try_query::<(
        Entity,
        &SpotLight,
        &GlobalTransform,
        Option<&InheritedVisibility>,
    )>() {
        for (entity, light, transform, visibility) in lights.iter(world) {
            let transform = resolve(entity, transform);
            if visibility.is_none_or(|visibility| visibility.get())
                && light.range.is_finite()
                && light.range > 0.0
                && (0.0..=std::f32::consts::FRAC_PI_2).contains(&light.outer_angle)
                && let Some(ray) = light_ray(&transform)
            {
                spot_cone(draw, ray, light.range, light.outer_angle, color);
            }
        }
    }
    if let Some(mut lights) = world.try_query::<(
        Entity,
        &DirectionalLight,
        &GlobalTransform,
        Option<&InheritedVisibility>,
    )>() {
        for (entity, _, transform, visibility) in lights.iter(world) {
            let transform = resolve(entity, transform);
            if visibility.is_none_or(|visibility| visibility.get())
                && let Some(ray) = light_ray(&transform)
            {
                draw.ray(ray, directional_length, color);
            }
        }
    }
}

fn light_ray(transform: &GlobalTransform) -> Option<Ray3d> {
    Ray3d::new(
        transform.translation(),
        transform.affine().transform_vector3(Vec3::NEG_Z),
    )
}

fn spot_cone(draw: &mut DebugDraw3d, ray: Ray3d, range: f32, angle: f32, color: Color) {
    let (sin, cos) = angle.sin_cos();
    let radius = range * sin;
    if radius == 0.0 {
        draw.ray(ray, range, color);
        return;
    }
    let center = ray.point_at(range * cos.max(0.0));
    let (x, y) = ray.direction().any_orthonormal_pair();
    let (x, y) = (x * radius, y * radius);
    draw.ellipse(center, x, y, color);
    for side in [x, y, -x, -y] {
        draw.line(ray.origin(), center + side, color);
    }
}

/// Draws the visible mesh skins’ parent-to-joint segments once per joint.
pub fn skeletons(draw: &mut DebugDraw3d, world: &World) {
    let Some(mut meshes) = world.try_query::<(&MeshSkin3d, Option<&InheritedVisibility>)>() else {
        return;
    };
    let color = Color::rgb(0.92, 0.55, 1.0);
    let mut drawn = EntityHashSet::default();
    for (skin, _) in meshes
        .iter(world)
        .filter(|(_, visibility)| visibility.is_none_or(|visibility| visibility.get()))
    {
        for (&joint, bone) in skin.joints().iter().zip(skin.skeleton().joints()) {
            let Some(parent) = bone
                .parent
                .and_then(|parent| skin.joints().get(parent as usize))
            else {
                continue;
            };
            if let (Some(start), Some(end)) = (
                world.get::<GlobalTransform>(*parent),
                world.get::<GlobalTransform>(joint),
            ) && drawn.insert(joint)
            {
                let presentation =
                    world.get_resource::<nara_render_data::CameraPresentationPoses3d>();
                let start = presentation
                    .map_or_else(|| start.affine(), |poses| poses.resolve(*parent, start));
                let end =
                    presentation.map_or_else(|| end.affine(), |poses| poses.resolve(joint, end));
                draw.line(start.translation.into(), end.translation.into(), color);
            }
        }
    }
}
