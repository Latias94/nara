use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara::prelude::*;

use crate::DemoResult;

pub(crate) const FLOOR: u32 = 1;
pub(crate) const ROAD: u32 = 1 << 1;
pub(crate) const BAFFLE: u32 = 1 << 2;

#[derive(Clone, Copy)]
pub(crate) enum Shape {
    Box,
    Bevel,
    Cylinder,
    Ball,
    Ring,
    Rock,
}

#[derive(Clone, Copy)]
pub(crate) enum Finish {
    Sand,
    Rock,
    Slab,
    Concrete,
    Pale,
    Asphalt,
    Ink,
    Rubber,
    Alloy,
    Orange,
    Teal,
    Purple,
    WhiteLight,
    AmberLight,
    MintLight,
    VioletLight,
}

impl Finish {
    pub(crate) fn material(self) -> StandardMaterial {
        use Finish::*;
        let matte = |hex, roughness| StandardMaterial::matte(srgb(hex), roughness);
        let light = |hex| StandardMaterial::unlit(srgb(hex));
        match self {
            Sand => matte(0xc79e71, 0.97),
            Rock => matte(0xa47f64, 0.95),
            Slab => matte(0x626f7b, 0.89),
            Concrete => matte(0xa8b9bd, 0.92),
            Pale => matte(0xe1e9e2, 0.64),
            Asphalt => matte(0x333e47, 0.92),
            Ink => matte(0x24343d, 0.54),
            Rubber => matte(0x1f2427, 0.96),
            Alloy => StandardMaterial::metal(srgb(0x9eaba9), 0.32),
            Orange => matte(0xfc792a, 0.33).metallic(0.20),
            Teal => matte(0x358a83, 0.42).metallic(0.15),
            Purple => matte(0x5d537a, 0.60),
            WhiteLight => light(0xf0f1d9),
            AmberLight => light(0xffb95c),
            MintLight => light(0x5af4cb),
            VioletLight => light(0xcf9dff),
        }
    }
}

pub(crate) struct Kit([Arc<MeshAsset>; 6]);

impl Kit {
    pub(crate) fn new() -> DemoResult<Self> {
        Ok(Self([
            geometry::cuboid(Vec3::ONE)?,
            beveled_box()?,
            geometry::cylinder(0.5, 1.0, 32)?,
            geometry::sphere(0.5, 32, 16)?,
            geometry::torus(0.46, 0.04, 48, 8)?,
            geometry::icosphere(0.5, 0)?,
        ]))
    }

    pub(crate) fn mesh(&self, shape: Shape) -> Mesh3d {
        Mesh3d::from_mesh(self.0[shape as usize].clone())
    }

    pub(crate) fn part(
        &self,
        world: &mut World,
        parent: Option<Entity>,
        shape: Shape,
        finish: Finish,
        transform: Transform,
    ) -> Entity {
        let mut entity = world.spawn((self.mesh(shape), finish.material(), transform));
        if let Some(parent) = parent {
            entity.insert(ChildOf(parent));
        }
        entity.id()
    }

    pub(crate) fn block(
        &self,
        world: &mut World,
        parent: Option<Entity>,
        finish: Finish,
        center: Vec3,
        size: Vec3,
    ) -> Entity {
        self.part(
            world,
            parent,
            Shape::Box,
            finish,
            pose(center, size, Quat::IDENTITY),
        )
    }

    pub(crate) fn solid(
        &self,
        world: &mut World,
        finish: Finish,
        center: Vec3,
        size: Vec3,
        layer: u32,
    ) -> Entity {
        let entity = self.block(world, None, finish, center, size);
        world.entity_mut(entity).insert((
            Collider3d::Cuboid {
                half_extents: size * 0.5,
            },
            CollisionGroups3d::new(layer, u32::MAX),
        ));
        entity
    }
}

pub(crate) fn pose(translation: Vec3, scale: Vec3, rotation: Quat) -> Transform {
    Transform {
        translation,
        rotation,
        scale,
    }
}

