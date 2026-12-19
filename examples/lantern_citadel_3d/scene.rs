//! The pavilion, carved screens and paper lanterns share a handful of meshes.
use super::*;
use nara::asset::AssetSlot;
use std::f32::consts::TAU;

fn glow(rgb: Vec3) -> StandardMaterial {
    StandardMaterial::matte(Color::rgb(0.055, 0.02, 0.014), 0.42).emissive(rgb)
}
fn radial(angle: f32) -> Vec3 {
    Vec3::new(angle.sin(), 0., angle.cos())
}
fn fraction(i: usize) -> f32 {
    let mut n = (i as u32).wrapping_mul(0x9e3779b9);
    n = (n ^ (n >> 16)).wrapping_mul(0x85ebca6b);
    n = (n ^ (n >> 13)).wrapping_mul(0xc2b2ae35);
    (n ^ (n >> 16)) as f32 / u32::MAX as f32
}

fn backdrop(world: &mut World) -> DemoResult {
    let mut pixels = Vec::with_capacity(1024 * 256 * 4);
    for y in 0..256 {
        let h = 1. - y as f32 / 255.;
        for x in 0..1024 {
            let u = x as f32 * 0.018;
            let ridge = 0.21
                + 0.075 * (u * 1.8).cos()
                + 0.032 * (u * 5.2).sin()
                + 0.011 * (u * 13.).cos()
                + 0.02 * fraction(x);
            let haze = (-5. * h).exp();
            let color = if h < ridge {
                [18, 22, 51, 255]
            } else {
                [
                    (22. + 142. * haze) as u8,
                    (23. + 56. * haze) as u8,
                    (65. + 126. * haze) as u8,
                    255,
                ]
            };
            pixels.extend(color);
        }
    }
    let sky = ImageAsset::new(
        ImageExtent::new(1024, 256),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )?;
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(160., 40.))?),
        StandardMaterial::unlit(Color::WHITE)
            .base_color_texture(TextureRef::Image(AssetSlot::inline(sky))),
        Transform3d::from_xyz(0., 19., -58.),
        NotShadowCaster,
    ));
    Ok(())
}

struct Shrine {
    cube: Mesh3d,
    drum: Mesh3d,
    roof: Mesh3d,
    cedar: StandardMaterial,
    red: StandardMaterial,
    gold: StandardMaterial,
    tile: StandardMaterial,
    pearl: StandardMaterial,
}

fn pose(p: Vec3, size: Vec3) -> Transform3d {
    Transform3d::from_translation(p).with_scale(size)
}

impl Shrine {
    fn new() -> DemoResult<Self> {
        // Swept concave eaves with a thick lip and an octagonal ridge.
        let profile = [
            (0., 0.),
            (1., 0.),
            (1., 0.05),
            (0.71, 0.11),
            (0.43, 0.24),
            (0.17, 0.43),
            (0., 0.57),
        ]
        .map(|(x, y)| Vec2::new(x, y));
        Ok(Self {
            cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            drum: Mesh3d::from_mesh(geometry::cylinder(1., 1., 16)?),
            roof: Mesh3d::from_mesh(geometry::lathe(&profile, 8)?),
            cedar: StandardMaterial::matte(Color::rgb(0.086, 0.018, 0.022), 0.36),
            red: StandardMaterial::matte(Color::rgb(0.52, 0.037, 0.012), 0.27),
            gold: StandardMaterial::metal(Color::rgb(0.94, 0.39, 0.054), 0.29)
                .emissive(Vec3::new(0.24, 0.073, 0.009)),
            tile: StandardMaterial::matte(Color::rgb(0.023, 0.047, 0.11), 0.24).metallic(0.36),
            pearl: glow(Vec3::new(4.5, 1.22, 0.16)),
        })
    }
    fn block(&self, world: &mut World, p: Vec3, size: Vec3, material: &StandardMaterial) {
        world.spawn((self.cube.clone(), material.clone(), pose(p, size)));
    }

