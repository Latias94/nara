use std::sync::Arc;

use nara_core::{Quat, Vec2, Vec3};
use nara_scene::spatial::{GlobalTransform3d, Transform3d};
use nara_world_3d::{Heightfield3dAsset, HeightfieldError};

fn field() -> Heightfield3dAsset {
    Heightfield3dAsset::new(
        2,
        2,
        Vec2::new(4.0, 2.0),
        2.0,
        Arc::from([0.0, 2.0, 1.0, 9.0]),
    )
    .unwrap()
}

#[test]
fn nter_v1_round_trips_both_payloads_and_keeps_runtime_revisions_distinct() {
    let base = field();
    let weights = [
        [128, 0, 0, 0],
        [0, 255, 0, 0],
        [0, 0, 255, 0],
        [0, 0, 0, 64],
    ];
    let weighted = base.clone().with_splat_weights(weights).unwrap();
    let different = base.clone().with_splat_weights([[0; 4]; 4]).unwrap();
    assert_eq!(base.id(), weighted.id());
    assert!(base.generation() < weighted.generation());
    assert!(weighted.generation() < different.generation());
    assert!(Arc::ptr_eq(base.heights(), weighted.heights()));
    for (flags, source) in [(0, base), (1, weighted)] {
        let cooked = source.encode_cooked().unwrap();
        assert_eq!(&cooked[..8], &[b'N', b'T', b'E', b'R', 1, 0, flags, 0]);
        assert_eq!(&cooked[8..16], &[2, 0, 0, 0, 2, 0, 0, 0]);
        let decoded = Heightfield3dAsset::from_cooked(&cooked).unwrap();
        assert_eq!(decoded.encode_cooked().unwrap(), cooked);
        assert_eq!((decoded.rows(), decoded.columns()), (2, 2));
        assert_eq!(decoded.size(), Vec2::new(4.0, 2.0));
        assert_eq!(decoded.height_scale(), 2.0);
        assert_eq!(&**decoded.heights(), &[0.0, 2.0, 1.0, 9.0]);
        assert!(decoded.id() > source.id());
        assert_eq!(
            decoded.splat_weights().map(|w| w.as_ref()),
            (flags == 1).then_some(weights.as_slice())
        );
    }
}

