//! A single high-detail cherry and eight seeded stands. The GPU selects detail, animates
//! foliage and integrates every particle, including contact with the world fields.
use crate::{
    DemoResult, ShowcaseQuality,
    materials::{Finish, dress},
    seasons::{SeasonClimate, SeasonController},
    terrain_river::ValleyHydrologyRig,
    world_layout::*,
};
use nara::{
    asset::AssetSlot,
    prelude::*,
    render3d::geometry::{MeshBuilder3d, tapered_tube_along_spline},
};
use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

#[derive(Resource)]
pub struct ValleyEcosystemRig {
    emitters: Option<[Entity; 5]>,
    meadows: [Entity; 3],
}

fn cherry(world: &mut World) -> DemoResult<()> {
    let species = TreeSpecies3d::Yamazakura;
    let mut phenology = species.phenology();
    phenology.seasons[0].blossom_tint = Vec3::new(1.0, 0.49, 0.61);
    let params = TreeParams {
        height: 11.35,
        trunk_radius: 0.79,
        branch_count: 14,
        branch_angle_deg: 78.0,
        gnarliness: 0.93,
        leaf_cluster_size: 1.23,
        canopy_density: 0.99,
        leaf_color: Color::rgb(0.36, 0.36, 0.36),
        leaf_tip_color: Color::rgb(0.88, 0.88, 0.88),
        phenology: Some(phenology),
        ..TreeParams::from_species(species, 1717)
    };
    let tree = ProceduralTree3d::new(&params)?;
    let prepared = tree.prepare(world)?;
    let Vec2 { x, y: z } = HERO_SAKURA_XZ;
    let hero = prepared.spawn(
        world,
        Transform {
            translation: Vec3::new(x, terrain_height(x, z) - 0.23, z),
            rotation: Quat::from_rotation_z(-0.146) * Quat::from_rotation_y(1.16),
            scale: Vec3::new(1.05, 1.04, 0.97),
        },
        TreeSpawnOptions {
            wind_phase: Some(1.3),
            wind_amplitude: Some(0.23),
            wind_flutter: Some(0.092),
            lod_coverages: Some([0.085, 0.033, 0.0]),
            ..Default::default()
        },
    )?;
    // Follow the actual generated limbs. Pendulous shoots remain visible after leaf fall.
    let mut shoots = MeshBuilder3d::new();
    for (index, limb) in tree.lods().skeleton.branches.iter().enumerate() {
        if limb.parent != Some(0) {
            continue;
        }
        let lateral = limb.span.cross(Vec3::Y).normalize();
        let reach = limb.span.normalize();
        for strand in 0..4 {
            let root = limb.point(0.68 + 0.098 * strand as f32);
            let length = 0.83 + 0.53 * (index as f32 * 1.72 + strand as f32 * 2.3).sin();
            let tip = root
                + reach * (0.36 + strand as f32 * 0.16)
                + lateral * (0.18 * (strand as f32 - 1.5));
            let path = Spline3d::try_catmull_rom(
                [
                    root,
                    root.lerp(tip, 0.64) + Vec3::Y * 0.08,
                    tip - Vec3::Y * length * 0.33,
                    tip - Vec3::Y * length,
                ],
                Default::default(),
                false,
            )?;
            let stem = tapered_tube_along_spline(&path, [0.033, 0.006], 7, 5, true)?;
            shoots.add_mesh(&stem, Affine3A::IDENTITY, 0)?;
        }
    }
    shoots.set_auxiliary(|_, p, _, _, mut vertex| {
        vertex.wind_bend_weight = (p.y / params.height).clamp(0.0, 1.0).powi(2);
        vertex.part_flags = PART_BARK;
        vertex
    });
    let hook = tree.lods().wind_sway_material()?;
    let branches = world
        .spawn((
            ChildOf(hero.root),
            Mesh3d::from(Arc::new(shoots.build()?)),
            tree.lods().bark_material(),
            hook,
            tree.lods().wind_sway_instance(1.3, 0.23, 0.092),
        ))
        .id();
    if world.resource::<ShowcaseQuality>().skip_tree_shadows {
        for draw in [hero.bark, hero.canopy, branches] {
            world.entity_mut(draw).insert(NotShadowCaster);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn tree_shadow_switch_covers_all_three_cherry_draws() -> DemoResult<()> {
    for skip in [false, true] {
        let mut world = World::new();
        world.init_resource::<AssetServer>();
        world.insert_resource(ShowcaseQuality {
            skip_tree_shadows: skip,
            ..Default::default()
        });
        cherry(&mut world)?;
        let mut draws = world.query::<(&Mesh3d, Option<&NotShadowCaster>)>();
        assert_eq!(draws.iter(&world).count(), 3);
        assert!(
            draws
                .iter(&world)
                .all(|(_, marker)| marker.is_some() == skip)
        );
    }
    Ok(())
}

fn forest(world: &mut World) -> DemoResult<()> {
    use TreeSpecies3d::*;
    let mut rng = DeterministicRng::from_seed(0x45a821);
    let distances = world
        .resource::<ShowcaseQuality>()
        .tier
        .forest_lod_distances();
    let mut stands: [Vec<MultiMesh3dInstance>; 8] = std::array::from_fn(|_| Vec::new());
    // Jittered terraces leave breathing space around the workshop and the elevated flume.
    for row in 0..46 {
        for col in 0..52 {
            let x = (col as f32 - 25.5 + rng.range_f32(-0.45, 0.45)) * 6.45;
            let z = (row as f32 - 34.0 + rng.range_f32(-0.44, 0.44)) * 6.63;
            if !is_forest_clear(x, z) || (x > 2.0 && x < 33.0 && z > -30.0 && z < -9.0) {
                continue;
            }
            let y = terrain_height(x, z);
            let mix = rng.next_f32_unit() + 0.13 * (x * 0.095 + z * 0.072).sin();
            let species = if y > 32.0 {
                if mix > 0.42 { 3 } else { 2 }
            } else if mix < 0.19 {
                0
            } else if mix < 0.57 {
                1
            } else if mix < 0.87 {
                2
            } else {
                3
            };
            let seed = usize::from(rng.next_f32_unit() > 0.5);
            let scale = rng.range_f32(0.76, 1.37) * (1.0 + 0.25 * smoothstep(16.0, 65.0, y));
            let transform = Affine3A::from_scale_rotation_translation(
                Vec3::splat(scale),
                Quat::from_rotation_y(rng.range_f32(0.0, TAU)),
                Vec3::new(x, y - 0.22, z),
            );
            let custom = Vec4::new(
                rng.range_f32(0.0, TAU),
                rng.range_f32(-0.18, 0.18),
                species as f32,
                0.0,
            );
            let tint = rng.range_f32(0.78, 1.14);
            stands[2 * species + seed].push(MultiMesh3dInstance {
                transform,
                color: Vec4::new(tint, tint, 0.98, 1.0),
                custom,
                ..Default::default()
            });
        }
    }
    for (i, mut trees) in stands.into_iter().enumerate() {
        let species = [Yamazakura, Momiji, Sugi, Pine][i / 2];
        let seed = 8411 + i as u64 * 137;
        let mut params = TreeParams::from_species(species, seed);
        params.branch_levels = 2;
        params.branch_count = if i < 4 { 9 } else { 24 };
        params.leaf_cluster_size *= if i < 4 { 1.28 } else { 1.77 };
        // The custom canopy material supplies seasonal hue, so bake a neutral pigment gradient.
        let (leaf, tip) = if species == Pine {
            (0.39, 0.94)
        } else {
            (0.36, 0.88)
        };
        params.leaf_color = Color::rgb(leaf, leaf, leaf);
        params.leaf_tip_color = Color::rgb(tip, tip, tip);
        let tree = ProceduralTree3d::new(&params)?;
        let lods = tree.lods();
        for rec in &mut trees {
            rec.custom.w = params.height;
        }
        let bark_records = trees
            .iter()
            .map(|tree| MultiMesh3dInstance {
                custom: lods.wind_sway_instance(tree.custom.x, 0.24, 0.04).0,
                ..*tree
            })
            .collect::<Vec<_>>();
        let bark_instances = MultiMesh3dInstances::new(bark_records)?;
        let canopy_instances = MultiMesh3dInstances::new(trees)?;
        let grove = tree
            .prepare(world)?
            .spawn_grove(world, bark_instances, distances)?;
        let mut canopy = world
            .get_mut::<MultiMesh3d>(grove.canopy)
            .ok_or("missing grove canopy")?;
        canopy.instances = canopy_instances;
        canopy.displacement_margin = 0.56;
        dress(world, grove.canopy, Finish::Canopy);
        // Both hooks share the same sway envelope and time-independent shadow coverage.
        for entity in [grove.bark, grove.canopy] {
            world
                .entity_mut(entity)
                .insert(ShadowMobility3d::anchored_displacement(0.28));
        }
        if world.resource::<ShowcaseQuality>().skip_tree_shadows {
            world.entity_mut(grove.bark).insert(NotShadowCaster);
            world.entity_mut(grove.canopy).insert(NotShadowCaster);
        }
    }
    Ok(())
}

fn meadows(world: &mut World) -> DemoResult<[Entity; 3]> {
    let quality = *world.resource::<ShowcaseQuality>();
    let dist_scale = quality.tier.foliage_distance_scale();
    let density_scale = quality.tier.foliage_density_scale().max(0.1);
    let spacing_scale = density_scale.sqrt().recip();
    let terrain = world.resource::<ValleyHydrologyRig>().terrain;
    let field = world
        .get::<Terrain3d>(terrain)
        .ok_or("missing valley terrain")?
        .heightfield
        .clone();
    let mut ids = [Entity::PLACEHOLDER; 3];
    for (i, (spacing, width)) in [(0.185, 0.047), (0.31, 0.072), (0.159, 0.062)]
        .into_iter()
        .enumerate()
    {
        let mut grass = FoliageField3d::new(field.clone()).with_terrain(terrain);
        let max_blades = (([260_000, 36_000, 59_000][i] as f32) * density_scale).round() as u32;
        grass.settings = FoliageSettings3d {
            enabled: !quality.skip_grass,
            max_blades: max_blades.max(1024),
            seed: 219 + i as u32,
            spacing: spacing * spacing_scale,
            blade_width: width,
            splat_channel: Some(i as u8),
            splat_threshold: [0.42, 0.22, 0.24][i],
            view_distance: 68.0 * dist_scale,
            lod_distance: 29.0 * dist_scale,
            min_elevation: -0.08,
            max_slope_cos: 0.69,
            wind_strength: 0.31,
            ..Default::default()
        };
        ids[i] = world.spawn((grass, crate::MEADOW_LAYER)).id();
    }
    Ok(ids)
}

fn meadow_climate(world: &mut World, ids: [Entity; 3], c: &SeasonClimate) {
    let [_, summer, autumn, _] = c.weights;
    let snow = c.surface_targets.snow;
    let dry = Vec3::new(0.54, 0.29, 0.058);
    let rime = Vec3::new(0.82, 0.86, 0.89);
    let tint = |base: Vec3| {
        let rgb = base.lerp(dry, 0.78 * autumn).lerp(rime, snow);
        Color::rgb(rgb.x, rgb.y, rgb.z)
    };
    for (index, id) in ids.into_iter().enumerate() {
        let Some(mut field) = world.get_mut::<FoliageField3d>(id) else {
            continue;
        };
        let mut next = field.settings;
        let height =
            [0.35, 0.47, 0.91][index] * (1.0 + summer * 0.24 - snow * [0.96, 0.98, 0.56][index]);
        next.blade_height_min = height * 0.38;
        next.blade_height_max = height;
        next.root_color = tint(Vec3::new(0.032, 0.079, 0.026));
        next.tip_color = tint(
            [
                Vec3::new(0.21, 0.43, 0.062),
                Vec3::new(1.0, 0.65, 0.25),
                Vec3::new(0.29, 0.48, 0.11),
            ][index],
        );
        next.dry_tip_color = tint(Vec3::new(0.41, 0.42, 0.092));
        next.subsurface_color = tint(Vec3::new(0.14, 0.23, 0.045));
        if field.settings != next {
            field.settings = next;
        }
    }
}

fn flake_mesh(maple: bool) -> DemoResult<MeshAsset> {
    let count = if maple { 42 } else { 24 };
    let mut points = vec![Vec3::ZERO];
    let mut uv = vec![Vec2::splat(0.5)];
    let mut tris = Vec::new();
    for i in 0..count {
        let angle = TAU * i as f32 / count as f32;
        let (s, c) = angle.sin_cos();
        let p = if maple {
            let r = [0.55, 0.34, 0.31, 0.18, 0.31, 0.34][i as usize % 6] * (0.84 + 0.16 * c);
            Vec3::new(s * r, 0.07 * s.abs() - 0.05 * c * c, c * r)
        } else {
            let cleft = if i == 0 { 0.125 } else { 0.0 };
            Vec3::new(
                0.36 * s * (1.0 + 0.33 * c),
                0.13 * s * s + 0.095 * c * c,
                0.49 * c - cleft,
            )
        };
        points.push(p);
        uv.push(Vec2::new(p.x, p.z) + Vec2::splat(0.5));
        tris.extend([0, i + 1, (i + 1) % count + 1]);
    }
    let mesh = MeshAsset::new(
        points,
        tris,
        MeshAttributes {
            tex_coords_0: Some(uv),
            ..Default::default()
        },
    )?;
    Ok(MeshBuilder3d::from_mesh(&mesh)?.build()?)
}

fn motes_atlas(kind: usize) -> DemoResult<ImageAsset> {
    let mut rgba = Vec::new();
    for y in 0..32 {
        for x in 0..64 {
            let p = Vec2::new((x % 32) as f32 - 15.5, y as f32 - 15.5) / 16.0;
            let r = p.length();
            let glow = match (kind, x < 32) {
                (3, false) => {
                    let rays = (p.y.atan2(p.x) * 3.0).cos().abs().powi(12);
                    (1.0 - r).max(0.0) * (rays + 0.25)
                }
                (1, false) => (-5.0 * r * r).exp() * 0.32 + (-39.0 * r * r).exp(),
                (4, false) => (-14.0 * (p.x * p.x + 0.36 * p.y * p.y)).exp(),
                _ => (-9.0 * r * r).exp(),
            };
            rgba.extend([255, 255, 255, (255.0 * glow) as u8]);
        }
    }
    Ok(ImageAsset::new(
        ImageExtent::new(64, 32),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        rgba,
    )?)
}
fn rates(c: &SeasonClimate) -> [f32; 5] {
    [
        c.sakura_rate,
        c.firefly_rate,
        c.maple_rate,
        c.snow_rate,
        c.spray_rate,
    ]
}
fn particle_mesh(kind: usize) -> DemoResult<MeshAsset> {
    match kind {
        0 => flake_mesh(false),
        2 => flake_mesh(true),
        1 => {
            // Faceted glowing 3D lantern-firefly octahedron.
            let r = 0.46;
            let points = vec![
                Vec3::new(0.0, r * 1.15, 0.0),
                Vec3::new(r, 0.0, 0.0),
                Vec3::new(0.0, 0.0, r),
                Vec3::new(-r, 0.0, 0.0),
                Vec3::new(0.0, 0.0, -r),
                Vec3::new(0.0, -r * 1.15, 0.0),
            ];
            let tris = vec![
                0, 1, 2, 0, 2, 3, 0, 3, 4, 0, 4, 1, 5, 2, 1, 5, 3, 2, 5, 4, 3, 5, 1, 4,
            ];
            let uv = vec![Vec2::splat(0.5); points.len()];
            let mesh = MeshAsset::new(
                points,
                tris,
                MeshAttributes {
                    tex_coords_0: Some(uv),
                    ..Default::default()
                },
            )?;
            Ok(MeshBuilder3d::from_mesh(&mesh)?.build()?)
        }
        _ => {
            // Six-pointed 3D crystalline snowflake star with slight axial thickness.
            let mut points = vec![Vec3::new(0.0, 0.06, 0.0), Vec3::new(0.0, -0.06, 0.0)];
            let mut uv = vec![Vec2::splat(0.5); 2];
            let mut tris = Vec::new();
            let ring = 12u32;
            for i in 0..ring {
                let angle = TAU * i as f32 / ring as f32;
                let (s, c) = angle.sin_cos();
                let rad = if i % 2 == 0 { 0.56 } else { 0.21 };
                points.push(Vec3::new(s * rad, 0.0, c * rad));
                uv.push(Vec2::new(0.5 + 0.5 * s, 0.5 + 0.5 * c));
            }
            for i in 0..ring {
                let a = 2 + i;
                let b = 2 + (i + 1) % ring;
                tris.extend([0, a, b, 1, b, a]);
            }
            let mesh = MeshAsset::new(
                points,
                tris,
                MeshAttributes {
                    tex_coords_0: Some(uv),
                    ..Default::default()
                },
            )?;
            Ok(MeshBuilder3d::from_mesh(&mesh)?.build()?)
        }
    }
}

fn particles(world: &mut World, climate: &SeasonClimate) -> DemoResult<[Entity; 5]> {
    let mut ids = [Entity::PLACEHOLDER; 5];
    for (i, rate) in rates(climate).into_iter().enumerate() {
        let pink = Color::rgb(1.0, 0.46, 0.61);
        let (origin, span, size, life, from, to) = match i {
            0 => (
                Vec3::new(HERO_SAKURA_XZ.x, 9.6, HERO_SAKURA_XZ.y),
                Vec3::new(6.5, 2.8, 7.6),
                0.106,
                11.0,
                pink,
                Color::rgba(1.0, 0.81, 0.89, 0.48),
            ),
            1 => (
                Vec3::new(-2.0, 2.15, 6.0),
                Vec3::new(16.0, 1.25, 16.0),
                0.105,
                5.0,
                Color::rgb(2.65, 2.36, 0.32),
                Color::rgba(1.0, 1.5, 0.12, 0.0),
            ),
            2 => (
                Vec3::new(-4.0, 11.7, 0.0),
                Vec3::new(15.0, 3.5, 16.0),
                0.245,
                12.0,
                Color::rgb(0.94, 0.063, 0.013),
                Color::rgba(1.0, 0.49, 0.028, 0.81),
            ),
            3 => (
                Vec3::new(-3.0, 15.5, 5.0),
                Vec3::new(29.0, 5.0, 32.0),
                0.095,
                14.0,
                Color::WHITE,
                Color::rgba(0.87, 0.93, 1.0, 0.72),
            ),
            _ => (
                WATERWHEEL_HUB + Vec3::new(0.0, 0.39, 1.68),
                Vec3::new(0.69, 2.83, 0.61),
                0.061,
                1.22,
                Color::rgba(0.67, 0.95, 1.0, 0.65),
                Color::rgba(0.8, 0.95, 1.0, 0.0),
            ),
        };
        let mesh = i < 4;
        let drift = i == 1;
        let spray = i == 4;
        let emitter = GpuParticleEmitter3d {
            max_particles: [4096, 1024, 4096, 8192, 256][i],
            spawn_rate: rate,
            initial_burst: (rate * 0.6) as u32,
            lifetime_range: Vec2::new(life * 0.69, life),
            spawn_shape: GpuParticleSpawnShape3d::Box { half_extents: span },
            initial_velocity: Vec3::Y * [-0.48, 0.13, -0.6, -1.1, 2.16][i],
            velocity_spread: Vec3::splat(if spray { 1.09 } else { 0.31 }),
            gravity: -Vec3::Y * [0.72, 0.0, 1.18, 0.54, 5.2][i],
            drag: if drift { 0.92 } else { 0.33 },
            renderer: if mesh {
                GpuParticleRenderer3d::Mesh
            } else {
                GpuParticleRenderer3d::Atlas {
                    columns: 2,
                    rows: 1,
                    random_frame: true,
                    frame_rate: 0.0,
                }
            },
            angular_velocity_min: Vec3::splat(-PI),
            angular_velocity_max: Vec3::splat(PI),
            aerodynamic_drag: if i == 0 || i == 2 { 0.43 } else { 0.15 },
            flutter_lift: if i == 0 || i == 2 { 0.39 } else { 0.08 },
            curl_turbulence_strength: if spray { 0.13 } else { 0.48 },
            curl_turbulence_scale: 0.74,
            wind_influence: [0.56, 0.06, 0.57, 0.24, 0.04][i],
            world_interaction: GpuParticleWorldInteraction3d {
                collide_terrain_field: !drift && !spray,
                float_on_hydrology: i == 0 || i == 2 || i == 3,
                melt_on_warm_surface: i == 3,
                settle_lifetime_seconds: if i == 0 || i == 2 { 5.5 } else { 1.35 },
                ..Default::default()
            },
            start_size: size,
            end_size: if spray { size * 1.73 } else { size * 0.78 },
            start_color: from,
            end_color: to,
            blend: if drift {
                VfxBlendMode::Additive
            } else {
                VfxBlendMode::Alpha
            },
            soft_depth: if spray { 0.19 } else { 0.022 },
            ..Default::default()
        };
        emitter.validate()?;
        let mut entity = world.spawn((emitter, Transform::from_translation(origin)));
        if mesh {
            entity.insert(GpuParticleMesh3d(AssetSlot::inline(particle_mesh(i)?)));
        } else {
            entity.insert(GpuParticleAtlas3d(AssetSlot::inline(motes_atlas(i)?)));
        }
        ids[i] = entity.id();
    }
    Ok(ids)
}

pub fn bind_particle_collision_camera(world: &mut World, camera: Entity) {
    let emitters = world.resource::<ValleyEcosystemRig>().emitters;
    for id in emitters.into_iter().flatten() {
        if let Some(mut emitter) = world.get_mut::<GpuParticleEmitter3d>(id) {
            emitter.collision_camera = Some(camera);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn reset_particles_for_climate(world: &mut World, climate: &SeasonClimate) {
    let emitters = world.resource::<ValleyEcosystemRig>().emitters;
    for (id, rate) in emitters.into_iter().flatten().zip(rates(climate)) {
        if let Some(mut emitter) = world.get_mut::<GpuParticleEmitter3d>(id) {
            emitter.spawn_rate = rate;
            emitter.initial_burst = (rate * 0.6) as u32;
        }
        if let Some(mut playback) = world.get_mut::<GpuParticlePlayback>(id) {
            playback.restart();
        }
    }
}

pub fn spawn_ecosystem(world: &mut World, climate: &SeasonClimate) -> DemoResult<()> {
    let quality = *world.resource::<ShowcaseQuality>();
    cherry(world)?;
    if !quality.skip_forest {
        forest(world)?;
    }
    let meadows = meadows(world)?;
    meadow_climate(world, meadows, climate);
    let emitters = (!quality.skip_particles)
        .then(|| particles(world, climate))
        .transpose()?;
    world.insert_resource(ValleyEcosystemRig { emitters, meadows });
    Ok(())
}
pub fn sync_ecosystem(world: &mut World, _ctrl: &SeasonController, climate: &SeasonClimate) {
    let &ValleyEcosystemRig { emitters, meadows } = world.resource::<ValleyEcosystemRig>();
    meadow_climate(world, meadows, climate);
    for (id, rate) in emitters.into_iter().flatten().zip(rates(climate)) {
        if let Some(mut emitter) = world.get_mut::<GpuParticleEmitter3d>(id)
            && emitter.spawn_rate != rate
        {
            emitter.spawn_rate = rate;
        }
    }
}