pub(crate) fn beam(a: Vec3, b: Vec3, width: f32) -> Transform {
    let segment = b - a;
    let direction = segment.try_normalize().unwrap_or(Vec3::Y);
    pose(
        a.midpoint(b),
        Vec3::new(width, segment.length().max(0.001), width),
        Quat::from_rotation_arc(Vec3::Y, direction),
    )
}

pub(crate) fn srgb(hex: u32) -> Color {
    Color::from_srgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8, 255)
}

#[derive(Clone, Copy)]
pub(crate) enum View {
    Overview,
    Characters,
    Course,
    Acoustics,
    Vehicle,
}

impl View {
    pub(crate) const ALL: [Self; 5] = [
        Self::Overview,
        Self::Characters,
        Self::Course,
        Self::Acoustics,
        Self::Vehicle,
    ];

    fn framing(self) -> (Vec3, Vec3) {
        match self {
            Self::Overview => (Vec3::new(11.0, 12.4, 33.8), Vec3::new(0.0, 0.10, -0.50)),
            Self::Characters => (Vec3::new(-6.9, 5.15, 13.35), Vec3::new(-8.05, 1.21, 3.2)),
            Self::Course => (Vec3::new(10.0, 19.2, 22.1), Vec3::new(2.0, 0.25, 3.5)),
            Self::Acoustics => (Vec3::new(4.85, 4.1, 2.4), Vec3::new(-2.9, 1.01, -1.62)),
            Self::Vehicle => (Vec3::new(0.30, 3.6, -2.15), Vec3::new(-5.9, 1.05, -7.9)),
        }
    }

    pub(crate) fn transform(self) -> Transform {
        Orbit::new(self).move_camera(Vec3::ZERO)
    }
}

#[derive(Resource)]
pub(crate) struct Orbit {
    focus: Vec3,
    yaw: f32,
    pitch: f32,
    radius: f32,
    dirty: bool,
}

impl Orbit {
    pub(crate) fn new(view: View) -> Self {
        let (eye, focus) = view.framing();
        let offset = eye - focus;
        let radius = offset.length();
        Self {
            focus,
            yaw: offset.x.atan2(offset.z),
            pitch: (offset.y / radius).asin(),
            radius,
            dirty: true,
        }
    }

    pub(crate) const fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(crate) fn move_camera(&mut self, motion: Vec3) -> Transform {
        self.dirty = false;
        self.yaw += motion.x * 0.95;
        self.pitch = (self.pitch + motion.y * 0.78).clamp(0.10, 1.44);
        self.radius = (self.radius * (motion.z * 1.25).exp()).clamp(3.1, 67.0);
        let (sin_yaw, cos_yaw) = self.yaw.sin_cos();
        let (height, horizontal) = self.pitch.sin_cos();
        let mut transform = Transform::from_translation(
            self.focus
                + Vec3::new(sin_yaw * horizontal, height, cos_yaw * horizontal) * self.radius,
        );
        transform.look_at(self.focus, Vec3::Y);
        transform
    }
}

