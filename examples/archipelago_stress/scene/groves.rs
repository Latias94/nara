//! Seeded tree placement and the matching standalone Sakura export.

use nara::prelude::*;
use std::f32::consts::TAU;

use crate::DemoResult;

type Grove = (TreeSpecies3d, u64, Vec2, Vec2);
const SAKURA: Grove = (
    TreeSpecies3d::Yamazakura,
    593,
    Vec2::new(-61.0, -10.0),
    Vec2::new(18.0, 12.0),
);

const GROVES: [Grove; 5] = [
    (
        TreeSpecies3d::Oak,
        812,
        Vec2::new(36.0, 61.0),
        Vec2::new(23.0, 12.0),
    ),
    (
        TreeSpecies3d::Pine,
        447,
        Vec2::new(-23.0, 56.0),
        Vec2::new(24.0, 13.0),
    ),
    (
        TreeSpecies3d::Ash,
        136,
        Vec2::new(-42.0, 42.0),
        Vec2::new(20.0, 10.0),
    ),
    (
        TreeSpecies3d::Aspen,
        254,
        Vec2::new(-32.0, -51.0),
        Vec2::new(26.0, 13.0),
    ),
    SAKURA,
];

fn generate_tree(
    species: TreeSpecies3d,
    seed: u64,
) -> Result<ProceduralTree3d, TreeGenerationError> {
    let mut params = TreeParams::from_species(species, seed);
    params.canopy_density = 1.0;
    match species {
        TreeSpecies3d::Oak => {
            params.height = 8.1;
            params.leaf_tip_color = Color::rgb(0.29, 0.50, 0.072);
        }
        TreeSpecies3d::Pine => {
            params.height = 10.2;
            params.leaf_cluster_size = 1.69;
        }
        TreeSpecies3d::Ash => {
            params.height = 9.0;
            params.leaf_cluster_size = 1.48;
        }
        TreeSpecies3d::Aspen => {
            params.height = 9.5;
            params.leaf_cluster_size = 1.17;
        }
        TreeSpecies3d::Yamazakura => {
            params.height = 6.9;
            params.leaf_cluster_size = 1.26;
        }
        _ => {}
    }
    ProceduralTree3d::new(&params)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn export_tree() -> DemoResult<Vec<u8>> {
    let (species, seed, ..) = SAKURA;
    Ok(generate_tree(species, seed)?.export_glb()?)
}

pub(super) fn spawn_trees(world: &mut World, field: &Heightfield3dAsset) -> DemoResult {
    const TREES_PER_GROVE: usize = 10;
    let mut occupied: Vec<Vec2> = Vec::with_capacity(GROVES.len() * TREES_PER_GROVE);
    for (species, seed, center, radius) in GROVES {
        let tree = generate_tree(species, seed)?;
        let assets = tree.prepare(world)?;
        let mut rng = DeterministicRng::from_seed(seed);
        let mut records = Vec::with_capacity(TREES_PER_GROVE);
        for _ in 0..750 {
            if records.len() == TREES_PER_GROVE {
                break;
            }
            let offset = Vec2::new(rng.range_f32(-1.0, 1.0), rng.range_f32(-1.0, 1.0));
            let p = center + radius * offset;
            let y = field
                .sample_height(p.x, p.y)
                .ok_or("grove extends past island grid")?;
            let slope = field
                .sample_normal(p.x, p.y)
                .ok_or("grove has no ground normal")?;
            if offset.length_squared() > 1.0
                || !(4.0..27.0).contains(&y)
                || slope.y < 0.84
                || field.sample_splat(p.x, p.y)[3] > 0.12
                || occupied
                    .iter()
                    .any(|other| other.distance_squared(p) < 16.0)
            {
                continue;
            }
            occupied.push(p);
            let pose = Transform {
                translation: Vec3::new(p.x, y - 0.14, p.y),
                rotation: Quat::from_rotation_y(rng.range_f32(0.0, TAU)),
                scale: Vec3::splat(rng.range_f32(0.80, 1.12)),
            };
            let wind = tree.lods().wind_sway_instance(
                rng.range_f32(0.0, TAU),
                rng.range_f32(0.25, 0.64),
                rng.range_f32(0.055, 0.14),
            );
            records.push(MultiMesh3dInstance {
                transform: pose.affine(),
                custom: wind.0,
                ..Default::default()
            });
        }
        if records.len() != TREES_PER_GROVE {
            return Err(format!(
                "could not ground {TREES_PER_GROVE} trees in the {species:?} grove"
            )
            .into());
        }
        let instances = MultiMesh3dInstances::new(records)?;
        let atlas = tree.lods().bake_impostor(OctahedralImpostorBakeConfig {
            grid_size: 8,
            cell_size: 64,
            gutter_px: 2,
            ..Default::default()
        })?;
        let grove = assets.spawn_grove_with_atlas(world, instances, [30.0, 62.0, 96.0], &atlas)?;
        world
            .entity_mut(grove.root)
            .insert(Name::new(format!("{species:?}")));
    }
    Ok(())
}
