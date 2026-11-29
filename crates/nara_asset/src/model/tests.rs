use nara_core::{Affine3A, AssetId, Color, Vec2, Vec3, Vec4};
use uuid::Uuid;

use crate::{
    ImportedProductId,
    image::{AddressMode, FilterMode, SamplerDescriptor},
};

use super::*;

#[cfg(feature = "cooked")]
mod cooked;
#[cfg(all(feature = "runtime", feature = "cooked"))]
mod runtime;

fn positions() -> Vec<Vec3> {
    vec![
        Vec3::new(-1.0, 0.0, 3.0),
        Vec3::new(2.0, 1.0, 0.0),
        Vec3::new(0.0, -2.0, 1.0),
    ]
}

fn mesh() -> MeshAsset {
    MeshAsset::new(
        positions(),
        vec![2, 0, 1],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3]),
            tangents: Some(vec![Vec4::new(1.0, 0.0, 0.0, -1.0); 3]),
            tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            tex_coords_1: Some(vec![Vec2::new(1.25, -0.5); 3]),
            colors: Some(vec![Vec4::new(0.25, 0.5, 1.0, 0.75); 3]),
            skin: Some(vec![
                VertexSkin {
                    joints: [1, 0, 0, 0],
                    weights: [0.75, 0.25, 0.0, 0.0]
                };
                3
            ]),
        },
    )
    .unwrap()
}

fn joint(name: &str, parent: Option<u32>) -> SkeletonJoint {
    SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: Affine3A::from_translation(Vec3::Y),
        inverse_bind: Affine3A::from_translation(-Vec3::Y),
    }
}

fn skeleton() -> SkeletonAsset {
    SkeletonAsset::new(vec![joint("hand", Some(1)), joint("shoulder", None)]).unwrap()
}

fn product(source: u128, auxiliary: u128) -> AssetProductRef {
    let id = AssetId::try_from_uuid(Uuid::from_u128(source)).unwrap();
    if auxiliary == 0 {
        AssetProductRef::primary(id)
    } else {
        AssetProductRef::from_asset_id(
            id,
            ImportedProductId::subproduct(Uuid::from_u128(auxiliary)).unwrap(),
        )
    }
}

fn texture(image: AssetProductRef) -> MaterialTexture {
    MaterialTexture {
        image,
        uv_set: TextureUvSet::Uv1,
        sampler: SamplerDescriptor {
            min_filter: FilterMode::Nearest,
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::MirrorRepeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        },
    }
}

fn material() -> Material3dAsset {
    Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgba(0.2, 0.4, 0.6, 1.0),
        metallic: 0.2,
        roughness: 0.8,
        emissive: Vec3::new(2.0, 0.25, 0.0),
        normal_scale: 0.75,
        occlusion_strength: 0.5,
        alpha_mode: MaterialAlphaMode::Mask { cutoff: 0.25 },
        double_sided: true,
        base_color_texture: Some(texture(product(30, 0))),
        metallic_roughness_texture: Some(texture(product(10, 4))),
        occlusion_texture: Some(texture(product(10, 4))),
        ..Material3dDescriptor::default()
    })
    .unwrap()
}

fn model() -> ModelAsset {
    ModelAsset::with_animations(
        vec![
            ModelNode {
                id: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
                name: "body".into(),
                parent: Some(1),
                local_transform: Affine3A::from_cols_array(&[
                    1.0, 0.0, 0.0, 0.5, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0,
                ]),
                primitives: vec![
                    ModelPrimitive {
                        mesh: product(10, 1),
                        material: Some(product(10, 2)),
                    },
                    ModelPrimitive {
                        mesh: product(10, 1),
                        material: None,
                    },
                ],
                skin: Some(ModelSkin {
                    skeleton: product(10, 3),
                    joints: vec![1, 0],
                }),
            },
            ModelNode {
                id: "0193a100-1111-7000-8000-000000000002".parse().unwrap(),
                name: "root".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: Vec::new(),
                skin: None,
            },
        ],
        vec![product(10, 6), product(10, 5)],
    )
    .unwrap()
}

