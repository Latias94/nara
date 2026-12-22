use std::error::Error;

use nara::{asset::add_asset, prelude::*};

#[derive(Component)]
pub(super) struct Hinge;

pub(super) fn populate(world: &mut World) -> Result<(), Box<dyn Error>> {
    let panel = world.spawn(OriginExempt).id();
    world.spawn((
        Camera2d::default()
            .with_normalized_viewport(
                NormalizedViewport::from_edges(0.75, 0.0, 1.0, 1.0)
                    .ok_or("invalid panel viewport")?,
            )
            .with_viewport_height(720.0)
            .with_viewport_clear(true)
            .with_clear_color(Color::rgb(0.012, 0.024, 0.045))
            .with_order(1),
        ChildOf(panel),
    ));
    for (x, y, width, height, color) in [
        (0.0, 175.0, 278.0, 290.0, [0.021, 0.042, 0.074, 1.0]),
        (0.0, -163.0, 278.0, 320.0, [0.018, 0.029, 0.064, 1.0]),
        (0.0, 320.0, 278.0, 2.0, [0.08, 0.45, 0.55, 1.0]),
        (0.0, 30.0, 278.0, 2.0, [0.08, 0.45, 0.55, 1.0]),
        (0.0, -3.0, 278.0, 2.0, [0.16, 0.30, 0.52, 1.0]),
        (0.0, -323.0, 278.0, 2.0, [0.16, 0.30, 0.52, 1.0]),
        (-92.0, 172.0, 23.0, 48.0, [0.16, 0.26, 0.32, 1.0]),
        (0.0, -285.0, 68.0, 10.0, [0.13, 0.40, 0.56, 1.0]),
    ] {
        plate(world, panel, (x, y), (width, height), color)?;
    }
    for y in [-260.0, -210.0, -160.0, -110.0, -60.0] {
        for x in [-120.0, 120.0] {
            plate(world, panel, (x, y), (12.0, 2.0), [0.055, 0.18, 0.28, 1.0])?;
        }
    }
    ribbon(world, panel)?;
    world.spawn((
        GpuParticleEmitter2d {
            max_particles: 512,
            initial_burst: 42,
            emission_rate: 245.0,
            lifetime_min: 1.15,
            lifetime_max: 1.8,
            speed_min: 95.0,
            speed_max: 205.0,
            direction: Vec2::Y,
            spread_radians: 0.70,
            gravity: Vec2::new(0.0, -44.0),
            tangential_accel: 18.0,
            start_size: 5.5,
            end_size: 1.3,
            start_color: Color::rgba(0.11, 0.85, 1.0, 0.96),
            end_color: Color::rgba(0.50, 0.24, 0.98, 0.3),
            shape: GpuParticleSpawnShape2d::Circle {
                radius: 15.0,
                ring_only: false,
            },
            z_order: 3.0,
            seed: 837,
            ..Default::default()
        },
        Transform::from_xy(0.0, -274.0),
        ChildOf(panel),
    ));
    Ok(())
}

fn plate(
    world: &mut World,
    panel: Entity,
    (x, y): (f32, f32),
    (width, height): (f32, f32),
    rgba: [f32; 4],
) -> Result<(), Box<dyn Error>> {
    let mesh = add_asset(
        world,
        Mesh2dAsset::try_rect(Vec2::new(width, height), rgba)?,
    )?;
    world.spawn((
        Mesh2d::new(mesh),
        Transform::from_xy(x, y),
        RenderOrder2d {
            sub_order: 1.0,
            ..Default::default()
        },
        ChildOf(panel),
    ));
    Ok(())
}

fn ribbon(world: &mut World, panel: Entity) -> Result<(), Box<dyn Error>> {
    const PIVOT: f32 = 78.0;
    let mut vertices = Vec::new();
    let mut weights = Vec::new();
    let mut indices = Vec::new();
    for (column, (x, half_width)) in [
        (0.0, 10.0),
        (21.0, 18.0),
        (57.0, 16.0),
        (PIVOT, 14.0),
        (104.0, 20.0),
        (143.0, 16.0),
        (179.0, 10.0),
        (197.0, 1.0),
    ]
    .into_iter()
    .enumerate()
    {
        let joint = if x < PIVOT {
            SkinWeight2d::rigid(0)
        } else if x > PIVOT {
            SkinWeight2d::rigid(1)
        } else {
            SkinWeight2d {
                joints: [0, 1, 0, 0],
                weights: [0.5, 0.5, 0.0, 0.0],
            }
        };
        for (y, edge) in [(-half_width, 0.18), (half_width, 0.72)] {
            vertices.push(Mesh2dVertex {
                position: Vec2::new(x, y),
                uv: Vec2::new(x / 197.0, if y > 0.0 { 1.0 } else { 0.0 }),
                color: [1.0, edge * (0.66 + x / 640.0), 0.075, 1.0],
            });
            weights.push(joint);
        }
        if column > 0 {
            let start = (2 * column - 2) as u32;
            indices.extend([start, start + 2, start + 1, start + 1, start + 2, start + 3]);
        }
    }
    let mesh = add_asset(world, Mesh2dAsset::new_skinned(vertices, indices, weights)?)?;
    let ribbon = world
        .spawn((
            Mesh2d {
                alpha_mode: AlphaMode::Opaque,
                ..Mesh2d::new(mesh)
            },
            MeshSkin2d::default(),
            Transform::from_xy(-92.0, 172.0),
            RenderOrder2d {
                sub_order: 2.0,
                ..Default::default()
            },
            ChildOf(panel),
        ))
        .id();
    let root = world.spawn((Bone2d::default(), ChildOf(ribbon))).id();
    let elbow = world
        .spawn((
            Hinge,
            Bone2d::new(nara::core::Affine2::from_translation(Vec2::new(
                -PIVOT, 0.0,
            ))),
            Transform::from_xy(PIVOT, 0.0),
            ChildOf(root),
        ))
        .id();
    world.entity_mut(ribbon).insert(Skeleton2d {
        joints: vec![root.into(), elbow.into()],
    });
    Ok(())
}
