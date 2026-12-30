//! The walkable causeway lies at y = 0. All three finishes share one half-meter grid.
use super::{art::*, *};
use nara::gridmap_3d::GridCellCoord as P;
use nara::world3d::{FoliageSettings3d, WaterPreset3d};
use nara_gridmap_3d_bridge::render::{GridMapRenderConfig, GridMaterialPalette};

fn ground(world: &mut World, stone: &StandardMaterial) -> Demo {
    let cliff = PaletteId::try_new(1)?;
    let moss = PaletteId::try_new(2)?;
    let path = PaletteId::try_new(3)?;
    let mut palette = GridCellPalette::new();
    let mut materials = GridMaterialPalette::default();
    for (id, name, material) in [
        (cliff, "stone", stone.clone()),
        (
            moss,
            "moss",
            tile([0x51613a, 0x6e7d3d, 0x859840, 0x708548, 0x8e9b42], [8, 8])?,
        ),
        (
            path,
            "path",
            tile([0x4e5640, 0x788356, 0xb09981, 0xa09184, 0xcdbda1], [8, 8])?,
        ),
    ] {
        let mut entry = GridPaletteEntry::new(id, name, GridBlockShape::Solid);
        let slot = GridMaterialSlotId(id.get());
        entry.visual = VisualRepr::ProceduralBlock {
            shape: GridBlockShape::Solid,
            faces: FaceMaterialSlots::all(slot),
            uv_scale: 0.5,
        };
        palette.insert(entry)?;
        materials.0.insert(slot, material.vertex_alpha_as_ao(true));
    }
    let mut map = GridMap3d::new(Vec3::splat(0.5), GridTopology::Cube, palette)?;
    let mut patch = GridMap3dPatch::new();
    let point = |[x, y, z]: [i32; 3]| P::new(x, y, z);
    let mut fill = |id, a, b| -> Demo {
        patch.fill_box(&map, point(a), point(b), GridCellValue::new(id))?;
        Ok(())
    };
    fill(path, [-23, -1, -3], [22, -1, 2])?;
    for side in [-1i32, 1] {
        let mirror = |i: i32| if side == 1 { i } else { -i - 1 };
        for i in 0..8 {
            let x = mirror(i);
            let bottom = [-2, -2, -2, -3, -3, -4, -5, -6][i as usize];
            fill(cliff, [x, bottom, -3], [x, -2, 2])?;
        }
        for z in -36i32..22 {
            let n = noise(z.div_euclid(3) as u32, side as u32);
            let start = if (-3..3).contains(&z) {
                8
            } else {
                7 + (n % 4) as i32
            };
            for i in start..32 {
                let x = mirror(i);
                let top = match z {
                    -3..=2 => -2,
                    -11..=-4 => -1,
                    3..=8 => {
                        if i < 12 {
                            -2
                        } else {
                            -1
                        }
                    }
                    9.. => -4,
                    _ => (-z - 10) / 3 + (noise(i as u32 / 4, n) % 3) as i32,
                };
                if !(-3..3).contains(&z) {
                    fill(moss, [x, top, z], [x, top, z])?;
                }
                let end = if (-3..3).contains(&z) { top } else { top - 1 };
                fill(cliff, [x, -6, z], [x, end, z])?;
            }
        }
    }
    // Write the waterfall wall last. Its upper ledge rises above all 15
    // overlapping moss caps at z = -36..=-34. Other caps remain exposed.
    fill(cliff, [-11, -6, -36], [10, 5, -28])?;
    fill(cliff, [-11, 6, -36], [10, 13, -34])?;
    patch.apply(&mut map)?;
    // Publish the entire small static valley before its first camera shot.
    let config = GridMapRenderConfig {
        max_chunks_per_frame: map.occupied_chunks().count(),
        ..Default::default()
    };
    world.spawn((map, materials, config));
    world.spawn((
        Water3d {
            size: Vec2::new(25., 48.),
            subdivisions: 96,
            wave_speed: 1.45,
            wave_frequency: 2.7,
            shallow_color: Color::rgb(0.09, 0.59, 0.49),
            deep_color: Color::rgb(0.018, 0.21, 0.28),
            foam_depth: 0.24,
            ssr_strength: 0.28,
            ..WaterPreset3d::PixelPond.water()
        },
        Transform::from_xyz(0., -2.55, -5.),
    ));
    for side in [-1., 1.] {
        for (x, z, y, width) in [
            (9.55, -3.5, 0., 7.),
            (9.55, 3., 0., 7.),
            (9.55, 6., -1.5, 7.),
            (5., 3., -0.5, 1.55),
        ] {
            let field = Heightfield3dAsset::from_fn(9, 9, Vec2::new(width, 2.7), 1., |_, _| 0.)?;
            let mut grass = FoliageField3d::new(field.into());
            grass.settings = FoliageSettings3d {
                max_blades: 2048,
                min_elevation: -4.,
                view_distance: 35.,
                use_world_wind: false,
                spacing: 0.22,
                blade_width: 0.16,
                root_color: ink(0x43603d),
                tip_color: ink(0xbac459),
                ..FoliageSettings3d::pixel_card_preset()
            };
            world.spawn((grass, Transform::from_xyz(x * side, y, z)));
        }
    }
    Ok(())
}

