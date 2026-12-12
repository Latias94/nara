use nara_asset::convex_hull::{ConvexHull3d, ConvexHullError, ConvexHullSetAsset};
use nara_core::Vec3;

const TETRA_FACES: [u32; 12] = [0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3];

#[test]
fn ncvx_preserves_thin_hulls_in_distant_local_coordinates() {
    let x = 1_000_000.0_f32;
    let origin = Vec3::splat(x);
    let vertices = vec![
        origin,
        Vec3::new(x.next_up(), x, x),
        origin + Vec3::Y,
        origin + Vec3::Z,
    ];
    let hull = ConvexHull3d::new(vertices, TETRA_FACES.into()).unwrap();
    assert!((hull.volume - (x.next_up() - x) / 6.0).abs() < 1e-8);
    let set = ConvexHullSetAsset::new(vec![hull]).unwrap();
    assert_eq!(
        ConvexHullSetAsset::from_cooked(&set.encode_cooked()),
        Ok(set)
    );
}

#[test]
fn ncvx_rejects_duplicate_geometry_and_open_shells() {
    let hull = ConvexHull3d::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z],
        TETRA_FACES.into(),
    )
    .unwrap();
    let bytes = ConvexHullSetAsset::new(vec![hull]).unwrap().encode_cooked();
    let mut duplicate = bytes.clone();
    // The second vertex now occupies the same position as the first, including signed zero.
    duplicate[20..32].copy_from_slice(&[0, 0, 0, 128, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        ConvexHullSetAsset::from_cooked(&duplicate),
        Err(ConvexHullError::InvalidHull)
    );

    let mut open = bytes;
    let triangle = open.len() - 3;
    open[triangle..].copy_from_slice(&[0, 2, 1]);
    assert_eq!(
        ConvexHullSetAsset::from_cooked(&open),
        Err(ConvexHullError::InvalidHull)
    );
}
