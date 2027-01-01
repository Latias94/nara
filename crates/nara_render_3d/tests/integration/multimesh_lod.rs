use nara_asset::model::{MeshAsset, MeshAttributes};
use nara_core::Vec2;
use nara_render_3d::{Mesh3d, MultiMeshLod3d};
use std::sync::Arc;
include!("../common/quad.rs");

#[test]
fn multimesh_lod_transitions_validate_nested_distance_and_screen_bands() {
    let mesh = quad(Vec2::ONE).0;
    let near = MultiMeshLod3d {
        material: None,
        mesh: mesh.clone(),
        min_distance: 10.0,
        max_screen_fraction: Some(0.6),
    };
    let far = MultiMeshLod3d {
        material: None,
        mesh,
        min_distance: 28.0,
        max_screen_fraction: Some(0.3),
    };
    assert!(MultiMeshLod3d::valid_levels(&[near.clone(), far.clone()]));
    assert!(!MultiMeshLod3d::valid_levels(&[far.clone(), near.clone()]));
    assert!(!MultiMeshLod3d::valid_levels(&[near.clone(), near.clone()]));
    assert!(!MultiMeshLod3d::valid_levels(&[MultiMeshLod3d {
        min_distance: f32::NAN,
        ..far.clone()
    }]));
    assert!(!MultiMeshLod3d::valid_levels(&[MultiMeshLod3d {
        max_screen_fraction: Some(1.2),
        ..far
    }]));
}
