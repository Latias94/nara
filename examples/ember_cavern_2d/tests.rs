#![forbid(unsafe_code)]

use super::*;
use ButtonTransitionPhase::{Pressed, Released};
use KeyCode::*;
use cavern::{MASONRY, RUNES, STONE, Wall};
use gameplay::Game;
use nara::render2d::{
    mesh2d::{DynamicBlend2d, DynamicMesh2d},
    tilemap::TileGridTopology,
};

fn step(app: &mut App, n: usize) -> DemoResult {
    for _ in 0..n {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
    }
    Ok(())
}
fn scene() -> DemoResult<(App, Entity)> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let camera = configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.init_resource::<runner::Keys>()?
        .add_systems(First, runner::inject.before(InputSet::ProjectInput))?;
    step(&mut app, 24)?;
    Ok((app, camera))
}
fn input(app: &mut App, keys: &[(KeyCode, ButtonTransitionPhase)]) -> DemoResult {
    app.world_mut()?
        .resource_mut::<runner::Keys>()
        .0
        .extend_from_slice(keys);
    step(app, 1)
}
fn tap(app: &mut App, key: KeyCode) -> DemoResult {
    input(app, &[(key, Pressed), (key, Released)])
}

#[test]
fn sanctuary_geometry_and_lighting() -> DemoResult {
    let (mut app, camera) = scene()?;
    let world = app.world();
    let wall = world.resource::<Wall>();
    let map = world.get::<Tilemap>(wall.entity).unwrap();
    assert_eq!(map.checkpoint().logical_cells().count(), 71);
    assert!(
        map.auto_layers()
            .any(|l| l.id == MASONRY && l.topology == TileGridTopology::DualGrid)
    );
    assert_eq!(map.terrain_at(TileCoord::new(10, -7)), Some(STONE));
    assert_eq!(
        map.auto_cell(MASONRY, TileCoord::new(10, -7)).unwrap().tile,
        TileIndex(5)
    );
    let mut accents = [0; 2];
    for ((x, y), _) in map.checkpoint().logical_cells() {
        if let Some(cell) = map.auto_cell(RUNES, TileCoord::new(x, y)) {
            match cell.tile {
                TileIndex(6) => accents[0] += 1,
                TileIndex(7) => accents[1] += 1,
                other => panic!("unexpected wall accent {other:?}"),
            }
        }
    }
    assert_eq!(accents, [5, 3]);
    let mut terrain = world
        .try_query::<(
            &SplineTerrainCache2d,
            &SplineTerrainCollisionOutline2d,
            &Collider2d,
            &LightOccluder2d,
        )>()
        .unwrap();
    assert_eq!(terrain.iter(world).count(), 3);
    for (cache, outline, _, _) in terrain.iter(world) {
        assert!(outline.closed && cache.children().len() > 1);
        for child in cache.children() {
            assert!(world.get::<Mesh2d>(*child).unwrap().texture.is_some());
            let surface = world.get::<LightSurface2d>(*child).unwrap();
            assert!(surface.normal_map.is_some());
            assert!(surface.specular_roughness_map.is_some());
            assert_ne!(surface.specular, Color::BLACK);
        }
    }
    assert_eq!(
        world
            .try_query::<(&VectorShape2d, &Mesh2d, &GlobalTransform)>()
            .unwrap()
            .iter(world)
            .count(),
        1
    );
    let (_, arc, _) = world
        .try_query::<(&gameplay::Aim, &DynamicMesh2d, &GlobalTransform)>()
        .unwrap()
        .single(world)?;
    assert!(!arc.indices.is_empty());
    assert_eq!(arc.draws[0].blend, DynamicBlend2d::Normal);
    assert!(
        world
            .try_query::<&DynamicMesh2d>()
            .unwrap()
            .iter(world)
            .any(|m| m
                .draws
                .iter()
                .any(|d| d.two_color && d.blend == DynamicBlend2d::Additive))
    );
    let stele = world
        .try_query::<(&Sprite, &Transform, &LightSurface2d)>()
        .unwrap()
        .iter(world)
        .find(|(sprite, t, _)| t.xy() == cavern::STELE && sprite.size == cavern::STELE_SIZE)
        .unwrap();
    assert_ne!(stele.2.specular, Color::BLACK);
    assert!(stele.2.specular_roughness_map.is_some());
    let stele = stele.0;
    let normals = world
        .resource::<Assets<ImageAsset>>()
        .get(stele.normal_map.unwrap())
        .unwrap();
    let red = |x: usize| normals.pixels()[(112 * normals.extent().width as usize + x) * 4];
    assert!(red(63).abs_diff(red(64)) < 16);
    assert!(red(41) < red(50) && red(50) < red(63));
    assert!(red(64) < red(77) && red(77) < red(86));
    assert!(red(41) < 60 && red(86) > 195);
    let gi = world.get::<Gi2dSettings>(camera).unwrap();
    assert!(gi.enabled && gi.use_normal_direction && gi.cascade_count == 6);
    assert_eq!(gi.solver, Gi2dSolver::RadianceCascades);
    input(
        &mut app,
        &[(KeyG, Pressed), (KeyP, Pressed), (Digit3, Pressed)],
    )?;
    let world = app.world();
    assert!(!world.get::<Gi2dSettings>(camera).unwrap().enabled);
    assert!(matches!(
        world.get::<LightingRaster2d>(camera).unwrap().snap,
        LightingSnap2d::WorldTexel { .. }
    ));
    assert_eq!(
        world.get::<Transform>(camera).unwrap().xy(),
        Preset::Relief.framing().0
    );
    Ok(())
}

