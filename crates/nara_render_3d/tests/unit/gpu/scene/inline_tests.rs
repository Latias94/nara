use nara_scene::spatial::InheritedVisibility;

use super::*;

#[test]
fn skin_winding_accounts_for_mixed_and_missing_influences() {
    let reflected = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let singular = Mat4::from_scale(Vec3::new(0.0, 1.0, 1.0));
    let vertex = |joint| VertexSkin {
        joints: [joint, u16::MAX, 0, 0],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    let classify = |palette: &[Mat4], skin: &[VertexSkin]| {
        SkinWinding::from_palette(palette, || skin_joint_range(skin))
    };
    let skin = [vertex(0), vertex(1)];
    assert_eq!(classify(&[], &skin), SkinWinding::Positive);
    assert_eq!(
        SkinWinding::from_palette(&[Mat4::IDENTITY, Mat4::IDENTITY], || {
            panic!("positive palettes do not need mesh skin metadata")
        }),
        SkinWinding::Positive
    );
    assert_eq!(
        classify(&[reflected], &[vertex(0)]),
        SkinWinding::UniformReflection(0)
    );
    assert_eq!(
        classify(&[Mat4::IDENTITY, reflected], &[vertex(1)]),
        SkinWinding::UniformReflection(1)
    );
    assert_eq!(
        classify(&[reflected, reflected], &skin),
        SkinWinding::UniformReflection(0)
    );
    for palette in [
        &[reflected, Mat4::IDENTITY][..],
        &[reflected, singular],
        &[reflected, Mat4::from_translation(Vec3::X) * reflected],
        &[reflected],
    ] {
        assert_eq!(classify(palette, &skin), SkinWinding::Uncertain);
    }
    assert_eq!(classify(&[reflected], &[vertex(1)]), SkinWinding::Positive);
}

#[test]
fn negative_joints_can_blend_into_positive_winding() {
    use std::sync::Arc;

    use nara_asset::model::{MeshAsset, MeshAttributes};

    use crate::{Mesh3d, SkinnedMesh};

    let a = Mat4::from_scale(Vec3::new(-2.0, 1.0, 1.0));
    let b = Mat4::from_scale(Vec3::new(1.0, -2.0, 1.0));
    let blend = (a + b) * 0.5;
    assert!(a.determinant() < 0.0 && b.determinant() < 0.0);
    assert!(blend.determinant() > 0.0);
    let triangle_normal = blend
        .transform_vector3(Vec3::X)
        .cross(blend.transform_vector3(Vec3::Y));
    assert!(triangle_normal.z > 0.0);

    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let mut world = World::new();
    world.spawn((
        Mesh3d(Arc::new(mesh)),
        SkinnedMesh::new(vec![a, b]).unwrap(),
        GlobalTransform3d::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let mut scene = Scene::default();
    scene.instances.sync(&world, &LodViews::default());

    assert!(scene.instances.draws[0].double_sided);
    assert!(!scene.instances.draws[0].reflected);
    assert_eq!(scene.instances.data[0].skin_count, 2);
}