#[test]
fn nter_rejects_invalid_headers_payloads_and_unbounded_dimensions() {
    let good = field().encode_cooked().unwrap();
    let patch_u32 = |offset, word: u32| {
        let mut bytes = good.clone();
        bytes[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        bytes
    };
    let cases = [
        (patch_u32(0, 0), HeightfieldError::InvalidHeader),
        (patch_u32(4, 0), HeightfieldError::UnsupportedVersion(0)),
        (patch_u32(4, 2), HeightfieldError::UnsupportedVersion(2)),
        (
            patch_u32(4, 1 | (2 << 16)),
            HeightfieldError::UnknownFlags(2),
        ),
        (patch_u32(8, u32::MAX), HeightfieldError::InvalidDimensions),
        (patch_u32(12, 1), HeightfieldError::InvalidDimensions),
        (
            patch_u32(16, f32::INFINITY.to_bits()),
            HeightfieldError::InvalidScale,
        ),
        (
            patch_u32(20, (-3.0_f32).to_bits()),
            HeightfieldError::InvalidScale,
        ),
        (patch_u32(24, 0), HeightfieldError::InvalidScale),
        (
            patch_u32(28, f32::NAN.to_bits()),
            HeightfieldError::InvalidHeight(0),
        ),
        (
            patch_u32(28, f32::MAX.to_bits()),
            HeightfieldError::InvalidHeight(0),
        ),
        (
            patch_u32(4, 1 | (1 << 16)),
            HeightfieldError::ByteCount {
                expected: 60,
                actual: 44,
            },
        ),
    ];
    for (bytes, expected) in cases {
        assert_eq!(
            Heightfield3dAsset::from_cooked(&bytes).unwrap_err(),
            expected
        );
    }
    for len in 0..good.len() {
        assert!(Heightfield3dAsset::from_cooked(&good[..len]).is_err());
    }
    let mut trailing = good;
    trailing.push(0);
    assert!(matches!(
        Heightfield3dAsset::from_cooked(&trailing),
        Err(HeightfieldError::ByteCount { .. })
    ));
    assert_eq!(
        Heightfield3dAsset::from_fn(usize::MAX, 2, Vec2::ONE, 1.0, |_, _| unreachable!())
            .unwrap_err(),
        HeightfieldError::InvalidDimensions
    );
    assert_eq!(
        field().with_splat_weights([[0; 4]; 3]).unwrap_err(),
        HeightfieldError::SampleCount {
            expected: 4,
            actual: 3
        }
    );
}

#[test]
fn sample_height_and_normal_use_the_two_rapier_triangles_on_a_noncoplanar_cell() {
    let field = field();
    let cases = [
        (-1.0, -0.5, 1.5, Vec3::new(-1.0, 1.0, -1.0)),
        (1.0, 0.5, 10.5, Vec3::new(-4.0, 1.0, -7.0)),
        (0.0, 0.0, 3.0, Vec3::new(-1.0, 1.0, -1.0)),
        (-2.0, -1.0, 0.0, Vec3::new(-1.0, 1.0, -1.0)),
        (2.0, 1.0, 18.0, Vec3::new(-4.0, 1.0, -7.0)),
    ];
    for (x, z, height, normal) in cases {
        assert_eq!(field.sample_height(x, z), Some(height));
        let actual = field.sample_normal(x, z).unwrap();
        assert!(actual.abs_diff_eq(normal.normalize(), 1e-6), "{actual}");
        assert!(actual.y > 0.0);
    }
    assert_eq!(field.sample_height(2.001, 0.0), None);
    assert_eq!(field.sample_normal(0.0, f32::NAN), None);

    let rectangular =
        Heightfield3dAsset::from_fn(3, 4, Vec2::new(6.0, 2.0), 0.5, |x, z| x + 10.0 * z).unwrap();
    assert_eq!(
        &**rectangular.heights(),
        &[-13., -11., -9., -7., -3., -1., 1., 3., 7., 9., 11., 13.]
    );
    assert!((rectangular.sample_height(0.7, -0.35).unwrap() + 1.4).abs() < 1e-6);
}

#[test]
fn normalized_splats_and_world_queries_follow_the_centered_local_axes() {
    let field = field()
        .with_splat_weights([[0; 4], [0, 200, 0, 0], [0, 0, 100, 0], [0, 0, 0, 100]])
        .unwrap();
    let base = [1., 0., 0., 0.];
    assert_eq!(field.sample_splat(0.0, 0.0), [0.0, 0.5, 0.25, 0.25]);
    assert_eq!(field.sample_splat(-2.0, -1.0), base);
    assert_eq!(field.sample_splat(0.0, 1.1), base);

    let rotation = Quat::from_rotation_z(0.4) * Quat::from_rotation_y(-0.3);
    let scale = Vec3::new(2.0, 3.0, 0.5);
    let transform = GlobalTransform3d::from_transform(
        Transform3d::from_xyz(15.0, 4.0, -2.0)
            .with_rotation(rotation)
            .with_scale(scale),
    );
    let position = transform.transform_point(Vec3::new(-1.0, 4.0, -0.5));
    let expected = transform.transform_point(Vec3::new(-1.0, 1.5, -0.5));
    let world = field.sample_surface_world(&transform, position).unwrap();
    assert!(world.abs_diff_eq(expected, 1e-5));
    assert_eq!(
        field.sample_height_world(&transform, position),
        Some(world.y)
    );
    let expected_normal = (rotation * (Vec3::new(-1.0, 1.0, -1.0) / scale)).normalize();
    assert!(
        field
            .sample_normal_world(&transform, position)
            .unwrap()
            .abs_diff_eq(expected_normal, 1e-6)
    );
    let center = transform.transform_point(Vec3::ZERO);
    assert_eq!(
        field.sample_splat_world(&transform, center),
        [0.0, 0.5, 0.25, 0.25]
    );
    let singular =
        GlobalTransform3d::from_transform(Transform3d::from_scale(Vec3::new(0.0, 1.0, 1.0)));
    assert_eq!(field.sample_height_world(&singular, position), None);
}