#[derive(Component)]
pub(super) struct Glint(Vec3);

pub(super) fn currents(time: Res<VirtualTime>, mut water: Query<(&Glint, &mut Transform)>) {
    let t = time.elapsed_seconds() as f32;
    for (Glint(p), mut pose) in &mut water {
        let phase = (t * 3. + p.z).sin();
        let falling = p.z < 6.;
        pose.translation = if falling {
            Vec3::new(p.x, 3. - (p.y + 4. * t) % 5.5, -13.)
        } else {
            Vec3::new(
                p.x,
                -2.53 + phase * 0.04,
                (p.z + p.y + 0.72 * t) % 19. - 12.,
            )
        };
        pose.scale = if falling {
            Vec3::new(0.065, 0.1 + 0.44 * p.y / 6., 0.06)
        } else {
            Vec3::new(0.08 + p.y * 0.06, 0.025, 0.052)
        };
    }
}
struct Builder<'a> {
    world: &'a mut World,
    cube: Mesh3d,
    materials: [StandardMaterial; 6],
}
#[derive(Clone, Copy)]
enum Finish {
    Stone,
    Wood,
    Red,
    Tile,
    Brass,
    Paper,
}
use Finish::*;
impl Builder<'_> {
    fn block(&mut self, mat: Finish, p: [f32; 3], s: [f32; 3]) -> Entity {
        self.world
            .spawn((
                self.cube.clone(),
                self.materials[mat as usize].clone(),
                Transform::from_translation(p.into()).with_scale(s.into()),
            ))
            .id()
    }
    fn cascade(&mut self) {
        for i in 0..28 {
            let n = noise(i, 37);
            let x = i as f32 * 0.18 - 2.5;
            let z = -13.6 + (n % 4) as f32 * 0.08;
            let gap = (9..13).contains(&i);
            let tint = if gap {
                ink(0x33526a)
            } else {
                ink([0x45949f, 0x80c1bf, 0x5cb1bd][n as usize % 3])
            };
            self.world.spawn((
                self.cube.clone(),
                StandardMaterial::unlit(tint),
                Transform::from_xyz(x, 0.17, z).with_scale(Vec3::new(0.19, 5.72, 0.44)),
            ));
        }
        let foam = StandardMaterial::unlit(ink(0xb2f5e6));
        for i in 0..120 {
            let n = noise(i, 12);
            let p = Vec3::new(
                (n % 480) as f32 * 0.01 - 2.4,
                (n / 485 % 570) as f32 * 0.01,
                (n / 26000 % 190) as f32 * 0.1,
            );
            self.world.spawn((
                Glint(p),
                self.cube.clone(),
                foam.clone(),
                Transform::default(),
                NotShadowCaster,
            ));
        }
    }
    fn gate(&mut self, x: f32, z: f32, watch: bool) {
        let mut pieces = Vec::new();
        for sign in [-1., 1.] {
            let a = x + sign * 1.38;
            for (m, y, w, h) in [
                (Stone, 0.48, 1.12, 1.),
                (Wood, 1.82, 1.02, 1.92),
                (Red, 2.7, 1.2, 0.36),
                (Brass, 1., 1.06, 0.09),
                (Brass, 2.5, 1.06, 0.09),
            ] {
                pieces.push(self.block(m, [a, y, z], [w, h, w]));
            }
        }
        pieces.push(self.block(Red, [x, 2.88, z], [4.34, 0.26, 0.86]));
        pieces.push(self.block(Brass, [x, 3.06, z], [4.65, 0.12, 1.12]));
        if watch {
            for p in pieces {
                self.world.entity_mut(p).insert(Foreground);
            }
            self.block(Paper, [x, 3.64, z], [2.5, 1., 1.]);
            for i in -4..=4 {
                self.block(
                    Wood,
                    [x + i as f32 * 0.32, 3.62, z + 0.51],
                    [0.09, 1.2, 0.12],
                );
            }
        } else {
            self.block(Wood, [x, 1.43, z - 0.75], [3.8, 2.86, 1.6]);
            for sign in [-1., 1.] {
                self.block(Paper, [x + sign * 0.72, 1.68, z + 0.09], [1.02, 1.86, 0.1]);
                for h in [1., 1.5, 2., 2.5] {
                    self.block(Red, [x + sign * 0.72, h, z + 0.16], [1.04, 0.07, 0.08]);
                }
            }
            for i in 0..3 {
                self.block(
                    Stone,
                    [x, i as f32 * 0.14, z + 1. - i as f32 * 0.23],
                    [3.1, 0.21, 0.58],
                );
            }
        }
        let base = if watch { 4.1 } else { 3.2 };
        for side in [-1., 1.] {
            for i in 0..3 {
                let lift = i as f32;
                self.block(
                    Tile,
                    [x + side * (2.47 + lift * 0.16), base + 0.15 * lift, z],
                    [0.31, 0.22, 2.8],
                );
            }
            self.block(Brass, [x + side * 2.79, base + 0.48, z], [0.19, 0.28, 2.83]);
            let flag = x + side * 2.22;
            self.block(Red, [flag, base - 0.61, z + 0.85], [0.42, 1.19, 0.12]);
            for y in [base - 0.25, base - 1.07] {
                self.block(Brass, [flag, y, z + 0.92], [0.42, 0.065, 0.055]);
            }
            let crest = self.block(Brass, [flag, base - 0.65, z + 0.92], [0.21, 0.21, 0.055]);
            self.world.get_mut::<Transform>(crest).unwrap().rotation =
                Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
        }
        for i in 0..6 {
            let step = i as f32;
            let width = 5.2 - 0.48 * step;
            let y = base + step * 0.18;
            let roof = self.block(Tile, [x, y, z], [width, 0.22, 2.7 - 0.43 * step]);
            if watch {
                self.world.entity_mut(roof).insert(Foreground);
            }
            for sign in [-1., 1.] {
                self.block(
                    Brass,
                    [x + sign * width * 0.5, y + 0.1, z],
                    [0.16, 0.31, 2.72 - 0.43 * step],
                );
            }
        }
        self.block(Red, [x, base + 1.06, z], [3., 0.17, 0.24]);
        for sign in [-1., 1.] {
            self.block(Brass, [x + sign * 1.51, base + 1.19, z], [0.21, 0.36, 0.28]);
        }
    }
}