pub(crate) fn build(world: &mut World, kit: &Kit, target: RenderTarget) -> DemoResult<Entity> {
    let sun = Vec3::new(-0.6, 0.85, 0.50).normalize();
    let camera = world
        .spawn((
            Name::new("Arena camera"),
            HdrSettings::aces(),
            Camera {
                target,
                projection: CameraProjection::Perspective {
                    fov_y: 42.0_f32.to_radians(),
                    near: 0.09,
                    far: None,
                },
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                ..Camera::pbr_3d()
            },
            AtmosphericSky3d {
                sun_direction: sun,
                sun_intensity: 8.5,
                horizon_haze: 0.15,
                cirrus_coverage: 0.27,
                turbidity: 0.85,
                exposure: 1.0,
                ..AtmosphericSky3d::CLEAR
            },
            Fog3d {
                mode: FogMode3d::Linear {
                    start: 43.0,
                    end: 152.0,
                },
                color: Color::rgb(0.29, 0.35, 0.42),
                ..Default::default()
            },
            EnvironmentSettings3d {
                intensity: 0.60,
                ..Default::default()
            },
            GtaoSettings {
                enabled: true,
                radius: 0.75,
                intensity: 0.85,
                ..Default::default()
            },
            View::Overview.transform(),
        ))
        .id();
    let mut light = Transform::from_translation(sun * 20.0);
    light.look_at(Vec3::ZERO, Vec3::Y);
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.91, 0.78),
            intensity: 3.4,
            shadows_enabled: true,
        },
        light,
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.66, 0.78, 0.96),
        intensity: 0.30,
    });
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 2048,
        shadow_distance: 57.0,
        softness: 1.25,
        ..Default::default()
    });

    desert_floor(world)?;
    kit.solid(
        world,
        Finish::Slab,
        Vec3::new(0.0, -0.24, -0.8),
        Vec3::new(32.4, 0.48, 24.4),
        FLOOR,
    );
    kit.block(
        world,
        None,
        Finish::Ink,
        Vec3::new(0.0, -0.32, 11.43),
        Vec3::new(32.35, 0.17, 0.14),
    );
    for tile in -3..=3 {
        kit.block(
            world,
            None,
            Finish::Concrete,
            Vec3::new(tile as f32 * 4.6, 0.001, 1.8),
            Vec3::new(0.019, 0.005, 18.0),
        );
    }
    for tile in [-2.02, 4.05, 9.32] {
        kit.block(
            world,
            None,
            Finish::Concrete,
            Vec3::new(0.0, 0.001, tile),
            Vec3::new(31.5, 0.005, 0.019),
        );
    }
    for x in -15..16 {
        let x = x as f32;
        kit.block(
            world,
            None,
            Finish::Pale,
            Vec3::new(x, 0.015, 11.01),
            Vec3::new(0.46, 0.026, 0.18),
        );
    }
    for x in [-15.7, 15.7] {
        kit.block(
            world,
            None,
            Finish::Pale,
            Vec3::new(x, 0.01, -0.65),
            Vec3::new(0.07, 0.02, 22.8),
        );
        for z in [-12.15, -6.1, -0.1, 5.8, 10.65] {
            kit.part(
                world,
                None,
                Shape::Bevel,
                Finish::Ink,
                pose(
                    Vec3::new(x, 0.35, z),
                    Vec3::new(0.24, 0.70, 0.24),
                    Quat::IDENTITY,
                ),
            );
            kit.block(
                world,
                None,
                Finish::AmberLight,
                Vec3::new(x, 0.60, z + 0.122),
                Vec3::new(0.13, 0.09, 0.016),
            );
        }
    }
    for x in [-14.5, -10.8, -7.1, -3.4, 3.4, 7.1, 10.8, 14.5] {
        let p = Vec3::new(x, 0.50, -11.88);
        kit.block(world, None, Finish::Ink, p, Vec3::new(0.13, 1.0, 0.17));
        kit.block(
            world,
            None,
            Finish::Pale,
            p - Vec3::Y * 0.25,
            Vec3::new(3.31, 0.19, 0.23),
        );
    }
    kit.block(
        world,
        None,
        Finish::Ink,
        Vec3::new(0.0, 1.12, -12.05),
        Vec3::new(7.8, 1.25, 0.26),
    );
    kit.block(
        world,
        None,
        Finish::Orange,
        Vec3::new(-3.60, 1.12, -11.90),
        Vec3::new(0.28, 1.04, 0.033),
    );
    label(
        world,
        None,
        "KINETIC FIELD LAB",
        Vec3::new(0.16, 1.08, -11.91),
        0.071,
        Finish::WhiteLight,
        Quat::IDENTITY,
    )?;
    for x in [-3.28, 3.28] {
        kit.part(
            world,
            None,
            Shape::Cylinder,
            Finish::Alloy,
            pose(
                Vec3::new(x, 0.325, -12.05),
                Vec3::new(0.21, 0.65, 0.21),
                Quat::IDENTITY,
            ),
        );
    }
    for index in 0..37 {
        let angle = (index as f32 * 2.399_963_1).rem_euclid(std::f32::consts::TAU);
        let radius = 24.0 + (index * 17 % 11) as f32 * 2.0;
        let center = Vec3::new(angle.cos() * radius, -0.52, angle.sin() * radius);
        let height = 0.70 + (index * 13 % 8) as f32 * 0.54;
        let width = 1.7 + (index * 7 % 9) as f32 * 0.65;
        kit.part(
            world,
            None,
            Shape::Rock,
            if index % 3 == 1 {
                Finish::Rock
            } else {
                Finish::Sand
            },
            pose(
                center,
                Vec3::new(width, height, width * 1.2),
                Quat::from_rotation_y(angle),
            ),
        );
    }
    for (location, spread, height) in [
        (Vec3::new(-69.0, -0.70, -84.0), Vec2::new(38.0, 26.0), 9.4),
        (Vec3::new(-29.0, -0.70, -56.0), Vec2::new(23.0, 14.0), 5.8),
        (Vec3::new(23.0, -0.70, -68.0), Vec2::new(23.0, 25.0), 8.4),
        (Vec3::new(54.0, -0.70, -113.0), Vec2::new(34.0, 19.0), 12.0),
        (Vec3::new(95.0, -0.70, -61.5), Vec2::new(26.0, 24.0), 9.0),
        (Vec3::new(-86.0, -0.70, -17.5), Vec2::new(28.0, 18.0), 7.4),
    ] {
        let material = Finish::Rock.material();
        world.spawn((
            Mesh3d::from_mesh(mesa(spread, height)?),
            material,
            Transform::from_translation(location),
            NotShadowCaster,
        ));
    }
    Ok(camera)
}

