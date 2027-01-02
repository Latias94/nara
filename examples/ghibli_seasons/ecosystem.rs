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
    let budget = |base: u32| ((base as f32) * density_scale).round().max(1024.0) as u32;

    // Field 0 (260k): Main valley carpet — pure Grass to preserve Early-Z depth prepass.
    let carpet_settings = FoliageSettings3d {
        enabled: !quality.skip_grass,
        max_blades: budget(260_000),
        seed: 219,
        spacing: 0.185 * spacing_scale,
        blade_width: 0.064,
        splat_channel: Some(0),
        splat_threshold: 0.42,
        view_distance: 68.0 * dist_scale,
        lod_distance: 29.0 * dist_scale,
        min_elevation: -0.08,
        max_slope_cos: 0.69,
        wind_strength: 0.34,
        clump_scale: 1.6,
        clump_strength: 0.64,
        clump_lean_coherence: 0.76,
        terrain_root_blend: 0.65,
        terrain_normal_blend: 0.48,
        blade_arch: 0.76,
        view_tilt: 0.55,
        width_compensation: 0.90,
        wind_wave_sheen: 0.78,
        species_mix: FoliageSpeciesMix3d::default(),
        ..FoliageSettings3d::ghibli_meadow_preset()
    };

    // Field 1 (42k): Sunlit wildflower & clover clearings with clustered Voronoi patches.
    let clearing_settings = FoliageSettings3d {
        enabled: !quality.skip_grass,
        max_blades: budget(42_000),
        seed: 220,
        spacing: 0.28 * spacing_scale,
        blade_width: 0.066,
        splat_channel: Some(1),
        splat_threshold: 0.22,
        view_distance: 68.0 * dist_scale,
        lod_distance: 29.0 * dist_scale,
        min_elevation: -0.08,
        max_slope_cos: 0.69,
        wind_strength: 0.32,
        clump_scale: 1.9,
        clump_strength: 0.72,
        clump_lean_coherence: 0.64,
        terrain_root_blend: 0.60,
        terrain_normal_blend: 0.44,
        blade_arch: 0.62,
        view_tilt: 0.50,
        width_compensation: 0.85,
        wind_wave_sheen: 0.55,
        species_mix: FoliageSpeciesMix3d {
            grass: FoliageSpeciesWeight3d {
                weight: 0.42,
                ..FoliageSpeciesMix3d::default_grass()
            },
            wildflower: FoliageSpeciesWeight3d {
                weight: 0.38,
                height_scale: 0.96,
                width_scale: 1.12,
                accent_color: Color::rgb(0.98, 0.74, 0.78),
                ..FoliageSpeciesMix3d::default_wildflower()
            },
            clover: FoliageSpeciesWeight3d {
                weight: 0.20,
                height_scale: 0.50,
                width_scale: 1.65,
                accent_color: Color::rgb(0.14, 0.38, 0.10),
                ..FoliageSpeciesMix3d::default_clover()
            },
            ..FoliageSpeciesMix3d::default()
        },
        ..FoliageSettings3d::meadow_preset()
    };

    // Field 2 (59k): Creekside reeds, sedges, and woodland ferns.
    let creekside_settings = FoliageSettings3d {
        enabled: !quality.skip_grass,
        max_blades: budget(59_000),
        seed: 221,
        spacing: 0.165 * spacing_scale,
        blade_width: 0.068,
        splat_channel: Some(2),
        splat_threshold: 0.24,
        view_distance: 68.0 * dist_scale,
        lod_distance: 29.0 * dist_scale,
        min_elevation: -0.08,
        max_slope_cos: 0.69,
        wind_strength: 0.31,
        clump_scale: 1.7,
        clump_strength: 0.68,
        clump_lean_coherence: 0.62,
        terrain_root_blend: 0.55,
        terrain_normal_blend: 0.40,
        blade_arch: 0.62,
        view_tilt: 0.48,
        width_compensation: 0.85,
        wind_wave_sheen: 0.52,
        species_mix: FoliageSpeciesMix3d {
            grass: FoliageSpeciesWeight3d {
                weight: 0.42,
                ..FoliageSpeciesMix3d::default_grass()
            },
            fern: FoliageSpeciesWeight3d {
                weight: 0.22,
                height_scale: 0.82,
                width_scale: 1.85,
                accent_color: Color::rgb(0.12, 0.38, 0.10),
                ..FoliageSpeciesMix3d::default_fern()
            },
            reed: FoliageSpeciesWeight3d {
                weight: 0.36,
                height_scale: 1.25,
                width_scale: 0.90,
                accent_color: Color::rgb(0.50, 0.36, 0.18),
                ..FoliageSpeciesMix3d::default_reed()
            },
            ..FoliageSpeciesMix3d::default()
        },
        ..FoliageSettings3d::default()
    };

    let mut ids = [Entity::PLACEHOLDER; 3];
    for (i, settings) in [carpet_settings, clearing_settings, creekside_settings]
        .into_iter()
        .enumerate()
    {
        let grass = FoliageField3d::new(field.clone())
            .with_terrain(terrain)
            .with_settings(settings);
        ids[i] = world.spawn((grass, crate::MEADOW_LAYER)).id();
    }
    Ok(ids)
}