    fn tower(&self, world: &mut World, base: Vec3, scale: f32) {
        let floor = |y| base + Vec3::Y * (scale * y);
        let ring = |world: &mut World, y, r, h, mat: &StandardMaterial| {
            world.spawn((
                self.drum.clone(),
                mat.clone(),
                pose(floor(y), Vec3::new(r, h, r) * scale),
            ));
        };
        ring(world, 0., 2.8, 0.65, &self.tile);
        ring(world, 0.39, 2.5, 0.15, &self.gold);
        for level in 0..3 {
            let y = 0.5 + level as f32 * 2.32;
            let r = 1.48 - level as f32 * 0.27;
            ring(world, y + 1., r, 2., &self.pearl);
            for i in 0..24 {
                let p = floor(y + 1.) + radial(i as f32 * TAU / 24.) * r * scale;
                let w = if i % 3 == 0 { 0.16 } else { 0.04 };
                self.block(world, p, Vec3::new(w, 2.1, w) * scale, &self.cedar);
            }
            for h in [0., 0.33, 1.62, 1.93] {
                ring(world, y + h, r + 0.06, 0.085, &self.red);
            }
            let radius = r * 1.86;
            ring(world, y + 1.87, radius * 0.84, 0.24, &self.red);
            ring(world, y + 1.96, radius * 0.95, 0.06, &self.gold);
            world.spawn((
                self.roof.clone(),
                self.tile.clone(),
                pose(floor(y + 2.), Vec3::splat(radius * scale)),
            ));
            for i in 0..8 {
                let a = i as f32 * TAU / 8.;
                let edge = floor(y + 2.04) + radial(a) * radius * scale;
                world.spawn((
                    self.cube.clone(),
                    self.gold.clone(),
                    pose(edge, Vec3::new(0.085, 0.085, 0.72) * scale)
                        .with_rotation(Quat::from_rotation_y(a) * Quat::from_rotation_x(-0.43)),
                ));
                self.block(
                    world,
                    edge - Vec3::Y * 0.25 * scale,
                    Vec3::new(0.13, 0.42, 0.13) * scale,
                    &self.pearl,
                );
            }
        }
        ring(world, 8.2, 0.045, 2., &self.gold);
        for i in 0..5 {
            ring(
                world,
                8.02 + i as f32 * 0.2,
                0.32 - i as f32 * 0.051,
                0.075,
                &self.gold,
            );
        }
    }

    fn gate(&self, world: &mut World, center: Vec3) {
        for sign in [-1., 1.] {
            let post = center + Vec3::X * sign * 2.6;
            self.block(
                world,
                post + Vec3::Y * 2.83,
                Vec3::new(0.42, 5.8, 0.42),
                &self.red,
            );
            for y in [0.38, 4.4, 5.33] {
                self.block(
                    world,
                    post + Vec3::Y * y,
                    Vec3::new(0.58, 0.32, 0.58),
                    &self.tile,
                );
                self.block(
                    world,
                    post + Vec3::Y * (y + 0.19),
                    Vec3::new(0.55, 0.07, 0.55),
                    &self.gold,
                );
            }
            let tip = center + Vec3::new(sign * 3.95, 6.1, 0.);
            world.spawn((
                self.cube.clone(),
                self.tile.clone(),
                pose(tip, Vec3::new(1.82, 0.36, 0.92))
                    .with_rotation(Quat::from_rotation_z(sign * 0.22)),
            ));
            for j in 0..6 {
                let x = sign * (0.21 + j as f32 * 0.37);
                self.block(
                    world,
                    center + Vec3::new(x, 3.88 + x * x * 0.08, 0.),
                    Vec3::new(0.27, 0.045, 0.1),
                    &self.gold,
                );
            }
        }
        for (y, w, h, mat) in [
            (4.53, 7., 0.24, &self.red),
            (5.58, 8.2, 0.38, &self.red),
            (5.92, 6.3, 0.34, &self.tile),
        ] {
            self.block(world, center + Vec3::Y * y, Vec3::new(w, h, 0.68), mat);
        }
        self.block(
            world,
            center + Vec3::new(0., 5.03, 0.3),
            Vec3::new(0.7, 1.18, 0.2),
            &self.gold,
        );
        self.block(
            world,
            center + Vec3::new(0., 5.03, 0.43),
            Vec3::new(0.54, 1., 0.1),
            &self.cedar,
        );
    }

