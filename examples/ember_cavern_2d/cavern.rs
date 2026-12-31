//! The sanctuary's authored contours, cut stone, and shared logical wall.
use nara::{
    core::{
        geom2d::{LineCap2d, LineJoin2d, Path2d, StrokeStyle2d},
        spline::BezierKnot2d,
    },
    physics2d::TilemapColliderCheckpoint2d,
    prelude::*,
    render2d::{
        material::{SdfPrimitive2d, SdfShape2d, SdfShapeParams, sdf_shape},
        tilemap::{
            TerrainGroupMask, TileAutoLayerDef, TileGridTopology, TileRuleSymmetry, TileTransform,
            TilemapSnapshot,
        },
    },
};

use super::{
    AMBER, CYAN, DemoResult, Preset, VIOLET,
    art::{self, Art, Surface},
    gameplay::Game,
};

pub const SEAM: Vec2 = Vec2::new(244., -163.);
pub const RELIC: Vec2 = Vec2::new(-189., -37.);
pub const PORTAL: Vec2 = Vec2::new(515., -133.);
pub const STELE: Vec2 = Vec2::new(101., -115.);
pub const STELE_SIZE: Vec2 = Vec2::new(146., 224.);
pub const TILE: f32 = 24.;
pub const STONE: TileTerrainId = TileTerrainId(0);
pub const MASONRY: u16 = 0;
pub const RUNES: u16 = 1;
const WALL_GROUP: TerrainGroupMask = TerrainGroupMask(1);
const WALL_SEED: u64 = 0x6557_0cf0;
const LAVA_SURFACE: f32 = -249.;
const WALL_TEST_FROM: Vec2 = Vec2::new(173., -169.);
const WALL_TEST_TO: Vec2 = Vec2::new(333., -169.);

#[derive(Resource)]
pub struct Wall {
    pub entity: Entity,
    rules: TileSetAsset,
    nav: GridNav2d,
    route: Option<GridPath2d>,
    sealed: Option<WallCheckpoint>,
}

struct WallCheckpoint {
    grid: TilemapSnapshot,
    colliders: TilemapColliderCheckpoint2d,
    input: TilemapColliderGrid2d,
}

impl Wall {
    pub fn is_open(&self) -> bool {
        self.route.is_some()
    }

    pub fn route_position(&self, time: f32) -> Option<Vec2> {
        let cells = &self.route.as_ref()?.cells;
        let frame = (time * 5.).rem_euclid((cells.len() - 1) as f32);
        let index = frame as usize;
        let from = self.nav.cell_to_world(cells[index])?;
        let to = self.nav.cell_to_world(cells[index + 1])?;
        Some(from.lerp(to, frame.fract()))
    }

    pub fn remember(&mut self, world: &World) {
        if self.sealed.is_none() && world.get::<TilemapColliders2d>(self.entity).is_some() {
            let map = world.get::<Tilemap>(self.entity).expect("wall tilemap");
            let input = world
                .get::<TilemapColliderGrid2d>(self.entity)
                .expect("wall collision input");
            self.sealed = Some(WallCheckpoint {
                grid: map.checkpoint(),
                colliders: TilemapColliderCheckpoint2d::capture(world),
                input: input.clone(),
            });
        }
    }