fn desert_floor(world: &mut World) -> DemoResult {
    let mut grid: Vec<f32> = (-21..=21).map(|sample| sample as f32 * 2.0).collect();
    grid.splice(..0, [-550.0, -155.0, -85.0, -63.0, -51.0]);
    grid.extend([51.0, 63.0, 85.0, 155.0, 550.0]);
    let mut colors = Vec::new();
    let mut positions = Vec::new();
    let mut triangles = Vec::new();
    let side = grid.len() as u32;
    for (row, &depth) in grid.iter().enumerate() {
        for (column, &lateral) in grid.iter().enumerate() {
            let contour =
                (lateral * 0.29 + depth * 0.16).sin() * (depth * 0.19 - lateral * 0.15).sin();
            let dune = (lateral * 0.09 + depth * 0.23).sin();
            let outside = ((lateral.abs() - 17.0).max(depth.abs() - 13.2) * 0.09).clamp(0.0, 1.0);
            positions.push(Vec3::new(
                lateral,
                -0.52 + outside * (0.16 * dune + 0.10 * contour),
                depth,
            ));
            let shade = 0.82 + contour * 0.16 + dune * 0.13;
            colors.push(Vec4::new(0.53 * shade, 0.37 * shade, 0.23 * shade, 1.0));
            if row + 1 < grid.len() && column + 1 < grid.len() {
                let near_left = row as u32 * side + column as u32;
                let far_left = near_left + side;
                triangles.extend([
                    near_left,
                    far_left,
                    near_left + 1,
                    far_left,
                    far_left + 1,
                    near_left + 1,
                ]);
            }
        }
    }
    let mesh = MeshAsset::new(
        positions,
        triangles,
        MeshAttributes {
            colors: Some(colors),
            ..Default::default()
        },
    )?;
    let material =
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(Material3dDescriptor {
            roughness: 0.96,
            use_vertex_colors: true,
            ..Default::default()
        })?));
    world.spawn((
        Mesh3d::from_mesh(Arc::new(mesh)),
        material,
        Transform::IDENTITY,
        NotShadowCaster,
    ));
    Ok(())
}