    fn screens(&self, world: &mut World) -> DemoResult {
        let pane = Mesh3d::from_mesh(geometry::quad(Vec2::ONE)?);
        let colors = [[255, 128, 25], [15, 240, 198], [245, 42, 51], [87, 86, 255]];
        let glass = colors
            .into_iter()
            .map(stained_glass)
            .collect::<DemoResult<Vec<_>>>()?;
        for ring in 0..2 {
            for index in 0..12 {
                let angle = (index as f32 + 0.21 * ring as f32) * TAU / 12.;
                let yaw = angle + if ring == 0 { 0.64 } else { -0.58 };
                let rotation = Quat::from_rotation_y(yaw);
                let h = 3.7 - ring as f32 * 0.78;
                let origin =
                    radial(angle) * (3.52 + ring as f32 * 0.98) + Vec3::Y * (h * 0.5 + 0.19);
                world.spawn((
                    pane.clone(),
                    glass[(index + ring * 2) % 4].clone(),
                    NotShadowCaster,
                    pose(origin, Vec3::new(3.3, h, 1.)).with_rotation(rotation),
                ));
                for sign in [-1., 1.] {
                    let post = origin + rotation * Vec3::X * (sign * 1.65);
                    world.spawn((
                        self.cube.clone(),
                        self.cedar.clone(),
                        pose(post, Vec3::new(0.073, h + 0.56, 0.073)).with_rotation(rotation),
                    ));
                    self.block(
                        world,
                        post + Vec3::Y * (h * 0.5 + 0.17),
                        Vec3::splat(0.14),
                        &self.gold,
                    );
                    world.spawn((
                        self.cube.clone(),
                        self.gold.clone(),
                        pose(
                            origin + Vec3::Y * sign * h * 0.5,
                            Vec3::new(3.42, 0.044, 0.08),
                        )
                        .with_rotation(rotation),
                    ));
                }
            }
        }
        Ok(())
    }
}

// A lotus rose window. Lead outlines and gold tracery stay nearly opaque
// while the individual enamel cells transmit the other ring's colors.
fn stained_glass(rgb: [u8; 3]) -> DemoResult<StandardMaterial> {
    let mut pixels = Vec::with_capacity(512 * 512 * 4);
    for y in 0..512 {
        for x in 0..512 {
            let p = Vec2::new(x as f32 - 255.5, y as f32 - 255.5) / 256.;
            let r = p.length();
            let a = p.to_angle();
            let petal = r - 0.45 - 0.192 * (a * 8.).cos();
            let border = p.abs().max_element();
            let spoke = (a * 8.).sin().abs() * r;
            let lattice = ((p.x.abs() + p.y.abs()) * 12.).sin().abs();
            let color = if (border - 0.944).abs() < 0.014
                || petal.abs() < 0.014
                || (r - 0.7).abs() < 0.012
                || r < 0.105
            {
                [255, 203, 87, 240]
            } else if (r > 0.72 && lattice < 0.09)
                || (spoke < 0.025 && r < 0.7)
                || (r - 0.17).abs() < 0.013
                || border > 0.98
            {
                [21, 9, 36, 245]
            } else {
                let value = 0.73 + 0.2 * (a * 16.).cos() + 0.07 * fraction(y * 512 + x);
                let mut c = rgb.map(|v| (v as f32 * value) as u8);
                if petal < 0. {
                    c.rotate_left(1);
                }
                [c[0], c[1], c[2], if petal < 0. { 151 } else { 101 }]
            };
            pixels.extend(color);
        }
    }
    let texture = ImageAsset::new(
        ImageExtent::new(512, 512),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )?;
    Ok(StandardMaterial::unlit(Color::WHITE)
        .base_color_texture(TextureRef::Image(AssetSlot::inline(texture)))
        .alpha_mode(AlphaMode::Blend(BlendMode::Straight))
        .double_sided(true))
}

#[derive(Component)]
pub struct Lantern {
    origin: Vec3,
    phase: f32,
}