fn meadow_climate(world: &mut World, ids: [Entity; 3], c: &SeasonClimate) {
    let [spring, summer, autumn, winter] = c.weights;
    let snow = c.surface_targets.snow;
    let dry = Vec3::new(0.54, 0.29, 0.058);
    let rime = Vec3::new(0.82, 0.86, 0.89);
    // Keep global winter whitening partial so spatial GPU accumulation drives shelter vs exposed contrast.
    let tint = |base: Vec3| {
        let rgb = base.lerp(dry, 0.76 * autumn).lerp(rime, snow * 0.45);
        Color::rgb(rgb.x, rgb.y, rgb.z)
    };
    let blossom_rgb = Vec3::new(0.98, 0.74, 0.78) * spring
        + Vec3::new(0.98, 0.82, 0.24) * summer
        + Vec3::new(0.88, 0.44, 0.26) * autumn
        + Vec3::new(0.76, 0.78, 0.80) * winter;
    let blossom = blossom_rgb.lerp(rime, snow * 0.55);
    let clover_rgb = Vec3::new(0.16, 0.42, 0.12)
        .lerp(Vec3::new(0.36, 0.24, 0.08), 0.72 * autumn)
        .lerp(rime, snow * 0.45);
    let fern_rgb = Vec3::new(0.12, 0.38, 0.10)
        .lerp(Vec3::new(0.46, 0.24, 0.07), 0.78 * autumn)
        .lerp(rime, snow * 0.45);
    let reed_head_rgb = Vec3::new(0.50, 0.36, 0.18)
        .lerp(Vec3::new(0.58, 0.34, 0.14), 0.65 * autumn)
        .lerp(rime, snow * 0.55);

    for (index, id) in ids.into_iter().enumerate() {
        let Some(mut field) = world.get_mut::<FoliageField3d>(id) else {
            continue;
        };
        let mut next = field.settings;
        let height =
            [0.42, 0.50, 0.94][index] * (1.0 + summer * 0.22 - snow * [0.88, 0.90, 0.52][index]);
        next.blade_height_min = height * 0.40;
        next.blade_height_max = height;
        next.root_color = tint(Vec3::new(0.022, 0.068, 0.018));
        next.tip_color = tint(
            [
                Vec3::new(0.145, 0.375, 0.048),
                Vec3::new(0.16, 0.39, 0.054),
                Vec3::new(0.15, 0.355, 0.062),
            ][index],
        );
        next.dry_tip_color = tint(Vec3::new(0.38, 0.37, 0.075));
        next.subsurface_color = tint(Vec3::new(0.22, 0.35, 0.048));
        if index == 1 {
            next.species_mix.wildflower.accent_color = Color::rgb(blossom.x, blossom.y, blossom.z);
            next.species_mix.clover.accent_color =
                Color::rgb(clover_rgb.x, clover_rgb.y, clover_rgb.z);
        } else if index == 2 {
            next.species_mix.fern.accent_color = Color::rgb(fern_rgb.x, fern_rgb.y, fern_rgb.z);
            next.species_mix.reed.accent_color =
                Color::rgb(reed_head_rgb.x, reed_head_rgb.y, reed_head_rgb.z);
        }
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
