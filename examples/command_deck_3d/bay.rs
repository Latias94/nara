use super::*;
use std::f32::consts::{FRAC_PI_2, TAU};

pub fn glow(emission: Vec3) -> StandardMaterial {
    StandardMaterial::matte(Color::rgb(0.04, 0.06, 0.08), 0.28).emissive(emission)
}

struct Kit {
    cube: Mesh3d,
    steel: StandardMaterial,
    carbon: StandardMaterial,
    paint: StandardMaterial,
    ice: StandardMaterial,
    amber: StandardMaterial,
}
impl Kit {
    fn block(&self, world: &mut World, p: Vec3, size: Vec3, mat: &StandardMaterial) {
        self.oriented(world, p, size, Quat::IDENTITY, mat);
    }
    fn oriented(&self, world: &mut World, p: Vec3, size: Vec3, q: Quat, mat: &StandardMaterial) {
        world.spawn((
            self.cube.clone(),
            mat.clone(),
            Transform::from_translation(p)
                .with_scale(size)
                .with_rotation(q),
        ));
    }
}

pub fn build(world: &mut World, feed: RenderImagePacket) -> DemoResult {
    let k = Kit {
        cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
        steel: StandardMaterial::matte(Color::rgb(0.22, 0.29, 0.38), 0.37).metallic(0.58),
        carbon: StandardMaterial::matte(Color::rgb(0.029, 0.049, 0.084), 0.46).metallic(0.42),
        paint: StandardMaterial::matte(Color::rgb(1., 0.38, 0.028), 0.36).metallic(0.24),
        ice: glow(Vec3::new(0.016, 2.25, 4.)),
        amber: glow(Vec3::new(4., 1.15, 0.025)),
    };
    let tile = markings::plate()?;
    let plates = [0.39, 0.53].map(|r| {
        StandardMaterial::matte(Color::WHITE, r)
            .metallic(0.42)
            .base_color_texture(tile.clone())
    });
    for x in 0..8 {
        for z in 0..10 {
            k.block(
                world,
                Vec3::new(x as f32 * 4.25 - 14.875, -0.23, z as f32 * 4. - 18.),
                Vec3::new(4.25, 0.46, 4.),
                &plates[(x + z) % 2],
            );
        }
    }
    k.block(
        world,
        Vec3::new(0., -0.9, 0.),
        Vec3::new(36., 1., 40.),
        &k.carbon,
    );
    for side in [-1., 1.] {
        k.block(
            world,
            Vec3::new(side * 17.46, 4., 0.),
            Vec3::new(1., 8.5, 40.),
            &k.carbon,
        );
        for (y, mat) in [(1.48, &k.steel), (5., &k.steel), (8.36, &k.paint)] {
            k.block(
                world,
                Vec3::new(side * 16.83, y, 0.),
                Vec3::new(0.51, 0.18, 40.),
                mat,
            );
        }
        for j in 0..9 {
            let z = j as f32 * 5. - 20.;
            k.block(
                world,
                Vec3::new(side * 16.53, 4.4, z),
                Vec3::new(0.74, 9.5, 0.39),
                &k.steel,
            );
            k.block(
                world,
                Vec3::new(side * 16.14, 5., z),
                Vec3::new(0.08, 4., 0.14),
                &k.ice,
            );
            k.block(
                world,
                Vec3::new(side * 15.95, 0.04, z + 1.),
                Vec3::new(0.13, 0.09, 1.6),
                &k.amber,
            );
        }
        // Cantilevered crane, alternating diagonal braces and suspended hoist.
        for z in [-7., 12.] {
            let x = side * 14.;
            k.block(
                world,
                Vec3::new(x, 5.6, z),
                Vec3::new(0.78, 11.2, 0.94),
                &k.paint,
            );
            k.block(
                world,
                Vec3::new(x, 2., z),
                Vec3::new(1.25, 4., 1.3),
                &k.carbon,
            );
            for j in 0..7 {
                k.oriented(
                    world,
                    Vec3::new(x, 5. + j as f32 * 0.69, z + 0.48),
                    Vec3::new(0.85, 0.29, 0.06),
                    Quat::from_rotation_z(0.36),
                    &k.carbon,
                );
            }
            for y in [10., 11.45] {
                k.block(
                    world,
                    Vec3::new(side * 11., y, z),
                    Vec3::new(12., 0.28, 0.6),
                    &k.paint,
                );
            }
            for j in 0..8 {
                let angle = if j % 2 == 0 { 0.78 } else { -0.78 };
                k.oriented(
                    world,
                    Vec3::new(side * (5.75 + j as f32 * 1.5), 10.72, z),
                    Vec3::new(2.08, 0.19, 0.35),
                    Quat::from_rotation_z(angle),
                    &k.paint,
                );
            }
            let hook = if z < 0. { 10. } else { 7. } * side;
            k.block(
                world,
                Vec3::new(hook, 9.8, z),
                Vec3::new(1.7, 0.65, 1.15),
                &k.carbon,
            );
            k.block(
                world,
                Vec3::new(hook, 9.43, z),
                Vec3::new(1.25, 0.13, 0.74),
                &k.amber,
            );
            for dx in [-0.36, 0.36] {
                k.block(
                    world,
                    Vec3::new(hook + dx, 8.25, z),
                    Vec3::new(0.05, 2.65, 0.05),
                    &k.steel,
                );
            }
            k.block(
                world,
                Vec3::new(hook, 7., z),
                Vec3::new(1., 0.41, 0.62),
                &k.paint,
            );
        }
    }
    for z in [-19., -15., -11., -7., -3., 3., 7., 11., 15., 19.] {
        k.block(
            world,
            Vec3::new(0., 0.08, z),
            Vec3::new(2.24, 0.16, 3.92),
            &k.carbon,
        );
        for x in [-0.91, 0., 0.91] {
            k.block(
                world,
                Vec3::new(x, 0.19, z),
                Vec3::new(if x == 0. { 0.46 } else { 0.09 }, 0.1, 3.5),
                &k.ice,
            );
        }
    }
    for end in [-1., 1.] {
        for i in 0..12 {
            let x = (i as f32 - 5.5) * 3.;
            k.block(
                world,
                Vec3::new(x, -0.94, end * 20.23),
                Vec3::new(2.85, 1.4, 0.58),
                &k.steel,
            );
            k.block(
                world,
                Vec3::new(x, -0.76, end * 20.54),
                Vec3::new(2.64, 0.67, 0.08),
                &k.carbon,
            );
            k.block(
                world,
                Vec3::new(x, -0.76, end * 20.59),
                Vec3::new(1.48, 0.12, 0.05),
                &k.ice,
            );
        }
    }
    starfield(world)?;
    pods(world)?;
    core(world, &k)?;
    monitor(world, &k, 1., TextureRef::render_target(feed.image()))?;
    let radar = briefing::install(world)?;
    monitor(world, &k, -1., radar)?;
    lighting(world);
    Ok(())
}