pub fn drift(
    director: Res<Director>,
    mut parts: Query<(&Lantern, &mut Transform3d, Option<&mut PointLight>)>,
) {
    for (part, mut pose, light) in &mut parts {
        let t = director.time;
        let phase = part.phase;
        pose.translation = part.origin
            + Vec3::new(
                0.18 * (phase + t).sin(),
                0.27 * (phase + t * 0.73).cos(),
                0.13 * (phase - t).cos(),
            );
        if let Some(mut light) = light {
            light.intensity =
                10. + 2. * (phase + t * 5.3).sin() + 1.1 * (3. * phase + t * 12.).cos();
        }
    }
}

fn lanterns(world: &mut World, kit: &Shrine) -> DemoResult {
    let shell = Mesh3d::from_mesh(geometry::lathe(
        &[
            Vec2::new(0.27, -0.5),
            Vec2::new(0.44, -0.38),
            Vec2::new(0.5, 0.),
            Vec2::new(0.44, 0.38),
            Vec2::new(0.27, 0.5),
        ],
        12,
    )?);
    let mut pixels = Vec::with_capacity(128 * 128 * 4);
    for y in 0..128 {
        for x in 0..128 {
            let value = if y % 16 < 2 || x % 32 < 2 {
                98
            } else {
                234 + (fraction(x + 128 * y) * 20.) as u8
            };
            pixels.extend([value, value, value, 255]);
        }
    }
    let paper_texture = TextureRef::Image(AssetSlot::inline(ImageAsset::new(
        ImageExtent::new(128, 128),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )?));
    let paper = [
        Vec3::new(4., 0.45, 0.038),
        Vec3::new(5.6, 1.65, 0.18),
        Vec3::new(3.5, 0.15, 0.018),
    ]
    .map(|emission| glow(emission).emissive_texture(paper_texture.clone()));
    for i in 0..128 {
        let phase = i as f32 * 2.39996;
        let radius = 5.65 + fraction(i * 3 + 1) * 8.;
        let mut origin = radial(phase) * radius;
        origin.y = if i < 36 {
            0.72 + fraction(i) * 0.67
        } else {
            2. + fraction(i * 3 + 2) * 10.
        };
        // Leave both the tower sightline and the crossing camera's orbit clear.
        if origin.z > 5. && origin.x.abs() < 5. && (origin.y > 1.5 || origin.x > 0.) {
            origin.z *= -1.;
        }
        let size = 0.38 + fraction(i + 400) * 0.36;
        world.spawn((
            Lantern { origin, phase },
            shell.clone(),
            paper[i % 3].clone(),
            NotShadowCaster,
            pose(origin, Vec3::new(0.78, 1., 0.78) * size),
            PointLight {
                color: Color::rgb(1., 0.34, 0.084),
                intensity: 10.,
                range: 5.,
                shadows_enabled: false,
            },
        ));
        for (y, r, h, mat) in [
            (-0.49, 0.24, 0.085, &kit.cedar),
            (0.49, 0.24, 0.085, &kit.cedar),
            (-0.68, 0.025, 0.27, &kit.red),
        ] {
            let p = origin + Vec3::Y * y * size;
            world.spawn((
                Lantern { origin: p, phase },
                kit.drum.clone(),
                mat.clone(),
                NotShadowCaster,
                pose(p, Vec3::new(r, h, r) * size),
            ));
        }
    }
    Ok(())
}

#[derive(Component)]
pub struct Wisp(usize);

pub fn ribbons(director: Res<Director>, mut motes: Query<(&Wisp, &mut Transform3d)>) {
    for (wisp, mut pose) in &mut motes {
        let i = wisp.0;
        let t = director.time;
        if i < 240 {
            let u = (i % 80) as f32 / 80.;
            let a = TAU / 3. * (i / 80) as f32 + t * 0.43 - u * 4.;
            let radius = 3.2 + 0.6 * (a * 2.).sin();
            pose.translation = radial(a) * radius + Vec3::Y * (1.5 + u * 5.2);
            pose.rotation = Quat::from_rotation_y(a) * Quat::from_rotation_z(-0.4);
            pose.scale = Vec3::new(0.22, 0.085 * (1. - u), 0.026);
        } else {
            let u = (fraction(i) + t * 0.11).fract();
            pose.translation = radial(i as f32 * 2.4 + u * 0.35) * (3. + fraction(i + 1024) * 10.)
                + Vec3::Y * u * 8.;
            pose.scale =
                Vec3::new(0.019, 0.054, 0.019) * (u * std::f32::consts::PI).sin().max(0.01);
        }
    }
}