pub fn build(world: &mut World) -> Demo {
    let stone = tile([0x383947, 0x575761, 0x78737a, 0x626274, 0x9b9290], [16, 8])?;
    ground(world, &stone)?;
    let mut b = Builder {
        world,
        cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
        materials: [
            stone,
            tile([0x341a26, 0x52282a, 0x833e26, 0x743121, 0xa85b31], [8, 32])?,
            StandardMaterial::matte(ink(0xc73b20), 0.64),
            tile([0x121d32, 0x243449, 0x334b61, 0x273949, 0x496a77], [4, 16])?,
            StandardMaterial::metal(ink(0xf8b646), 0.38).emissive(Vec3::new(0.41, 0.16, 0.018)),
            StandardMaterial::matte(ink(0xff9a35), 0.75).emissive(Vec3::new(3., 0.66, 0.09)),
        ],
    };
    b.cascade();
    b.gate(-6., -3.35, false);
    b.gate(6.23, 1.95, true);
    b.block(Stone, [0., -3.4, -4.], [32., 0.4, 40.]);
    for z in [-1.38, 1.38] {
        for i in -3..=3 {
            if i == 0 && z > 0. {
                continue;
            }
            let x = i as f32 * 1.25;
            for (m, y, w, h) in [
                (Stone, 0.13, 0.32, 0.28),
                (Wood, 0.49, 0.16, 0.64),
                (Brass, 0.83, 0.22, 0.09),
            ] {
                b.block(m, [x, y, z], [w, h, w]);
            }
        }
        for y in [0.3, 0.61] {
            b.block(Wood, [0., y, z], [7.6, 0.096, 0.12]);
        }
    }
    for i in 0..46 {
        let n = noise(i, 9);
        let x = if i % 2 == 0 { 1. } else { -1. } * (2.55 + (n % 22) as f32 * 0.086);
        let z = (n / 27 % 240) as f32 * 0.1 - 14.;
        let w = 0.22 + (n / 737 % 8) as f32 * 0.09;
        b.block(Stone, [x, -2.56, z], [w, w * 0.78, w]);
    }
    Ok(())
}

#[test]
fn unified_ground_culls_internal_material_boundaries() -> Demo {
    use nara_gridmap_3d_bridge::{GridMap3dPlugins, render::GridMapRenderProxy};
    let mut app = App::new();
    app.add_plugin(nara_render_data_3d::RenderData3dPlugin)?;
    app.add_plugins(GridMap3dPlugins)?;
    ground(app.world_mut()?, &StandardMaterial::default())?;
    app.update_with_delta(std::time::Duration::ZERO)?;
    let world = app.world_mut()?;
    let (grid, palette) = world
        .query::<(&GridMap3d, &GridMaterialPalette)>()
        .single(world)?;
    assert_eq!(palette.0.len(), 3);
    for z in -36..=-34 {
        for (x, y) in [(-8, 8), (-9, 9), (-10, 9), (-11, 9), (10, 8)] {
            assert_eq!(grid.cell(P::new(x, y, z)).unwrap().palette_id.get(), 1);
        }
    }
    let mut triangles = 0;
    for (mesh, material) in world
        .query_filtered::<(&Mesh3d, &StandardMaterial), With<GridMapRenderProxy>>()
        .iter(world)
    {
        let mesh = mesh.0.inline_asset().unwrap();
        assert!(mesh.attributes().colors.is_some());
        assert!(
            material
                .0
                .inline_asset()
                .unwrap()
                .descriptor()
                .vertex_alpha_as_ao
        );
        triangles += mesh.draw_triangles().count();
    }
    assert_eq!(triangles, 2 * 10_554);
    Ok(())
}