fn blocks_light(world: &World) -> bool {
    let id = world.resource::<Wall>().entity;
    world
        .get::<TilemapOccluder2d>(id)
        .unwrap()
        .capture(
            world.get::<Tilemap>(id).unwrap(),
            world.get::<GlobalTransform>(id).unwrap(),
        )
        .iter()
        .any(|o| o.min.cmple(cavern::SEAM).all() && o.max.cmpge(cavern::SEAM).all())
}

#[test]
fn bomb_retiles_and_rewind_restores_checkpoint() -> DemoResult {
    let (mut app, _) = scene()?;
    let id = app.world().resource::<Wall>().entity;
    let tiles = |world: &World| world.get::<Tilemap>(id).unwrap().checkpoint();
    let sealed = tiles(app.world());
    let collider = cavern::wall_ray(app.world())?.unwrap();
    assert!(blocks_light(app.world()));
    let center = TileCoord::new(10, -7);
    for key in [Space, KeyE] {
        tap(&mut app, key)?;
        for _ in 0..80 {
            if app.world().resource::<Wall>().is_open() {
                break;
            }
            step(&mut app, 1)?;
        }
        step(&mut app, runner::IMPACT_TICKS)?;
        let world = app.world();
        let map = world.get::<Tilemap>(id).unwrap();
        assert!(world.resource::<Wall>().route_position(0.).is_some());
        assert!(map.terrain_at(center).is_none());
        assert!(map.auto_cell(RUNES, center).is_none());
        for x in 8..=12 {
            assert_eq!(
                map.terrain_at(TileCoord::new(x, -3)).is_some(),
                x == 8 || x == 12
            );
        }
        check_wave(world);
        assert_ne!(
            map.auto_cell(MASONRY, center).map(|c| c.tile),
            Some(TileIndex(5))
        );
        assert!(cavern::wall_ray(world)?.is_none() && !blocks_light(world));
        assert_eq!(
            world
                .try_query::<&DynamicMesh2d>()
                .unwrap()
                .iter(world)
                .filter(|m| !m.draws.is_empty())
                .count(),
            2
        );
        // Captures toggle GI with zero delta to retain the same explosion geometry.
        let time = world.resource::<Game>().time;
        for enabled in [false, true] {
            app.world_mut()?
                .resource_mut::<runner::Keys>()
                .0
                .extend([(KeyG, Pressed), (KeyG, Released)]);
            for _ in 0..2 {
                app.update_with_delta(std::time::Duration::ZERO)?;
            }
            let world = app.world();
            assert_eq!(world.resource::<Game>().time, time);
            assert_eq!(
                world
                    .try_query::<&Gi2dSettings>()
                    .unwrap()
                    .single(world)?
                    .enabled,
                enabled
            );
        }
        tap(&mut app, KeyR)?;
        step(&mut app, 22)?;
        let world = app.world();
        assert!(sealed.logical_cells().eq(tiles(world).logical_cells()));
        assert_eq!(
            world
                .get::<Tilemap>(id)
                .unwrap()
                .auto_cell(RUNES, center)
                .unwrap()
                .tile,
            TileIndex(7)
        );
        assert_eq!(
            world
                .get::<Tilemap>(id)
                .unwrap()
                .auto_cell(MASONRY, center)
                .unwrap()
                .tile,
            TileIndex(5)
        );
        assert!(!world.resource::<Wall>().is_open() && blocks_light(world));
        assert_eq!(cavern::wall_ray(world)?, Some(collider));
    }
    Ok(())
}

#[test]
fn crystal_spring_waves_follow_landings_and_rewind() -> DemoResult {
    let (mut app, _) = scene()?;
    let world = app.world();
    let (pool, surface, pose, mesh) = world
        .try_query::<(Entity, &WaterSurface2d, &Transform, &Mesh2d)>()
        .unwrap()
        .single(world)?;
    let copy = world
        .try_query::<&BackBufferCopy2d>()
        .unwrap()
        .single(world)?;
    assert_eq!(surface.clock, SimClock::Fixed);
    assert_eq!(mesh.layer, copy.layer);
    assert!(pose.translation.z + mesh.z_order > copy.z);
    let emitters: Vec<_> = world
        .try_query::<&GpuParticleEmitter2d>()
        .unwrap()
        .iter(world)
        .collect();
    assert_eq!(emitters.len(), 2);
    assert_ne!(emitters[0].seed, emitters[1].seed);
    for emitter in emitters {
        assert_eq!(emitter.alpha_mode, AlphaMode::Blend(BlendMode::Additive));
        assert!(
            emitter.capacity()
                >= emitter.initial_burst
                    + (emitter.lifetime_max * emitter.emission_rate).ceil() as u32
        );
    }
    let above = pose.xy() + Vec2::Y * 70.;
    let disturbed = |app: &App| {
        app.world()
            .get::<WaterSurface2dState>(pool)
            .unwrap()
            .heights()
            .iter()
            .any(|y| y.abs() > 0.01)
    };
    assert!(!disturbed(&app));
    app.world_mut()?.resource_mut::<Game>().player = above;
    step(&mut app, 24)?;
    assert!(disturbed(&app));
    tap(&mut app, KeyR)?;
    assert!(!disturbed(&app));
    Ok(())
}

