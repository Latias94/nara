//! Authored blossom and oak sites with a seeded ridge of pines.

use super::landscape::ground;
use crate::DemoResult;
use nara::prelude::*;
use std::f32::consts::TAU;

pub(super) fn plant_groves(world: &mut World, field: &Heightfield3dAsset) -> DemoResult<()> {
    let blossom = [
        (-7.9, 10.2),
        (-7.1, 1.0),
        (-12.2, -7.5),
        (-12.7, -17.3),
        (-10.2, -23.0),
        (-0.5, -18.7),
        (15.9, 2.4),
        (18.2, -10.2),
        (16.2, -22.2),
        (6.0, -21.9),
    ];
    let oak = [
        (-17.6, 11.0),
        (-17.5, -5.0),
        (-23.1, -8.1),
        (-26.4, -15.1),
        (-21.5, -22.9),
        (-17.6, -35.4),
        (-28.5, -41.2),
        (-11.9, -46.6),
        (-26.7, -56.3),
        (22.0, 9.0),
        (18.8, -0.8),
        (21.3, -13.8),
        (27.0, -9.2),
        (25.1, -22.5),
        (16.8, -28.7),
        (23.2, -36.9),
        (14.4, -46.7),
        (6.0, -49.4),
    ];
    let mut rng = DeterministicRng::from_seed(0x34_31_12);
    // Sample the ridge first. All species then draw their instance variations from this stream.
    let pines: [_; 27] = std::array::from_fn(|i| {
        let x = -55.0 + i as f32 * 4.25 + rng.range_f32(-1.7, 1.7);
        let z = -66.0 - 14.0 * (i as f32 * 0.32).sin() - rng.range_f32(-4.0, 11.0);
        (x, z)
    });
    for (species, seed, sites) in [
        (TreeSpecies3d::Yamazakura, 6611, blossom.as_slice()),
        (TreeSpecies3d::Oak, 797, oak.as_slice()),
        (TreeSpecies3d::Pine, 9112, pines.as_slice()),
    ] {
        let mut params = TreeParams::from_species(species, seed);
        match species {
            TreeSpecies3d::Yamazakura => {
                params.leaf_color = Color::from_hex(0xe47994);
                params.leaf_tip_color = Color::from_hex(0xffced4);
                params.leaf_cluster_size = 1.04;
            }
            TreeSpecies3d::Pine => {
                params.branch_levels = 3;
                params.canopy_density = 1.0;
                params.leaf_cluster_size = 1.54;
            }
            _ => {}
        }
        let tree = ProceduralTree3d::new(&params)?;
        let lods = tree.lods();
        let atlas = lods.bake_impostor(OctahedralImpostorBakeConfig {
            grid_size: 8,
            cell_size: 64,
            gutter_px: 2,
            ..Default::default()
        })?;
        let instances = sites
            .iter()
            .map(|&(x, z)| {
                let scale = Vec3::splat(rng.range_f32(0.70, 1.25));
                let rotation = Quat::from_rotation_y(rng.range_f32(0.0, TAU));
                let translation = ground(field, x, z) - Vec3::Y * 0.10;
                let wind = lods.wind_sway_instance(
                    rng.range_f32(0.0, TAU),
                    rng.range_f32(0.12, 0.27),
                    0.065,
                );
                MultiMesh3dInstance {
                    transform: Affine3A::from_scale_rotation_translation(
                        scale,
                        rotation,
                        translation,
                    ),
                    custom: wind.0,
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        tree.prepare(world)?.spawn_grove_with_atlas(
            world,
            MultiMesh3dInstances::new(instances)?,
            [28.0, 56.0, 84.0],
            &atlas,
        )?;
    }
    Ok(())
}