fn core(world: &mut World, k: &Kit) -> DemoResult {
    for (y, r, h, mat) in [
        (0.29, 3.06, 0.58, &k.carbon),
        (0.62, 2.89, 0.12, &k.amber),
        (0.86, 2.63, 0.36, &k.steel),
        (1.17, 1.97, 0.38, &k.carbon),
        (3.8, 0.94, 5.4, &k.ice),
        (6.43, 1.96, 0.39, &k.carbon),
        (6.73, 2.37, 0.24, &k.paint),
        (7.04, 2.23, 0.4, &k.steel),
        (7.37, 1.54, 0.24, &k.carbon),
    ] {
        world.spawn((
            Mesh3d::from_mesh(geometry::cylinder(r, h, 64)?),
            mat.clone(),
            Transform::from_xyz(0., y, 0.),
        ));
    }
    for (r, t, mat, heights) in [
        (1.87, 0.12, &k.amber, &[1.42, 6.17][..]),
        (1.26, 0.076, &k.steel, &[2., 2.36, 5.12, 5.48]),
        (2.28, 0.066, &k.ice, &[1., 7.21]),
        (1.57, 0.043, &k.ice, &[3.45, 3.84, 4.23]),
    ] {
        let ring = Mesh3d::from_mesh(geometry::torus(r, t, 64, 10)?);
        for &y in heights {
            world.spawn((ring.clone(), mat.clone(), Transform::from_xyz(0., y, 0.)));
        }
    }
    for i in 0..24 {
        let q = Quat::from_rotation_y(i as f32 * TAU / 24.);
        for y in [1.21, 6.45] {
            k.oriented(
                world,
                q * Vec3::new(0., y, 2.2),
                Vec3::new(0.35, 0.44, 0.56),
                q,
                &k.paint,
            );
        }
        k.oriented(
            world,
            q * Vec3::new(0., 3.8, 1.02),
            Vec3::new(0.11, 5.2, 0.12),
            q,
            &k.carbon,
        );
        if i % 4 == 0 {
            k.oriented(
                world,
                q * Vec3::new(0., 3.8, 1.88),
                Vec3::new(0.36, 5., 0.44),
                q,
                &k.steel,
            );
            k.oriented(
                world,
                q * Vec3::new(0., 3.8, 2.12),
                Vec3::new(0.11, 3.9, 0.06),
                q,
                &k.amber,
            );
        }
    }
    Ok(())
}
fn monitor(world: &mut World, k: &Kit, side: f32, texture: TextureRef) -> DemoResult {
    let p = Vec3::new(side * 5.64, 5.08, -0.4);
    let q = Quat::from_rotation_y(side * -0.22);
    // The monitor belongs to the observation deck layer, including its housing.
    let mut casing = |offset: Vec3, size: Vec3, mat: &StandardMaterial| {
        world.spawn((
            k.cube.clone(),
            mat.clone(),
            DISPLAY,
            Transform::from_translation(p + q * offset)
                .with_rotation(q)
                .with_scale(size),
        ));
    };
    casing(
        Vec3::new(0., -2.54, -0.5),
        Vec3::new(0.51, 5.08, 0.42),
        &k.steel,
    );
    casing(Vec3::NEG_Z * 0.22, Vec3::new(5.53, 3.33, 0.38), &k.carbon);
    casing(Vec3::Y * 1.54, Vec3::new(5.22, 0.06, 0.09), &k.ice);
    for i in 0..5 {
        casing(
            Vec3::new(side * (1.38 + i as f32 * 0.24), -1.54, 0.),
            Vec3::new(0.16, 0.065, 0.08),
            &k.amber,
        );
    }
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(5.12, 2.88))?),
        DISPLAY,
        StandardMaterial::unlit(Color::WHITE).base_color_texture(texture),
        Transform::from_translation(p).with_rotation(q),
    ));
    Ok(())
}
fn lighting(world: &mut World) {
    world.spawn(AmbientLight {
        color: Color::rgb(0.47, 0.67, 1.),
        intensity: 0.52,
    });
    world.spawn((
        DirectionalLight {
            color: Color::rgb(0.64, 0.81, 1.),
            intensity: 3.1,
            shadows_enabled: true,
        },
        Transform::from_xyz(-6., 12., -7.).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    for side in [-1., 1.] {
        for z in [-7., 12.] {
            world.spawn((
                SpotLight {
                    color: Color::rgb(1., 0.57, 0.22),
                    intensity: 245.,
                    range: 22.,
                    inner_angle: 0.28,
                    outer_angle: 0.69,
                    shadows_enabled: true,
                },
                Transform::from_xyz(side * 9., 9.4, z)
                    .looking_at(Vec3::new(side * 5., 0., z - 3.), Vec3::Y),
            ));
        }
        world.spawn((
            flight::Pulse,
            PointLight {
                color: Color::rgb(0.018, 0.74, 1.),
                intensity: 37.,
                range: 11.,
                shadows_enabled: false,
            },
            Transform::from_xyz(0., 2.6, side * 2.68),
        ));
    }
}

fn pods(world: &mut World) -> DemoResult {
    let records: Vec<_> = (0..PODS)
        .map(|i| {
            let side = if i < PODS_PER_SIDE { -1. } else { 1. };
            let z = (i % POD_COLUMNS) as f32 * 0.2 - 19.9;
            let y = (i / POD_COLUMNS % POD_ROWS) as f32 * 0.13 + 1.72;
            MultiMesh3dInstance {
                transform: Affine3A::from_rotation_translation(
                    Quat::from_rotation_y(-FRAC_PI_2 * side),
                    Vec3::new(side * 16.91, y, z),
                ),
                color: pod_color(i, 0., false),
                ..Default::default()
            }
        })
        .collect();
    world.spawn((
        MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::new(0.149, 0.076, 0.08))?,
            MultiMesh3dInstances::new(records)?,
        ),
        StandardMaterial::unlit(Color::WHITE),
        NotShadowCaster,
    ));
    Ok(())
}

