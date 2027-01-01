//! Terrain-following explorer and walking animation.

use nara::prelude::*;

use crate::DemoResult;

use super::Island;
use super::parts::{Primitives, matte, part, rod};

#[derive(Component)]
pub(super) struct Explorer;

#[derive(Component)]
pub(super) struct ExplorerLeg(f32);

fn explorer_path(seconds: f32) -> (Vec2, f32) {
    let phase = seconds * 0.74;
    let p = Vec2::new(53.5 + phase.sin() * 5.3, 54.5 + (phase * 2.0).sin() * 1.3);
    let tangent = Vec2::new(5.3 * phase.cos(), 2.6 * (phase * 2.0).cos());
    (p, tangent.x.atan2(tangent.y))
}

pub(super) fn spawn_explorer(
    world: &mut World,
    field: &Heightfield3dAsset,
    props: &Primitives,
) -> DemoResult {
    let (start, yaw) = explorer_path(0.0);
    let y = field
        .sample_height(start.x, start.y)
        .ok_or("missing explorer meadow")?;
    let explorer = world
        .spawn((
            Name::new("Coastal ranger"),
            Explorer,
            Transform {
                rotation: Quat::from_rotation_y(yaw),
                ..Transform::from_xyz(start.x, y, start.y)
            },
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.54 },
                radius_falloff: 0.75,
                bend_strength: 0.78,
                wake_strength: 0.0,
                ..Default::default()
            },
        ))
        .id();
    let yellow = matte([0.90, 0.52, 0.07], 0.89);
    let skin = matte([0.41, 0.22, 0.12], 0.84);
    let trousers = matte([0.035, 0.076, 0.088], 0.93);
    let canvas = matte([0.51, 0.321, 0.108], 0.96);
    part(
        world,
        explorer,
        &props.sphere,
        &yellow,
        Vec3::Y * 1.17,
        Vec3::new(0.54, 0.73, 0.34),
    );
    part(
        world,
        explorer,
        &props.sphere,
        &skin,
        Vec3::Y * 1.65,
        Vec3::new(0.28, 0.33, 0.28),
    );
    part(
        world,
        explorer,
        &props.cylinder,
        &canvas,
        Vec3::Y * 1.76,
        Vec3::new(0.60, 0.07, 0.53),
    );
    part(
        world,
        explorer,
        &props.sphere,
        &canvas,
        Vec3::Y * 1.83,
        Vec3::new(0.36, 0.22, 0.34),
    );
    part(
        world,
        explorer,
        &props.sphere,
        &canvas,
        Vec3::new(0.0, 1.24, -0.21),
        Vec3::new(0.41, 0.58, 0.30),
    );
    for side in [-1.0, 1.0] {
        let hip = world
            .spawn((
                ChildOf(explorer),
                ExplorerLeg(side),
                Transform::from_xyz(0.13 * side, 0.92, 0.0),
            ))
            .id();
        part(
            world,
            hip,
            &props.sphere,
            &trousers,
            Vec3::Y * -0.40,
            Vec3::new(0.19, 0.89, 0.17),
        );
        part(
            world,
            hip,
            &props.sphere,
            &trousers,
            Vec3::new(0.0, -0.81, 0.08),
            Vec3::new(0.19, 0.18, 0.33),
        );
        rod(
            world,
            explorer,
            &props.post,
            &skin,
            Vec3::new(side * 0.24, 1.36, 0.0),
            Vec3::new(side * 0.35, 0.91, 0.10),
            0.14,
        );
    }
    Ok(())
}

pub(super) fn animate_explorer(
    time: Res<VirtualTime>,
    island: Res<Island>,
    origin: Res<WorldOriginOffset3d>,
    mut explorer: Query<&mut Transform, nara::ecs::With<Explorer>>,
    mut legs: Query<(&ExplorerLeg, &mut Transform), nara::ecs::Without<Explorer>>,
) {
    let seconds = time.elapsed_seconds() as f32;
    let (p, yaw) = explorer_path(seconds);
    let stride = (seconds * 11.0).sin();
    if let Ok(mut pose) = explorer.single_mut()
        && let Some(y) = island.heightfield.sample_height(p.x, p.y)
    {
        pose.translation =
            island.local_center(&origin) + Vec3::new(p.x, y + 0.045 * stride.abs(), p.y);
        pose.rotation = Quat::from_rotation_y(yaw);
    }
    for (leg, mut pose) in &mut legs {
        pose.rotation = Quat::from_rotation_x(0.49 * leg.0 * stride);
    }
}