    pub fn breach(&mut self, world: &mut World, center: Vec2) -> DemoResult<usize> {
        // Leave the two corbels at the spring of the arch on a keystone hit.
        const RADIUS: f32 = 109.;
        let mut map = world.get_mut::<Tilemap>(self.entity).expect("wall tilemap");
        let grid = map.checkpoint();
        let edited: Vec<_> = grid
            .logical_cells()
            .filter_map(|((x, y), _)| {
                let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5) * TILE;
                (p.distance_squared(center) < RADIUS * RADIUS).then_some(TileCoord::new(x, y))
            })
            .collect();
        for &cell in &edited {
            map.set_terrain(cell, None, &self.rules)?;
        }
        if !edited.is_empty() {
            self.nav.update_tilemap_region(map.mutation_log(), 13.)?;
            self.refresh_route();
            let input = collider_grid(&map);
            world.entity_mut(self.entity).insert(input);
        }
        Ok(edited.len())
    }

    pub fn rewind(&mut self, world: &mut World) -> DemoResult {
        let Some(checkpoint) = &self.sealed else {
            return Ok(());
        };
        checkpoint
            .colliders
            .restore(world)
            .map_err(|entity| format!("missing checkpoint collider {entity:?}"))?;
        let mut map = world.get_mut::<Tilemap>(self.entity).expect("wall tilemap");
        map.restore_checkpoint(&checkpoint.grid);
        self.nav.rebuild_tilemap(map.mutation_log(), 13.)?;
        world
            .entity_mut(self.entity)
            .insert(checkpoint.input.clone());
        self.refresh_route();
        Ok(())
    }

    fn refresh_route(&mut self) {
        self.route = self.nav.world_to_cell(WALL_TEST_FROM).and_then(|from| {
            let to = self.nav.world_to_cell(WALL_TEST_TO)?;
            self.nav
                .find_path_astar(from, to, GridPathOptions::default())
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn wall_ray(world: &World) -> DemoResult<Option<Entity>> {
    let wall = world.resource::<Wall>();
    let children = world
        .get::<TilemapColliders2d>(wall.entity)
        .ok_or("wall collision was not generated")?
        .entities();
    Ok(world
        .resource::<PhysicsWorld2d>()
        .cast_ray_with_predicate(
            WALL_TEST_FROM,
            Vec2::X,
            WALL_TEST_TO.x - WALL_TEST_FROM.x,
            PhysicsQueryFilter2d::default(),
            |entity| children.contains(&entity),
        )?
        .map(|hit| hit.entity))
}

fn collider_grid(map: &Tilemap) -> TilemapColliderGrid2d {
    // The minimal example features expose live grids. Their contents come from the
    // same logical plane consumed by navigation and TilemapOccluder2d.
    let grid = map.mutation_log().snapshot();
    TilemapColliderGrid2d::new(
        map.tile_size,
        grid.logical_cells()
            .filter_map(|((x, y), _)| grid.solid((x, y)).then_some((x, y, TileCollision2d::SOLID))),
    )
}

fn wall(world: &mut World, art: &Art) -> DemoResult {
    use TileNeighborMatch::{Empty, Group, NotGroup};
    let candidate = |tile| TileRuleCandidate {
        tile: TileIndex(tile),
        weight: 1,
        transform: TileTransform::IDENTITY,
    };
    let mut rules: Vec<_> = art::DUAL_MASKS
        .into_iter()
        .enumerate()
        .map(|(tile, mask)| TileAutotileRule {
            terrain: STONE,
            priority: 0,
            layer: MASONRY,
            chance: 10_000,
            symmetry: TileRuleSymmetry::Rotate4,
            extra_neighbors: Vec::new(),
            dual_corners: Some(std::array::from_fn(|bit| {
                if mask & (1 << bit) != 0 {
                    Group(WALL_GROUP)
                } else {
                    NotGroup(WALL_GROUP)
                }
            })),
            neighbors: Default::default(),
            candidates: vec![candidate(tile as u32)],
        })
        .collect();
    // Carve runes into the protected spine and let moss grow on either exposed face.
    let stone = Group(WALL_GROUP);
    for (tile, chance, east) in [(7, 3_300, stone), (6, 2_500, Empty)] {
        rules.push(TileAutotileRule {
            terrain: STONE,
            priority: 0,
            layer: RUNES,
            chance,
            symmetry: TileRuleSymmetry::MirrorX,
            extra_neighbors: vec![([0, 2], stone)],
            dual_corners: None,
            neighbors: TileRuleNeighbors::cardinal(stone, east, stone, stone),
            candidates: vec![candidate(tile)],
        });
    }
    let rules = TileSetAsset {
        image: "0193a101-0000-7000-8000-000000000001".parse()?,
        layout: TileAtlasLayout::grid(
            Vec2::splat(art::MASONRY_TEXELS as f32),
            art::ATLAS_TILE_COUNT,
            1,
        )
        .with_margin(Vec2::ONE)
        .with_spacing(Vec2::splat(2.)),
        maps: Default::default(),
        sampler: SamplerDescriptor::LINEAR_CLAMP,
        animations: Vec::new(),
        tiles: vec![TileDefinition::default(); art::ATLAS_TILE_COUNT as usize],
        terrains: vec![TileTerrain {
            name: "Carved basalt".into(),
            default_tile: TileIndex(5),
            group_mask: WALL_GROUP,
            collision: TileDefinition {
                solid: true,
                ..Default::default()
            },
        }],
        auto_layers: vec![
            TileAutoLayerDef {
                id: MASONRY,
                name: "Ashlar".into(),
                topology: TileGridTopology::DualGrid,
                z_order_offset: 0,
            },
            TileAutoLayerDef {
                id: RUNES,
                name: "Runes and moss".into(),
                topology: TileGridTopology::Standard,
                z_order_offset: 1,
            },
        ],
        rules,
    };
    let tileset = TileSet::from_asset(art.masonry.color, &rules)?
        .with_normal_map(art.masonry.normal)
        .with_specular_roughness_map(art.masonry.specular_roughness)
        .with_mask_map(art.rune_mask);
    let mut map = Tilemap::new(Vec2::splat(TILE))
        .with_tileset(add_asset(world, tileset)?)
        .with_layer(4);
    map.refresh_terrain_tiles(&rules, WALL_SEED)?;
    for y in -10..=8 {
        let wing = if matches!(y, -10 | -9 | -3 | -2 | 6..=8) {
            1
        } else {
            0
        };
        for x in 9 - wing..=11 + wing {
            map.set_terrain(TileCoord::new(x, y), Some(STONE), &rules)?;
        }
    }
    let live = collider_grid(&map);
    let mut nav = GridNav2d::new(15, 8, TILE, Vec2::new(120., -216.))?;
    nav.rebuild_tilemap(map.mutation_log(), 13.)?;
    let entity = world
        .spawn((
            map,
            LightSurface2d {
                specular: Color::rgb(0.22, 0.21, 0.25),
                roughness: 0.9,
                ..Default::default()
            },
            live,
            // Three local units expose four bevel texels on the 32-texel ashlar.
            // Cut back the rounded single-corner mask at the ends of each ledge.
            TilemapOccluder2d::new()
                .with_inset(3.0)
                .with_corner_chamfer(11.0),
            Emissive2d {
                color: Color::rgb(0.49, 0.8, 0.21),
                intensity: 0.65,
                gi_strength: 0.,
                mask_channel: LightMaskChannel2d::R,
            },
        ))
        .id();
    let mut wall = Wall {
        entity,
        rules,
        nav,
        route: None,
        sealed: None,
    };
    wall.refresh_route();
    world.insert_resource(wall);
    Ok(())
}

#[derive(Component, Clone, Copy)]
pub struct TerrainSkin {
    fill: Surface,
    frieze: Surface,
}

pub fn skin_terrain(
    mut commands: Commands,
    terrains: Query<
        (
            Entity,
            &TerrainSkin,
            &SplineTerrainCache2d,
            &SplineTerrainCollisionOutline2d,
        ),
        Changed<SplineTerrainCache2d>,
    >,
    mut meshes: Query<&mut Mesh2d>,
) {
    for (entity, skin, cache, outline) in &terrains {
        commands
            .entity(entity)
            .insert(Collider2d::polyline(outline.polyline()));
        for (index, &child) in cache.children().iter().enumerate() {
            if let Ok(mut mesh) = meshes.get_mut(child) {
                let surface = if index == 0 { skin.fill } else { skin.frieze };
                mesh.texture = Some(surface.color.into());
                commands.entity(child).insert(LightSurface2d {
                    normal_map: Some(surface.normal.into()),
                    normal_scale: 0.85,
                    ..stone_finish(surface)
                });
            }
        }
    }
}

fn terrain(
    world: &mut World,
    art: &Art,
    points: &[(f32, f32)],
    back: Option<f32>,
    tint: Color,
) -> DemoResult {
    let mut points: Vec<_> = points.iter().copied().map(Vec2::from).collect();
    if let Some(y) = back {
        points.extend([
            Vec2::new(points[points.len() - 1].x, y),
            Vec2::new(points[0].x, y),
        ]);
    }
    let n = points.len();
    let knots: Vec<_> = (0..n)
        .map(|i| {
            let position = points[i];
            let a = points[(i + n - 1) % n];
            let b = points[(i + 1) % n];
            let tangent = if back.is_some() && (i == 0 || i >= n - 3) {
                Vec2::ZERO
            } else {
                (b - a).normalize_or_zero()
            };
            BezierKnot2d {
                position,
                handle_in: position - tangent * (position.distance(a) * 0.29).min(33.),
                handle_out: position + tangent * (position.distance(b) * 0.29).min(33.),
            }
        })
        .collect();
    let spline = nara::scene::Spline2d::try_bezier(knots, true)?;
    let (min, max) = spline.bounds();
    let length = spline.total_length();
    let edge = |min_angle_deg, max_angle_deg, thickness, band, priority| TerrainEdgeRange2d {
        min_angle_deg,
        max_angle_deg,
        thickness,
        offset: -2.,
        uv_scale: 1. / (length * 0.54),
        sprite_region: Some(Vec4::new(0., band, 0.54, 0.458)),
        priority,
    };
    world.spawn((
        spline,
        Transform::IDENTITY,
        TerrainSkin {
            fill: art.basalt,
            frieze: art.frieze,
        },
        SplineTerrain2d {
            profile: TerrainProfile2d {
                fill_tint: tint,
                fill_uv_scale: (max - min).recip(),
                corner_mode: TerrainCornerMode2d::Bevel,
                edges: vec![
                    edge(0., 360., 12., 0.521, 0),
                    edge(41., 137., 15., 0.015, 1),
                ],
                ..Default::default()
            },
            curve_tolerance: 0.65,
            generate_collider: true,
            generate_occluder: true,
            occluder_max_vertices: 64,
            layer: 1,
            ..Default::default()
        },
    ));
    Ok(())
}

fn architecture(world: &mut World, art: &Art) -> DemoResult {
    terrain(
        world,
        art,
        &[
            (-704., -177.),
            (-629., -196.),
            (-564., -210.),
            (-534., -248.),
            (-499., -309.),
            (-447., -333.),
            (-394., -319.),
            (-357., -279.),
            (-328., -224.),
            (-277., -204.),
            (-219., -209.),
            (-161., -221.),
            (-102., -219.),
            (-44., -206.),
            (15., -211.),
            (68., -229.),
            (125., -232.),
            (186., -223.),
            (245., -225.),
            (300., -226.),
            (369., -221.),
            (437., -195.),
            (509., -217.),
            (564., -223.),
            (629., -197.),
            (714., -176.),
        ],
        Some(-475.),
        Color::rgb(1.16, 1.10, 1.07),
    )?;
    terrain(
        world,
        art,
        &[
            (-704., 193.),
            (-633., 215.),
            (-596., 195.),
            (-563., 226.),
            (-528., 195.),
            (-498., 136.),
            (-478., 211.),
            (-436., 244.),
            (-400., 214.),
            (-369., 249.),
            (-316., 282.),
            (-259., 290.),
            (-198., 313.),
            (-134., 301.),
            (-73., 278.),
            (-16., 292.),
            (51., 261.),
            (108., 238.),
            (137., 192.),
            (170., 228.),
            (203., 220.),
            (225., 167.),
            (266., 156.),
            (302., 177.),
            (346., 226.),
            (401., 243.),
            (448., 220.),
            (478., 168.),
            (514., 213.),
            (561., 235.),
            (611., 221.),
            (653., 186.),
            (714., 208.),
        ],
        Some(452.),
        Color::rgb(0.89, 0.85, 1.06),
    )?;
    terrain(
        world,
        art,
        &[
            (-260., -85.),
            (-246., -71.),
            (-212., -73.),
            (-181., -80.),
            (-146., -64.),
            (-114., -70.),
            (-93., -91.),
            (-124., -107.),
            (-154., -127.),
            (-174., -113.),
            (-204., -143.),
            (-223., -116.),
            (-252., -109.),
        ],
        None,
        Color::rgb(1.21, 1.11, 1.04),
    )?;
    Ok(())
}

fn stone_finish(surface: Surface) -> LightSurface2d {
    LightSurface2d {
        specular: Color::rgb(0.26, 0.28, 0.32),
        roughness: 0.86,
        specular_roughness_map: Some(surface.specular_roughness.into()),
        ..Default::default()
    }
}

fn stone(world: &mut World, surface: Surface, position: Vec2, size: Vec2, layer: i32, tint: Color) {
    world.spawn((
        Transform::from_xy(position.x, position.y),
        stone_finish(surface),
        Sprite::from_image(surface.color, size)
            .with_normal_map(surface.normal)
            .with_tint(tint)
            .with_layer(layer),
    ));
}

fn shape_mesh(world: &mut World, points: &[Vec2], color: Color, layer: i32) -> DemoResult<Mesh2d> {
    let geometry = Mesh2dAsset::polygon(points, color)?;
    Ok(Mesh2d::new(add_asset(world, geometry)?).with_layer(layer))
}

fn spring_and_sparks(world: &mut World) {
    // The generated water mesh has z_order 1. Keep the copy at z 0 on layer 0.
    world.spawn(BackBufferCopy2d::default());
    world.spawn((
        Transform::from_xyz(541., -198., 1.),
        WaterSurface2d {
            clock: SimClock::Fixed,
            shallow_color: Color::rgba(0.04, 0.84, 0.92, 0.42),
            deep_color: Color::rgba(0.035, 0.06, 0.32, 0.88),
            foam_color: Color::rgba(0.57, 1.35, 1.5, 0.94),
            reflection_strength: 0.48,
            refraction_strength: 0.004,
            caustics_strength: 0.24,
            foam_thickness: 0.055,
            max_displacement: 7.,
            ..WaterSurface2d::new(154., 25.)
        },
    ));
    for (x, y, span, seed, speed, tint) in [
        (
            -430.,
            LAVA_SURFACE,
            81.,
            0x1a7a,
            76.,
            Color::rgb(2.8, 0.61, 0.09),
        ),
        (531., -193., 66., 0x5a17, 32., Color::rgb(0.22, 1.37, 1.8)),
    ] {
        world.spawn((
            Transform::from_xy(x, y),
            GpuParticleEmitter2d {
                max_particles: 128,
                initial_burst: 18,
                emission_rate: 27.,
                seed,
                shape: GpuParticleSpawnShape2d::Edge { half_length: span },
                lifetime_min: 0.8,
                lifetime_max: 2.4,
                speed_min: speed * 0.55,
                speed_max: speed,
                spread_radians: 0.78,
                gravity: Vec2::new(3., 9.),
                drag: 0.32,
                start_size: 2.6,
                end_size: 0.6,
                start_color: tint.with_alpha(0.84),
                end_color: tint.with_alpha(0.),
                alpha_mode: AlphaMode::Blend(BlendMode::Additive),
                layer: 3,
                ..Default::default()
            },
        ));
    }
}

fn lava(world: &mut World, art: &Art) -> DemoResult {
    let points = [
        (-530., -252.),
        (-519., LAVA_SURFACE),
        (-486., -252.),
        (-445., -249.),
        (-406., -253.),
        (-364., -248.),
        (-346., -252.),
        // Keep the emissive hull inside the trough, under the moss lip.
        (-358., -277.),
        (-375., -300.),
        (-394., -317.),
        (-420., -327.),
        (-447., -331.),
        (-474., -324.),
        (-499., -307.),
        (-516., -282.),
    ]
    .map(Vec2::from);
    let mesh = shape_mesh(world, &points, Color::WHITE, -2)?
        .with_texture(art.lava)
        .with_z_order(-1.);
    world.spawn((
        mesh,
        Transform::IDENTITY,
        Emissive2d {
            color: AMBER,
            intensity: 1.12,
            gi_strength: 4.0,
            ..Default::default()
        },
    ));
    for (i, (x, y, w)) in [
        (-508., -253., 37.),
        (-456., -254., 53.),
        (-392., -255., 44.),
        (-359., -252., 19.),
    ]
    .into_iter()
    .enumerate()
    {
        world.spawn((
            Transform::from_xy(x, y),
            Sprite::from_color(Vec2::new(w, 1.5), Color::rgb(2.2, 1.28, 0.44)).with_layer(-1),
            Unlit2d,
            Motion::Dust {
                base: Vec2::new(x, y),
                phase: i as f32 * 2.1,
                travel: 2.,
            },
        ));
    }
    Ok(())
}

fn brazier(world: &mut World, art: &Art, x: f32, y: f32, ceiling: f32, scale: f32) -> DemoResult {
    for side in [-1., 1.] {
        let bottom = Vec2::new(x + side * 36. * scale, y + 4.);
        let top = Vec2::new(x + side * 15. * scale, ceiling);
        let delta = top - bottom;
        let p = bottom.midpoint(top);
        world.spawn((
            Transform::from_xy(p.x, p.y).with_rotation_z(-delta.x.atan2(delta.y)),
            Sprite::from_color(Vec2::new(2., delta.length()), Color::from_hex(0x4d404d))
                .with_layer(-7),
            Unlit2d,
        ));
        let count = (delta.length() / 11.) as u32;
        for i in 0..count {
            let p = bottom.lerp(top, i as f32 / count as f32);
            world.spawn((
                Transform::from_xy(p.x, p.y),
                Sprite::from_color(Vec2::new(4., 2.), Color::from_hex(0x8a716a)).with_layer(-6),
                Unlit2d,
            ));
        }
    }
    let parent = world.spawn(Transform::IDENTITY).id();
    fire_bowl(world, art, parent, x, y, scale)
}

fn fire_bowl(
    world: &mut World,
    art: &Art,
    parent: Entity,
    x: f32,
    y: f32,
    scale: f32,
) -> DemoResult {
    let bowl = [
        (-44., 5.),
        (44., 5.),
        (32., -8.),
        (15., -15.),
        (-15., -15.),
        (-33., -8.),
    ]
    .map(|p| Vec2::from(p) * scale + Vec2::new(x, y));
    let bowl = shape_mesh(world, &bowl, Color::from_hex(0xa97458), 2)?;
    world.spawn((bowl, ChildOf(parent)));
    world.spawn((
        ChildOf(parent),
        Transform::from_xy(x, y + 4. * scale),
        Sprite::from_color(Vec2::new(86., 3.) * scale, Color::from_hex(0xf0c076)).with_layer(3),
        Unlit2d,
    ));
    let bracket = [
        (-29., -7.),
        (29., -7.),
        (10., -14.),
        (0., -23.),
        (-10., -14.),
    ]
    .map(|p| Vec2::from(p) * scale + Vec2::new(x, y));
    let bracket = shape_mesh(world, &bracket, Color::from_hex(0x775036), 3)?;
    world.spawn((bracket, ChildOf(parent)));
    let base = Vec2::new(x, y + 39. * scale);
    world.spawn((
        ChildOf(parent),
        Transform::from_xy(base.x, base.y),
        Sprite::from_image(art.flame, Vec2::new(82., 88.) * scale)
            .with_layer(2)
            .with_tint(Color::rgb(2.1, 1.28, 0.68)),
        SdfShape2d {
            primitive: SdfPrimitive2d::Ellipse {
                radii: Vec2::new(30., 39.) * scale,
            },
            ..Default::default()
        },
        Emissive2d {
            color: AMBER,
            intensity: 1.25,
            gi_strength: 5.8,
            ..Default::default()
        },
        Motion::Flame {
            base,
            phase: x * 0.017,
        },
    ));
    Ok(())
}

fn crystals(world: &mut World, relief: Entity) -> DemoResult {
    let vault = world.spawn(Transform::IDENTITY).id();
    let cluster = [
        (421., -207., 44., 139., -28.),
        (380., -212., 35., 102., -28.),
        (454., -205., 44., 167., 19.),
        (486., -210., 30., 83., 28.),
        (400., -208., 27., 76., -19.),
        (550., -217., 47., 185., 39.),
        (584., -207., 33., 123., 46.),
        (535., -216., 24., 80., -9.),
        (596., -204., 27., 92., 30.),
    ];
    let spires = [
        (189., -223., 33., 139., 3.),
        (197., -222., 19., 96., 10.),
        (184., -222., 15., 67., -9.),
    ];
    for (i, (x, y, width, height, lean)) in cluster.into_iter().chain(spires).enumerate() {
        let close_up = i >= cluster.len();
        let parent = if close_up { relief } else { vault };
        let base = Vec2::new(x, y);
        let top = base + Vec2::new(lean, height);
        let left = base + Vec2::new(lean * 0.69 - width * 0.5, height * 0.68);
        let right = base + Vec2::new(lean * 0.79 + width * 0.5, height * 0.82);
        let notch = base + Vec2::new(lean * 0.85, height * 0.80);
        let blue = (5..cluster.len()).contains(&i);
        let deep = if blue { 0x334c85 } else { 0x13526d };
        let light = if blue {
            Color::rgb(0.13, 0.47, 1.0)
        } else {
            CYAN
        };
        let hull = shape_mesh(
            world,
            &[
                base - Vec2::X * (width * 0.31),
                left,
                top,
                right,
                base + Vec2::X * (width * 0.36),
            ],
            Color::from_hex(deep),
            -3,
        )?;
        world.spawn((hull, ChildOf(parent)));
        let facet = shape_mesh(
            world,
            &[base, left.lerp(notch, 0.23), top, notch],
            Color::from_hex(0x67cbd1),
            -2,
        )?;
        world.spawn((
            ChildOf(parent),
            facet,
            Emissive2d {
                color: light,
                intensity: 0.84,
                gi_strength: if close_up { 5.6 } else { 5.1 },
                ..Default::default()
            },
        ));
        let edge = shape_mesh(
            world,
            &[left, top, top.lerp(notch, 0.36), left.lerp(base, 0.53)],
            Color::rgb(0.16, 0.70, 0.86),
            -1,
        )?;
        world.spawn((edge, ChildOf(parent), Unlit2d));
    }
    Ok(())
}

pub fn sdf(
    world: &mut World,
    parent: Option<Entity>,
    p: Vec2,
    shape: SdfShape2d,
    glow: f32,
    glow_color: Color,
) -> DemoResult<Entity> {
    let params = SdfShapeParams {
        glow_radius: glow,
        glow_color,
        ..shape.into()
    };
    let params = SdfShapeParams {
        quad_size: params.quad_size + Vec2::splat(2. * glow + 4.),
        ..params
    };
    let mut entity = world.spawn((
        Transform::from_xy(p.x, p.y),
        Sprite::from_color(params.quad_size, Color::WHITE).with_layer(shape.layer),
        sdf_shape(params)?,
        shape,
        Unlit2d,
    ));
    if let Some(parent) = parent {
        entity.insert(ChildOf(parent));
    }
    Ok(entity.id())
}

fn glyph(world: &mut World) -> DemoResult {
    let center = Vec2::new(-92., 101.);
    for (radius, fill, trim, layer) in [
        (57., 0x332932, 0x916548, -5),
        (51., 0x172b2c, 0xb49460, -4),
        (39., 0x203235, 0x765337, -3),
    ] {
        sdf(
            world,
            None,
            center,
            SdfShape2d {
                primitive: SdfPrimitive2d::Circle { radius },
                fill_color: Color::from_hex(fill),
                stroke_color: Color::from_hex(trim),
                stroke_width: 1.5,
                layer,
                ..Default::default()
            },
            0.,
            Color::WHITE.with_alpha(0.),
        )?;
    }
    let flower = [
        (-50., 0.),
        (-26., 14.),
        (-22., 36.),
        (0., 23.),
        (22., 36.),
        (26., 14.),
        (50., 0.),
        (26., -14.),
        (22., -36.),
        (0., -23.),
        (-22., -36.),
        (-26., -14.),
    ]
    .map(Vec2::from);
    let mut path = Path2d::from_polygon(&flower, true)?;
    path.move_to(Vec2::new(0., 16.))?;
    path.cubic_to(
        Vec2::new(19., 15.),
        Vec2::new(19., -15.),
        Vec2::new(0., -16.),
    )?;
    path.cubic_to(
        Vec2::new(-19., -15.),
        Vec2::new(-19., 15.),
        Vec2::new(0., 16.),
    )?;
    path.close()?;
    world.spawn((
        Transform::from_xy(center.x, center.y).with_scale(Vec3::splat(1.1)),
        RenderOrder2d {
            layer: -2,
            ..Default::default()
        },
        VectorShape2d::new(
            path,
            PathStyle2d {
                aa_feather_px: 1.,
                fill: Some(Color::from_hex(0x467567).to_array()),
                stroke: Some((
                    StrokeStyle2d {
                        width: 1.5,
                        cap: LineCap2d::Round,
                        join: LineJoin2d::Round,
                        ..Default::default()
                    },
                    Color::from_hex(0xdbba77).to_array(),
                )),
                ..Default::default()
            },
        ),
        Unlit2d,
    ));
    Ok(())
}

fn shrine(world: &mut World) -> DemoResult {
    let gold = Color::rgb(1.8, 0.96, 0.24);
    let relic = world
        .spawn((
            CanvasGroup2d::default(),
            Transform::from_xy(RELIC.x, RELIC.y),
            Motion::Relic,
            Visibility::Inherited,
        ))
        .id();
    let star = sdf(
        world,
        Some(relic),
        Vec2::ZERO,
        SdfShape2d {
            primitive: SdfPrimitive2d::Star {
                outer_radius: 20.,
                inner_radius: 8.6,
                points: 5,
            },
            fill_color: gold,
            stroke_color: Color::rgb(2.6, 1.74, 0.61),
            stroke_width: 1.25,
            layer: 7,
            ..Default::default()
        },
        14.,
        gold.with_alpha(0.46),
    )?;
    world.entity_mut(star).insert(Motion::Turn(0.83));
    let ring = world
        .spawn((
            CanvasGroup2d::default().with_opacity(0.91),
            Transform::from_xy(PORTAL.x, PORTAL.y),
        ))
        .id();
    for (outer, inner, color) in [
        (58., 55., Color::rgb(0.50, 0.36, 1.16)),
        (49., 48., Color::rgb(0.19, 0.49, 0.78)),
        (15., 7., VIOLET),
    ] {
        let id = sdf(
            world,
            Some(ring),
            Vec2::ZERO,
            SdfShape2d {
                primitive: SdfPrimitive2d::Ring {
                    outer_radius: outer,
                    inner_radius: inner,
                },
                fill_color: color,
                layer: 2,
                ..Default::default()
            },
            13.,
            color.with_alpha(0.41),
        )?;
        if outer < 20. {
            world.entity_mut(id).insert(Emissive2d {
                color: VIOLET,
                intensity: 2.0,
                gi_strength: 3.1,
                ..Default::default()
            });
        }
    }
    for i in 0..12 {
        let p = Vec2::from_angle(i as f32 * std::f32::consts::TAU / 12.) * 63.;
        sdf(
            world,
            Some(ring),
            p,
            SdfShape2d {
                primitive: SdfPrimitive2d::RegularPolygon {
                    radius: 2.7,
                    sides: 4,
                },
                fill_color: Color::rgb(0.38, 1.05, 1.17),
                layer: 3,
                ..Default::default()
            },
            5.,
            CYAN.with_alpha(0.25),
        )?;
    }
    let runes = world
        .spawn(CanvasGroup2d::default().with_opacity(0.93))
        .id();
    for (x, y, height) in [(-230., -62., 25.), (-144., -53., 31.), (-120., -64., 20.)] {
        sdf(
            world,
            Some(runes),
            Vec2::new(x, y),
            SdfShape2d {
                primitive: SdfPrimitive2d::RoundedRect {
                    size: Vec2::new(11., height),
                    radii: Vec4::new(4., 4., 1.5, 1.5),
                },
                fill_color: Color::from_hex(0x204d51),
                stroke_color: Color::rgb(0.32, 0.92, 0.63),
                stroke_width: 0.85,
                layer: 2,
                ..Default::default()
            },
            8.,
            Color::rgba(0.07, 0.65, 0.34, 0.28),
        )?;
    }
    Ok(())
}

#[derive(Component)]
pub enum Motion {
    Relief,
    Relic,
    Turn(f32),
    Flame { base: Vec2, phase: f32 },
    Dust { base: Vec2, phase: f32, travel: f32 },
}

pub fn animate(
    game: Res<Game>,
    mut art: Query<(&Motion, &mut Transform, Option<&mut Visibility>)>,
) {
    for (motion, mut pose, visibility) in &mut art {
        let time = game.time;
        match *motion {
            Motion::Relief => {
                if let Some(mut visible) = visibility {
                    *visible = if game.preset == Preset::Relief {
                        Visibility::Inherited
                    } else {
                        Visibility::Hidden
                    };
                }
            }
            Motion::Relic => {
                pose.set_xy(RELIC + Vec2::Y * (time * 2.4).sin() * 4.5);
                if let Some(mut visible) = visibility {
                    *visible = if game.has_relic {
                        Visibility::Hidden
                    } else {
                        Visibility::Inherited
                    };
                }
            }
            Motion::Turn(rate) => pose.rotation = Quat::from_rotation_z(time * rate + 0.3),
            Motion::Flame { base, phase } => {
                let wave = (time * 7.1 + phase).sin();
                pose.set_xy(base + Vec2::new(wave * 2.2, wave * 1.3));
                pose.scale.y = 1. + 0.065 * wave;
            }
            Motion::Dust {
                base,
                phase,
                travel,
            } => {
                pose.set_xy(
                    base + Vec2::new((time * 0.69 + phase).sin(), (time * 0.83 + phase).cos())
                        * travel,
                );
            }
        }
    }
}

pub fn build(world: &mut World, art: &Art) -> DemoResult {
    stone(
        world,
        art.backdrop,
        Vec2::ZERO,
        Vec2::new(1480., 870.),
        -30,
        Color::WHITE,
    );
    for (x, y, w, h, tint) in [
        (-420., -22., 302., 383., 0.70),
        (-92., -22., 359., 401., 1.03),
        (467., -49., 321., 338., 1.10),
        (52., -87., 210., 280., 0.74),
    ] {
        stone(
            world,
            art.arch,
            Vec2::new(x, y),
            Vec2::new(w, h),
            -12,
            Color::rgb(tint, tint, tint),
        );
    }
    for (x, y, w, h) in [
        (-584., -99., 78., 241.),
        (-306., -104., 73., 215.),
        (-11., -86., 77., 257.),
        (338., -100., 68., 244.),
        (612., -85., 65., 232.),
    ] {
        stone(
            world,
            art.stele,
            Vec2::new(x, y),
            Vec2::new(w, h),
            -7,
            Color::rgb(0.69, 0.74, 0.85),
        );
    }
    stone(world, art.stele, STELE, STELE_SIZE, -5, Color::WHITE);
    architecture(world, art)?;
    wall(world, art)?;
    lava(world, art)?;
    spring_and_sparks(world);
    brazier(world, art, -417., -59., 236., 1.0)?;
    brazier(world, art, -92., -43., 286., 0.81)?;
    let relief = world
        .spawn((Motion::Relief, Transform::IDENTITY, Visibility::Hidden))
        .id();
    fire_bowl(world, art, relief, -11., -129., 0.55)?;
    crystals(world, relief)?;
    glyph(world)?;
    shrine(world)?;
    for (i, (x, y, scale)) in [
        (-610., -183., 1.28),
        (-556., -194., 0.72),
        (-305., -201., 0.8),
        (-250., -190., 0.76),
        (-247., -59., 0.73),
        (-104., -62., 0.62),
        (-44., -190., 0.81),
        (41., -195., 0.83),
        (169., -205., 0.98),
        (354., -206., 0.82),
        (456., -188., 0.90),
        (565., -208., 0.94),
        (618., -184., 1.22),
    ]
    .into_iter()
    .enumerate()
    {
        world.spawn((
            Transform::from_xy(x, y),
            Sprite::from_image(art.fern, Vec2::new(44., 48.) * scale)
                .with_flip_x(i % 2 == 0)
                .with_layer(2),
        ));
    }
    for i in 0..104 {
        let x = 1248. * art::grain(i, 117) - 624.;
        let y = 446. * art::grain(i, 321) - 220.;
        let c = if x < 112. {
            Color::from_hex(0xedaa6e)
        } else {
            Color::from_hex(0x92dccf)
        };
        let radius = 1.1 + art::grain(i, 898) * 2.1;
        let alpha = 0.20 + 0.38 * art::grain(i, 78);
        let base = Vec2::new(x, y);
        world.spawn((
            Transform::from_xy(x, y),
            Sprite::from_color(Vec2::new(radius * 0.74, radius), c.with_alpha(alpha)).with_layer(0),
            Unlit2d,
            Motion::Dust {
                base,
                phase: i as f32 * 2.03,
                travel: 6. + 11. * art::grain(i, 91),
            },
        ));
    }
    Ok(())
}

pub fn in_lava(p: Vec2) -> bool {
    (-533. ..-334.).contains(&p.x) && p.y < LAVA_SURFACE + 18.
}