fn pod_color(i: usize, t: f32, heatmap: bool) -> Vec4 {
    let phase = (i % POD_COLUMNS) as f32 * 0.061 + (i / POD_COLUMNS) as f32 * 0.072 - t * 2.;
    // Quadrature keeps hue moving even at the crest of the intensity wave.
    let (hue, intensity) = phase.sin_cos();
    let wave = 0.5 + 0.5 * intensity;
    let signal = 0.18 + 1.9 * wave.powi(6);
    let tint = if heatmap {
        Vec3::new(1.7, 0.42 + 0.35 * hue, 0.035)
    } else {
        Vec3::new(0.02, 0.62 + 0.31 * hue, 1.4)
    };
    let gain = 0.26 + (i * 137 % 109) as f32 / 145.;
    (tint * signal * gain).extend(1.)
}

pub fn stream(
    time: Res<VirtualTime>,
    deck: Res<Deck>,
    mut pods: Single<&mut MultiMesh3d>,
    mut next: Local<usize>,
    mut applied: Local<(f32, bool)>,
) -> SystemResult {
    let t = time.elapsed_seconds() as f32;
    let (previous_time, previous_heatmap) = *applied;
    if previous_time == t && previous_heatmap == deck.heatmap {
        return Ok(());
    }
    // Sweep one contiguous bank per tick. Palette changes reach both walls
    // immediately, even when the operator has paused virtual time.
    let range = if previous_heatmap != deck.heatmap {
        0..PODS
    } else {
        *next..*next + PODS_PER_BATCH
    };
    pods.edit_batch(|batch| {
        for i in range.clone() {
            batch.set_color(i, pod_color(i, t, deck.heatmap));
        }
    })?;
    *next = range.end % PODS;
    *applied = (t, deck.heatmap);
    Ok(())
}