fn mesa(spread: Vec2, height: f32) -> DemoResult<Arc<MeshAsset>> {
    const SECTORS: usize = 11;
    let rows = [
        (0.00, 1.0),
        (0.34, 0.72),
        (0.42, 0.64),
        (0.89, 0.53),
        (1.00, 0.45),
    ];
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    for (row, (altitude, taper)) in rows.into_iter().enumerate() {
        for sector in 0..SECTORS {
            let angle = sector as f32 * std::f32::consts::TAU / SECTORS as f32;
            let (sin, cos) = angle.sin_cos();
            let edge = 0.82 + ((sector * 17 + 7) % 11) as f32 * 0.035;
            positions.push(Vec3::new(
                cos * taper * spread.x * edge,
                altitude * height * (0.87 + 0.13 * edge),
                sin * taper * spread.y * edge,
            ));
            if row > 0 {
                let previous = ((row - 1) * SECTORS + sector) as u32;
                let next = ((row - 1) * SECTORS + (sector + 1) % SECTORS) as u32;
                let upper = previous + SECTORS as u32;
                let upper_next = next + SECTORS as u32;
                indices.extend([previous, upper, next, next, upper, upper_next]);
            }
        }
    }
    let summit = positions.len() as u32;
    positions.push(Vec3::Y * height);
    for sector in 0..SECTORS {
        let top = (rows.len() - 1) * SECTORS;
        indices.extend([
            summit,
            (top + (sector + 1) % SECTORS) as u32,
            (top + sector) as u32,
        ]);
    }
    Ok(Arc::new(MeshAsset::new(
        positions,
        indices,
        MeshAttributes::default(),
    )?))
}

/// Thin stencil lettering in the sign's local XY plane. It uses geometry like the floor stripes.
pub(crate) fn label(
    world: &mut World,
    parent: Option<Entity>,
    text: &str,
    center: Vec3,
    pitch: f32,
    finish: Finish,
    rotation: Quat,
) -> DemoResult<Entity> {
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    let width = (text.len() as f32 * 6.0 - 1.0) * pitch;
    for (i, letter) in text.bytes().enumerate() {
        for (row, pixels) in glyph(letter).into_iter().enumerate() {
            for col in 0..5 {
                if pixels & (1 << (4 - col)) == 0 {
                    continue;
                }
                let x = (i * 6 + col) as f32 * pitch - width * 0.5;
                let y = (2.5 - row as f32) * pitch;
                let corner = Vec3::new(x, y, 0.0);
                let start = positions.len() as u32;
                positions.extend([
                    corner,
                    corner + Vec3::X * pitch,
                    corner + Vec3::new(pitch, pitch, 0.0),
                    corner + Vec3::Y * pitch,
                ]);
                indices.extend([start, start + 1, start + 2, start, start + 2, start + 3]);
            }
        }
    }
    let mut entity = world.spawn((
        Mesh3d::from_mesh(Arc::new(MeshAsset::new(
            positions,
            indices,
            MeshAttributes::default(),
        )?)),
        finish.material(),
        pose(center, Vec3::ONE, rotation),
        NotShadowCaster,
    ));
    if let Some(parent) = parent {
        entity.insert(ChildOf(parent));
    }
    Ok(entity.id())
}

pub(crate) const FLOOR_LABEL: Quat = Quat::from_xyzw(
    -std::f32::consts::FRAC_1_SQRT_2,
    0.0,
    0.0,
    std::f32::consts::FRAC_1_SQRT_2,
);