#[test]
fn jump_collect_cross_and_replay() -> DemoResult {
    let (mut app, _) = scene()?;
    input(&mut app, &[(KeyA, Pressed), (KeyW, Pressed)])?;
    step(&mut app, 44)?;
    input(&mut app, &[(KeyA, Released), (KeyW, Released)])?;
    step(&mut app, 25)?;
    let game = app.world().resource::<Game>();
    assert!(game.has_relic, "player {:?}", game.player);
    tap(&mut app, Space)?;
    input(&mut app, &[(ArrowRight, Pressed)])?;
    step(&mut app, 180)?;
    let game = app.world().resource::<Game>();
    assert!(game.restored, "player {:?}", game.player);
    input(&mut app, &[(ArrowRight, Released), (KeyR, Pressed)])?;
    step(&mut app, 4)?;
    let game = app.world().resource::<Game>();
    assert!(!game.restored && !game.has_relic);
    Ok(())
}

#[test]
fn jump_pressed_before_landing_is_buffered() -> DemoResult {
    let (mut app, _) = scene()?;
    let floor = app.world().resource::<Game>().player.y;
    input(&mut app, &[(ArrowUp, Pressed)])?;
    step(&mut app, 52)?;
    input(&mut app, &[(ArrowUp, Released)])?;
    let falling = app.world().resource::<Game>().player.y;
    assert!(falling > floor + 40.);
    step(&mut app, 3)?;
    let before = app.world().resource::<Game>().player.y;
    assert!(before > floor + 5. && before < falling);
    tap(&mut app, KeyW)?;
    step(&mut app, 12)?;
    assert!(app.world().resource::<Game>().player.y > floor + 55.);
    Ok(())
}

#[test]
fn lava_stays_within_the_spline_basin() -> DemoResult {
    let (app, _) = scene()?;
    let world = app.world();
    let (floor, outline) = world
        .try_query::<(&SplineTerrain2d, &SplineTerrainCollisionOutline2d)>()
        .unwrap()
        .iter(world)
        .find(|(_, outline)| outline.points.iter().any(|p| p.y < -360.))
        .unwrap();
    let lava = world
        .try_query::<(&Mesh2d, &Emissive2d)>()
        .unwrap()
        .iter(world)
        .find(|(mesh, light)| mesh.texture.is_some() && light.color == AMBER)
        .unwrap()
        .0;
    assert!(lava.layer < floor.layer && lava.z_order < 0.);
    let geometry = world
        .resource::<Assets<Mesh2dAsset>>()
        .get(lava.mesh)
        .unwrap();
    for vertex in geometry.vertices() {
        let p = vertex.position;
        let bottom = outline
            .points
            .windows(2)
            .filter_map(|pair| {
                let (a, b) = (pair[0], pair[1]);
                let t = (p.x - a.x) / (b.x - a.x);
                (0.0..=1.0).contains(&t).then(|| a.lerp(b, t).y)
            })
            .max_by(f32::total_cmp)
            .unwrap();
        assert!(
            p.y >= bottom,
            "lava at {p:?} extends below rock edge {bottom}"
        );
    }
    Ok(())
}

fn check_wave(world: &World) {
    use gameplay::{Glow, Ribbon};
    let (flash, _, center, light, visible) = world
        .try_query::<(Entity, &Glow, &Transform, &Emissive2d, &InheritedVisibility)>()
        .unwrap()
        .iter(world)
        .find(|(_, kind, ..)| matches!(kind, Glow::Flash))
        .unwrap();
    assert!(visible.get() && light.gi_strength > 0.);
    assert!(world.get::<Sprite>(flash).is_none());
    let (_, wave) = world
        .try_query::<(&Ribbon, &DynamicMesh2d)>()
        .unwrap()
        .iter(world)
        .find(|(kind, _)| matches!(kind, Ribbon::Wave(_)))
        .unwrap();
    assert_eq!(wave.draws[0].blend, DynamicBlend2d::Additive);
    // Only short triangles around the perimeter may contribute to the capture.
    for tri in wave.indices.as_chunks::<3>().0 {
        let [a, b, c] = tri.map(|i| Vec2::from(wave.vertices[i as usize].position));
        assert!(a.distance(center.xy()) > 90.);
        assert!(a.distance(b).max(b.distance(c)).max(c.distance(a)) < 12.);
    }
    assert!(wave.vertices.iter().all(|v| v.color[3] < 0.7));
}
