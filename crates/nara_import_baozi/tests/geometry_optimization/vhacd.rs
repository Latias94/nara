use nara_asset::model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange};
use nara_core::Vec3;
use nara_import_baozi::optimize::{VhacdSettings, vhacd_decompose_mesh};

use super::fixtures::{BOX_FACES, box_vertices, contains};

#[test]
fn only_declared_triangles_contribute_to_hulls() {
    let mut positions = box_vertices(Vec3::ZERO, Vec3::ONE).to_vec();
    positions.extend([
        Vec3::splat(100.0),
        Vec3::new(80.0, 100.0, 100.0),
        Vec3::new(100.0, 80.0, 100.0),
    ]);
    let mut indices = vec![8, 9, 10];
    indices.extend(BOX_FACES.into_iter().flatten());
    indices.extend([8, 9, 10]);
    let mesh = MeshAsset::from_streams(
        positions,
        Indices::U32(indices),
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        vec![SubMeshRange {
            first_index: 3,
            index_count: 36,
        }],
    )
    .unwrap();
    let hulls = vhacd_decompose_mesh(&mesh, VhacdSettings::default()).unwrap();
    assert_eq!(hulls.len(), 1);
    assert!(contains(&hulls[0], Vec3::splat(0.5)));
    assert!((hulls[0].volume - 1.0).abs() < 1e-5);
}

#[test]
fn open_component_does_not_make_a_closed_neighbor_hollow() {
    let mut positions = box_vertices(Vec3::ZERO, Vec3::ONE).to_vec();
    positions.extend([
        Vec3::X * 1.5,
        Vec3::X * 1.5 + Vec3::Y,
        Vec3::X * 1.5 + Vec3::Z,
    ]);
    let indices = BOX_FACES.into_iter().flatten().chain([8, 9, 10]).collect();
    let mesh = MeshAsset::new(positions, indices, MeshAttributes::default()).unwrap();
    let hulls = vhacd_decompose_mesh(&mesh, VhacdSettings::default()).unwrap();
    assert!(hulls.iter().any(|hull| contains(hull, Vec3::splat(0.5))));
    assert!((0.95..1.2).contains(&hulls.iter().map(|hull| hull.volume).sum::<f32>()));
}

#[test]
fn planar_voxels_at_large_coordinates_encode_a_valid_volume() {
    let x = 1e6;
    let positions = vec![
        Vec3::new(x, 0.0, 0.0),
        Vec3::new(x, 1.0, 0.0),
        Vec3::new(x, 0.0, 1.0),
    ];
    let mesh = MeshAsset::new(positions, vec![0, 1, 2], MeshAttributes::default()).unwrap();
    let hulls = vhacd_decompose_mesh(
        &mesh,
        VhacdSettings {
            resolution: 64,
            ..Default::default()
        },
    )
    .unwrap();
    let bytes = nara_import_baozi::optimize::ConvexHullSetAsset::new(hulls)
        .unwrap()
        .encode_cooked();
    let hulls = nara_import_baozi::optimize::decode_convex_hulls(&bytes).unwrap();
    assert!(
        hulls
            .iter()
            .any(|hull| contains(hull, Vec3::new(x, 0.25, 0.25)))
    );
    assert!(hulls.iter().all(|hull| hull.volume > 0.0));
}