#[test]
fn mesh_derives_bounds_and_validates_the_resolved_joint_palette() {
    let asset = mesh();
    assert_eq!(asset.bounds().min(), Vec3::new(-1.0, -2.0, 0.0));
    assert_eq!(asset.bounds().max(), Vec3::new(2.0, 1.0, 3.0));
    asset.validate_skin(&skeleton()).unwrap();
    let short_palette = SkeletonAsset::new(vec![joint("root", None)]).unwrap();
    assert!(matches!(
        asset.validate_skin(&short_palette),
        Err(MeshAssetError::JointOutOfBounds {
            vertex: 0,
            joint: 1
        })
    ));
}

#[test]
fn mesh_requires_triangle_indices_and_complete_valid_vertex_streams() {
    assert!(matches!(
        MeshAsset::new(positions(), vec![1, 2], MeshAttributes::default()),
        Err(MeshAssetError::InvalidIndexCount(2))
    ));
    let attributes = MeshAttributes {
        normals: Some(vec![Vec3::Z; 2]),
        ..Default::default()
    };
    assert!(matches!(
        MeshAsset::new(positions(), vec![0, 1, 2], attributes),
        Err(MeshAssetError::AttributeLength {
            attribute: "normal",
            expected: 3,
            actual: 2
        })
    ));
    let attributes = MeshAttributes {
        skin: Some(vec![
            VertexSkin {
                joints: [0; 4],
                weights: [0.5, 0.0, 0.0, 0.0]
            };
            3
        ]),
        ..Default::default()
    };
    assert!(matches!(
        MeshAsset::new(positions(), vec![0, 1, 2], attributes),
        Err(MeshAssetError::InvalidAttribute {
            attribute: "skin weights",
            ..
        })
    ));
}

#[test]
fn model_links_keep_the_full_product_key_and_expected_kind() {
    let asset = model();
    assert_eq!(
        asset.dependencies().collect::<Vec<_>>(),
        [
            (product(10, 3), NpakEntryKind::Skeleton),
            (product(10, 1), NpakEntryKind::Mesh),
            (product(10, 2), NpakEntryKind::Material3d),
            (product(10, 1), NpakEntryKind::Mesh),
            (product(10, 6), NpakEntryKind::PropertyAnimation),
            (product(10, 5), NpakEntryKind::PropertyAnimation),
        ]
    );
    let mut nodes = asset.nodes().to_vec();
    nodes[0].primitives[0].material = Some(product(10, 1));
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::ConflictingProductKinds {
            first: NpakEntryKind::Mesh,
            second: NpakEntryKind::Material3d,
            ..
        })
    ));
}

#[test]
fn model_requires_distinct_animation_targets_and_valid_skin_bindings() {
    let model = model();
    let mut nodes = model.nodes().to_vec();
    nodes[1].id = nodes[0].id;
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::DuplicateNode(_))
    ));
    let mut nodes = model.nodes().to_vec();
    nodes[0].skin.as_mut().unwrap().joints = vec![1, 1];
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::InvalidJointNodes { index: 0 })
    ));
    let mut nodes = model.nodes().to_vec();
    nodes[0].skin.as_mut().unwrap().joints[0] = 2;
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::InvalidJointNodes { index: 0 })
    ));
}

#[test]
fn material_validates_procedural_inputs_and_reports_texture_products() {
    let asset = material();
    assert_eq!(
        asset.dependencies().collect::<Vec<_>>(),
        [
            (product(30, 0), NpakEntryKind::Image),
            (product(10, 4), NpakEntryKind::Image),
            (product(10, 4), NpakEntryKind::Image)
        ]
    );
    assert!(matches!(
        Material3dAsset::new(Material3dDescriptor {
            alpha_mode: MaterialAlphaMode::Mask { cutoff: -0.05 },
            ..Material3dDescriptor::default()
        }),
        Err(Material3dAssetError::InvalidFactor("alpha cutoff"))
    ));
}