pub fn build(world: &mut World) -> DemoResult {
    let kit = Shrine::new()?;
    backdrop(world)?;
    world.spawn(AmbientLight {
        color: Color::rgb(0.35, 0.43, 1.),
        intensity: 0.46,
    });
    world.spawn((
        DirectionalLight {
            color: Color::rgb(0.54, 0.65, 1.),
            intensity: 2.3,
            shadows_enabled: true,
        },
        Transform3d::from_xyz(-7., 12., 5.).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    let mut rig = WaterPlanarReflectionRig3d::create(
        world,
        Vec3::ZERO,
        Vec3::Y,
        Extent2d::new(640, 360).unwrap(),
    )?;
    let mut pond = Water3d {
        size: Vec2::new(56., 56.),
        subdivisions: 128,
        use_world_wind: false,
        wave_amplitude: 0.013,
        wave_frequency: 1.4,
        wave_speed: 0.38,
        roughness: 0.085,
        fresnel_f0: 0.41,
        foam_depth: 0.035,
        refraction_strength: 0.007,
        absorption: Vec3::new(1.5, 1.1, 0.82),
        ssr_strength: 0.,
        shallow_color: Color::rgb(0.012, 0.055, 0.1),
        deep_color: Color::rgb(0.007, 0.023, 0.08),
        ..Default::default()
    };
    let binding = rig.bind_water(&mut pond);
    world.spawn((pond, binding, Transform3d::default()));
    world.spawn(rig);
    kit.block(
        world,
        Vec3::new(0., -0.8, 0.),
        Vec3::new(56., 0.3, 56.),
        &kit.tile,
    );
    kit.tower(world, Vec3::ZERO, 1.);
    for side in [-1., 1.] {
        kit.tower(world, Vec3::new(side * 14., 0., -12.), 0.86);
        kit.gate(world, Vec3::new(side * 8.8, 0., 2.));
        for i in 0..30 {
            let p = Vec3::new(side * 9., 0.1, i as f32 - 16.);
            kit.block(world, p, Vec3::new(3., 0.28, 0.97), &kit.cedar);
            if i % 3 == 0 {
                kit.block(
                    world,
                    p + Vec3::Y * 0.47,
                    Vec3::new(0.18, 1., 0.18),
                    &kit.red,
                );
                kit.block(world, p + Vec3::Y, Vec3::splat(0.25), &kit.pearl);
            }
        }
    }
    kit.screens(world)?;
    lanterns(world, &kit)?;
    let ribbon = glow(Vec3::new(2.8, 0.52, 0.046))
        .base_color(Color::rgba(1., 0.37, 0.12, 0.52))
        .alpha_mode(AlphaMode::Blend(BlendMode::Straight));
    for i in 0..800 {
        let mat = if i < 240 { &ribbon } else { &kit.pearl };
        world.spawn((
            Wisp(i),
            kit.cube.clone(),
            mat.clone(),
            NotShadowCaster,
            Transform3d::default(),
        ));
    }
    let moon = Mesh3d::from_mesh(geometry::sphere(1., 48, 24)?);
    world.spawn((
        moon,
        glow(Vec3::new(1.4, 1.65, 2.)),
        NotShadowCaster,
        pose(Vec3::new(-18., 15., -33.), Vec3::splat(3.)),
    ));
    let star = glow(Vec3::new(0.5, 0.74, 1.3));
    for i in 0..430 {
        let p = Vec3::new(fraction(i) * 116. - 58., fraction(i + 500) * 33., -52.);
        world.spawn((
            kit.cube.clone(),
            star.clone(),
            NotShadowCaster,
            pose(p, Vec3::splat(0.035 + fraction(i + 1000) * 0.09)),
        ));
    }
    Ok(())
}
