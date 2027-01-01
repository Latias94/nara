use super::*;
#[test]
fn transmission_layers_preserve_overlap_order_and_max_mip() {
    let mut scratch = Default::default();
    let rect = |x| nara_render_core::ViewportRect::new(x, 0, 10, 20).unwrap();
    let windows = (0..20).map(|i| (rect(10 * i), i % 4));
    assert_eq!(transmission_layer(&mut scratch, windows.clone()), (20, 3));
    assert_eq!(
        transmission_layer(&mut scratch, windows.chain([(rect(4), 8), (rect(250), 4)])),
        (20, 3)
    );
    assert_eq!(
        transmission_layer(&mut scratch, [(rect(4), 8), (rect(250), 4)].into_iter()),
        (2, 8)
    );
}

#[test]
fn spatial_layers_match_pairwise_reference() {
    use nara_render_core::ViewportRect;
    let mut grid = Default::default();
    let mut rects = (0..1024)
        .map(|i| {
            (
                ViewportRect::new(i % 32 * 40, i / 32 * 40, 40, 40).unwrap(),
                i % 7,
            )
        })
        .collect::<Vec<_>>();
    rects.extend((0..900).map(|i| {
        (
            ViewportRect::new(i * 73 % 811, i * 311 % 601, 1 + i % 150, 3 + i % 211).unwrap(),
            i % 5,
        )
    }));
    rects.push((ViewportRect::new(0, 0, 4096, 4096).unwrap(), 8));
    let mut rest = rects.as_slice();
    while !rest.is_empty() {
        let mut count = 0;
        let mut mip = 0;
        for &(r, level) in rest {
            if rest[..count].iter().any(|(a, _)| {
                a.physical_x < r.physical_x + r.physical_width
                    && r.physical_x < a.physical_x + a.physical_width
                    && a.physical_y < r.physical_y + r.physical_height
                    && r.physical_y < a.physical_y + a.physical_height
            }) {
                break;
            }
            count += 1;
            mip = mip.max(level);
        }
        assert_eq!(
            transmission_layer(&mut grid, rest.iter().copied()),
            (count, mip)
        );
        rest = &rest[count..];
    }
}

#[test]
fn clustered_decal_overrides_the_zero_roughness_mip_bound() {
    assert_eq!(transmission_mip_level(11, 0.0, false, false), 0);
    assert_eq!(transmission_mip_level(11, 0.0, false, true), 11);
    assert_eq!(transmission_mip_level(11, 0.1, false, false), 2);
    assert_eq!(transmission_mip_level(11, 0.0, true, false), 11);
}

#[test]
fn refraction_exit_overlap_splits_disjoint_glass_writes() {
    use crate::gpu::batch::refraction_footprint;
    use nara_asset::model::Material3dDescriptor;
    use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
    use nara_render_core::ViewportRect;
    let viewport = ViewportRect::new(16, 32, 1000, 500).unwrap();
    let rect = |x, thickness_factor, level| {
        let bounds = Aabb3d::from_center_half_extents(Vec3::new(x, 0., 0.5), Vec3::splat(0.05));
        refraction_footprint(
            Vec3::ZERO,
            Mat4::IDENTITY,
            viewport,
            [(bounds, &Affine3A::IDENTITY)].into_iter(),
            level,
            Some(&Material3dDescriptor {
                ior: 1.5,
                thickness_factor,
                ..Default::default()
            }),
        )
    };
    let mut grid = Default::default();
    for (x, thickness, level, expected) in [
        (0.0, 0.0, 0, 2),
        (0.0, 0.0001, 0, 1),
        (0.6, 0.0001, 0, 2),
        (0.0, 0.0, 6, 1),
    ] {
        let draws = [-0.4, x].map(|x| (rect(x, thickness, level), level));
        assert_eq!(transmission_layer(&mut grid, draws.into_iter()).0, expected);
    }
}

#[test]
fn glass_footprints_are_translation_invariant() {
    use crate::gpu::batch::refraction_footprint;
    use nara_asset::model::Material3dDescriptor;
    use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
    use nara_render_core::ViewportRect;
    let viewport = ViewportRect::new(0, 0, 1000, 500).unwrap();
    let layers = |origin: Vec3| {
        let rects = [-0.5, -0.25, 0.5].map(|x| {
            let bounds = Aabb3d::from_center_half_extents(
                origin + Vec3::new(x, 0., 0.5),
                Vec3::splat(0.125),
            );
            refraction_footprint(
                origin,
                Mat4::IDENTITY,
                viewport,
                [(bounds, &Affine3A::IDENTITY)].into_iter(),
                0,
                Some(&Material3dDescriptor {
                    ior: 1.5,
                    thickness_factor: 0.00005,
                    ..Default::default()
                }),
            )
        });
        let counts = [1, 2].map(|i| {
            transmission_layer(
                &mut Default::default(),
                [rects[0], rects[i]].map(|r| (r, 0)).into_iter(),
            )
            .0
        });
        (rects, counts)
    };
    let reference = layers(Vec3::ZERO);
    assert_eq!(reference.1, [1, 2]);
    assert_eq!(reference, layers(Vec3::splat(1_048_576.)));
}
