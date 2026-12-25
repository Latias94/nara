use super::*;
use nara_asset::{
    Assets, allocate_anonymous_handle,
    model::{MeshAttributes, MeshMorphTarget},
};
use nara_render_data_3d::MultiMesh3dInstances;

#[test]
fn preview_reuse_of_address_and_slot_revision_revalidates_geometry_and_target_count() {
    let handle = allocate_anonymous_handle().unwrap();
    let multi = MultiMesh3d::new(handle, MultiMesh3dInstances::default());
    let base = || {
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap()
    };
    let mut assets = Assets::default();
    assets.insert(handle, base());
    let revision = Some(assets.slot_revision(handle));
    let morph = |mesh: MeshAsset, delta: f32, count| {
        mesh.with_morph_targets(
            vec![
                MeshMorphTarget {
                    positions: Some(MorphDelta3d::Dense(vec![Vec3::X * delta; 3])),
                    ..Default::default()
                };
                count
            ],
            vec![1.0; count],
        )
        .unwrap()
    };
    // Reuse the same allocation throughout, just as an unpublished preview can do.
    let mut slot = Box::new(morph(base(), 1., 2));
    let extents = |mesh: &MeshAsset| morph_extents(mesh, &multi, revision);
    assert_eq!(&*extents(&slot), &[Vec3::X; 2]);
    let replacement = base();
    *slot = morph(replacement.clone(), 2., 2);
    assert_eq!(&*extents(&slot), &[Vec3::X * 2.; 2]);
    *slot = morph(replacement, 3., 1);
    let padding = mesh_padding(&slot, &multi, None, None, revision).unwrap();
    assert!((3.0..3.01).contains(&padding.x));
    assert_eq!(&*extents(&slot), &[Vec3::X * 3.]);
}