fn glyph(letter: u8) -> [u8; 7] {
    match letter {
        b'[' => [14, 8, 8, 8, 8, 8, 14],
        b']' => [14, 2, 2, 2, 2, 2, 14],
        b':' => [0, 4, 4, 0, 4, 4, 0],
        b'A' => [14, 17, 17, 31, 17, 17, 17],
        b'B' => [30, 17, 17, 30, 17, 17, 30],
        b'C' => [14, 17, 16, 16, 16, 17, 14],
        b'D' => [30, 17, 17, 17, 17, 17, 30],
        b'E' => [31, 16, 16, 30, 16, 16, 31],
        b'F' => [31, 16, 16, 30, 16, 16, 16],
        b'G' => [14, 17, 16, 23, 17, 17, 14],
        b'H' => [17, 17, 17, 31, 17, 17, 17],
        b'I' => [14, 4, 4, 4, 4, 4, 14],
        b'J' => [7, 2, 2, 2, 2, 18, 12],
        b'K' => [17, 18, 20, 24, 20, 18, 17],
        b'L' => [16, 16, 16, 16, 16, 16, 31],
        b'M' => [17, 27, 21, 21, 17, 17, 17],
        b'N' => [17, 25, 21, 19, 17, 17, 17],
        b'O' => [14, 17, 17, 17, 17, 17, 14],
        b'P' => [30, 17, 17, 30, 16, 16, 16],
        b'Q' => [14, 17, 17, 17, 21, 18, 13],
        b'R' => [30, 17, 17, 30, 20, 18, 17],
        b'S' => [15, 16, 16, 14, 1, 1, 30],
        b'T' => [31, 4, 4, 4, 4, 4, 4],
        b'U' => [17, 17, 17, 17, 17, 17, 14],
        b'V' => [17, 17, 17, 17, 17, 10, 4],
        b'W' => [17, 17, 17, 21, 21, 27, 17],
        b'X' => [17, 17, 10, 4, 10, 17, 17],
        b'Y' => [17, 17, 10, 4, 4, 4, 4],
        b'Z' => [31, 1, 2, 4, 8, 16, 31],
        _ => [0; 7],
    }
}

fn beveled_box() -> DemoResult<Arc<MeshAsset>> {
    let (mut positions, mut normals, mut indices) = (Vec::new(), Vec::new(), Vec::new());
    let mut face = |points: &[Vec3]| {
        let mut normal = (points[1] - points[0])
            .cross(points[2] - points[0])
            .normalize();
        let reverse = normal.dot(points[0]) < 0.0;
        if reverse {
            normal = -normal;
        }
        let start = positions.len() as u32;
        positions.extend_from_slice(points);
        normals.extend(std::iter::repeat_n(normal, points.len()));
        for i in 1..points.len() as u32 - 1 {
            let edge = if reverse { [i + 1, i] } else { [i, i + 1] };
            indices.extend([start, start + edge[0], start + edge[1]]);
        }
    };
    const INSET: f32 = 0.426;
    for turn in [
        Quat::IDENTITY,
        Quat::from_rotation_x(FRAC_PI_2),
        Quat::from_rotation_y(FRAC_PI_2),
    ] {
        for z in [-0.5, 0.5] {
            face(
                &[
                    (-INSET, -INSET),
                    (INSET, -INSET),
                    (INSET, INSET),
                    (-INSET, INSET),
                ]
                .map(|(x, y)| turn * Vec3::new(x, y, z)),
            );
        }
    }
    for cycle in 0..3 {
        for x in [-1.0, 1.0] {
            for y in [-1.0, 1.0] {
                face(
                    &[
                        (0.5, INSET, -INSET),
                        (INSET, 0.5, -INSET),
                        (INSET, 0.5, INSET),
                        (0.5, INSET, INSET),
                    ]
                    .map(|(a, b, c)| {
                        let p = Vec3::new(x * a, y * b, c);
                        match cycle {
                            0 => p,
                            1 => Vec3::new(p.z, p.x, p.y),
                            _ => Vec3::new(p.y, p.z, p.x),
                        }
                    }),
                );
            }
        }
    }
    for x in [-1.0, 1.0] {
        for y in [-1.0, 1.0] {
            for z in [-1.0, 1.0] {
                let sign = Vec3::new(x, y, z);
                face(
                    &[
                        Vec3::new(0.5, INSET, INSET),
                        Vec3::new(INSET, 0.5, INSET),
                        Vec3::new(INSET, INSET, 0.5),
                    ]
                    .map(|p| p * sign),
                );
            }
        }
    }
    Ok(Arc::new(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?))
}