// A distant emissive shell keeps the stars fixed in world space across all five views.
fn starfield(world: &mut World) -> DemoResult {
    const W: u32 = 2048;
    const H: u32 = W / 2;
    let offsets: Vec<_> = (0..W)
        .map(|x| 0.09 * (x as f32 * TAU / W as f32 * 3.).sin())
        .collect();
    let mut pixels = Vec::with_capacity((W * H * 4) as usize);
    for y in 0..H {
        let latitude = y as f32 / H as f32;
        for (x, &offset) in offsets.iter().enumerate() {
            let mut seed = (x as u32 + y * W).wrapping_mul(0x85ebca6b);
            seed = (seed ^ (seed >> 16)).wrapping_mul(0xc2b2ae35);
            let band = (latitude - 0.63 - offset).abs();
            let haze = (1. - band * 6.).max(0.).powi(3);
            let star = if seed.is_multiple_of(521) {
                80 + (seed >> 25) as u8
            } else {
                0
            };
            pixels.extend([
                10_u8
                    .saturating_add(star)
                    .saturating_add((haze * 11.) as u8),
                17_u8
                    .saturating_add(star)
                    .saturating_add((haze * 24.) as u8),
                35_u8
                    .saturating_add(star)
                    .saturating_add((haze * 43.) as u8),
                255,
            ]);
        }
    }
    let sky = ImageAsset::new(
        ImageExtent::new(W, H),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )?;
    world.spawn((
        Mesh3d::from_mesh(geometry::sphere(550., 96, 48)?),
        StandardMaterial::unlit(Color::WHITE)
            .double_sided(true)
            .base_color_texture(TextureRef::Image(nara::asset::AssetSlot::inline(sky))),
        NotShadowCaster,
        Transform::default(),
    ));
    Ok(())
}
