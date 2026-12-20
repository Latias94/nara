use nara_core::{Affine3A, AssetId, Color, EntityUuid, Mat3, Vec2, Vec3, Vec4};
use uuid::Uuid;

use nara_asset::{
    AssetProductRef, ImportedProductId, NpakEntryKind,
    image::{AddressMode, FilterMode, SamplerDescriptor},
    model::*,
};

#[cfg(feature = "cooked-portable")]
#[path = "../support/model_assets/cooked.rs"]
mod cooked;
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
#[path = "../support/model_assets/runtime.rs"]
mod runtime;

#[test]
fn named_model_products_use_disjoint_keys_and_reject_empty_names() {
    let source = "036d94a6-5967-11ed-aebe-0242ac120002".parse().unwrap();
    let name = "géométrie/骨:0";
    for (reference, key) in [
        (
            named_material_product(source, name),
            format!("material:name:{name}"),
        ),
        (
            named_mesh_product(source, name, 2),
            format!("mesh:name:{name}:2"),
        ),
        (
            named_skinned_mesh_product(source, name, 2),
            format!("mesh:name:{name}:2:skinned"),
        ),
        (
            named_skeleton_product(source, name),
            format!("skeleton:name:{name}"),
        ),
    ] {
        assert_eq!(reference, AssetProductRef::named(source, &key));
    }
    assert_ne!(
        named_mesh_product(source, name, 0),
        named_mesh_product(source, name, 2)
    );
    assert_eq!(named_material_product(source, ""), None);
    assert_eq!(named_mesh_product(source, "", 0), None);
    assert_eq!(named_skinned_mesh_product(source, "", 0), None);
    assert_eq!(named_skeleton_product(source, ""), None);
}

#[test]
fn named_node_paths_derive_inductively_and_preserve_segment_boundaries() {
    let source: AssetId = "036d94a6-5967-11ed-aebe-0242ac120002".parse().unwrap();
    let root_namespace = Uuid::new_v5(&source.as_uuid(), b"node:path");
    let first = Uuid::new_v5(&root_namespace, "é/根".as_bytes());
    let expected = Uuid::new_v5(&first, b"b");
    let root_id = named_node_id(source, &["é/根"]).unwrap();
    assert_eq!(root_id, EntityUuid::try_from_uuid(first).unwrap());
    assert_eq!(
        named_node_id(source, &["é/根", "b"]),
        EntityUuid::try_from_uuid(expected).ok(),
    );
    assert_eq!(
        named_node_child_id(root_id, "b"),
        named_node_id(source, &["é/根", "b"]),
    );
    assert_ne!(
        named_node_id(source, &["a/b"]),
        named_node_id(source, &["a", "b"])
    );
    assert_ne!(
        named_node_id(source, &["a/b", "c"]),
        named_node_id(source, &["a", "b/c"]),
    );
    assert_eq!(named_node_id(source, &[]), None);
    assert_eq!(named_node_id(source, &["Root", ""]), None);
    assert_eq!(named_node_id(source, &["", "Leaf"]), None);
    assert_eq!(named_node_child_id(root_id, ""), None);
}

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

fn morphed_mesh() -> MeshAsset {
    mesh()
        .with_morph_targets(
            vec![
                MeshMorphTarget {
                    positions: Some(MorphDelta3d::Dense(vec![Vec3::Y, -Vec3::Y, Vec3::ZERO])),
                    normals: None,
                    tangents: Some(MorphDelta3d::Sparse {
                        indices: vec![0, 2],
                        values: vec![Vec3::ZERO, Vec3::new(0.0, -0.125, 0.25)],
                    }),
                },
                MeshMorphTarget {
                    normals: Some(MorphDelta3d::Sparse {
                        indices: vec![1],
                        values: vec![Vec3::splat(0.25)],
                    }),
                    ..Default::default()
                },
                MeshMorphTarget::default(),
            ],
            vec![-0.125, 1.25, -0.0],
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
        AssetProductRef::new(
            id,
            ImportedProductId::subproduct(Uuid::from_u128(auxiliary)).unwrap(),
        )
    }
}

fn texture(image: AssetProductRef) -> TextureBinding3d {
    TextureBinding3d {
        texture: image.into(),
        uv_set: TextureUvSet::Uv1,
        uv_transform: UvTransform2d::IDENTITY,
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
        emissive: nara_core::LinearRgb::new(2.0, 0.25, 0.0),
        normal_scale: 0.75,
        occlusion_strength: 0.5,
        alpha_mode: AlphaMode::Mask { cutoff: 0.25 },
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
                    -1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0,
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
                morph_weights: None,
                camera: None,
                light: None,
            },
            ModelNode {
                id: "0193a100-1111-7000-8000-000000000002".parse().unwrap(),
                name: "root".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: Vec::new(),
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            },
        ],
        vec![product(10, 6), product(10, 5)],
    )
    .unwrap()
}

#[test]
fn model_node_transforms_reject_shear_and_accept_signed_and_zero_scales() {
    let mut node = model().nodes()[1].clone();
    node.local_transform =
        Affine3A::from_mat3(Mat3::from_cols(Vec3::X, Vec3::X + Vec3::Y, Vec3::Z));
    assert!(matches!(
        ModelAsset::new(vec![node.clone()]),
        Err(ModelAssetError::InvalidLocalTransform { index: 0 })
    ));

    for scale in [Vec3::new(-1.0, 1.0, 1.0), Vec3::new(0.0, 1.0, 1.0)] {
        node.local_transform = Affine3A::from_scale(scale);
        let model = ModelAsset::new(vec![node.clone()]).unwrap();
        assert_eq!(model.nodes()[0].local_transform, node.local_transform);
    }
}

#[test]
fn model_node_transform_uses_normalized_axis_tolerance() {
    let mut node = model().nodes()[1].clone();
    for (projection, valid) in [(1e-4, true), (1.01e-4, false)] {
        let y = 3.0 * Vec3::new(projection, 1.0, 0.0);
        node.local_transform = Affine3A::from_mat3(Mat3::from_cols(2.0 * Vec3::X, y, Vec3::Z));
        assert_eq!(ModelAsset::new(vec![node.clone()]).is_ok(), valid);
    }
}

fn local_axes() -> ModelLocalAxes {
    ModelLocalAxes {
        right: -Vec3::Z,
        up: Vec3::Y,
        forward: Vec3::X,
    }
}

fn attachment_axes_at_raw_dot_limit() -> ModelLocalAxes {
    ModelLocalAxes {
        right: Vec3::X,
        up: Vec3::new(1e-4, 0.99996, 0.0),
        forward: -Vec3::Z,
    }
}

#[test]
fn model_rejects_camera_and_light_axes_outside_normalized_dot_tolerance() {
    let axes = attachment_axes_at_raw_dot_limit();
    let mut node = model().nodes()[1].clone();
    node.camera = Some(ModelCamera {
        local_axes: axes,
        ..perspective_camera()
    });
    assert!(matches!(
        ModelAsset::new(vec![node.clone()]),
        Err(ModelAssetError::InvalidCameraAxes { index: 0 })
    ));

    node.camera = None;
    node.light = Some(ModelLight {
        local_axes: axes,
        ..spot_light()
    });
    assert!(matches!(
        ModelAsset::new(vec![node]),
        Err(ModelAssetError::InvalidLightAxes { index: 0 })
    ));
}

fn perspective_camera() -> ModelCamera {
    ModelCamera {
        name: Some("View α".into()),
        local_axes: local_axes(),
        projection: ModelCameraProjection::Perspective {
            vertical_fov: 0.9,
            aspect_ratio: None,
            near: 0.125,
            far: None,
        },
    }
}

fn spot_light() -> ModelLight {
    ModelLight {
        name: None,
        local_axes: local_axes(),
        color: nara_core::LinearRgb::new(0.125, 0.5, 2.0),
        intensity: 180.0,
        kind: ModelLightKind::Spot {
            range: Some(40.0),
            inner_angle: 0.25,
            outer_angle: 0.5,
        },
    }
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
fn mesh_requires_one_valid_auxiliary_row_per_vertex() {
    let row = MeshAuxVertex::default();
    assert!(matches!(
        mesh().with_aux(Some(vec![row; 2])),
        Err(MeshAssetError::AttributeLength {
            attribute: "auxiliary data",
            expected: 3,
            actual: 2,
        })
    ));
    for invalid in [
        MeshAuxVertex {
            geo_normal: [0.0; 3],
            ..row
        },
        MeshAuxVertex {
            thickness: -0.1,
            ..row
        },
        MeshAuxVertex {
            wind_bend_weight: f32::NAN,
            ..row
        },
        MeshAuxVertex {
            wind_tip_weight: 1.1,
            ..row
        },
        MeshAuxVertex {
            wind_phase: f32::INFINITY,
            ..row
        },
        MeshAuxVertex {
            accumulation_weight: -0.1,
            ..row
        },
    ] {
        assert!(matches!(
            mesh().with_aux(Some(vec![row, invalid, row])),
            Err(MeshAssetError::InvalidAttribute {
                attribute: "auxiliary data",
                vertex: 1,
            })
        ));
    }
}

#[test]
fn mesh_keeps_independent_morph_streams_and_target_defaults() {
    let asset = morphed_mesh();
    assert!(mesh().morph_targets().is_empty());
    assert!(mesh().default_morph_weights().is_empty());
    assert_eq!(asset.bounds(), mesh().bounds());
    assert_eq!(asset.default_morph_weights(), &[-0.125, 1.25, -0.0]);
    assert_eq!(
        asset.default_morph_weights()[2].to_bits(),
        (-0.0f32).to_bits()
    );
    assert_eq!(asset.morph_targets()[1].positions, None);
    assert_eq!(asset.morph_targets()[2], MeshMorphTarget::default());
}

#[test]
fn mesh_requires_one_finite_default_per_morph_target() {
    assert!(matches!(
        mesh().with_morph_targets(vec![MeshMorphTarget::default()], vec![]),
        Err(MeshAssetError::MorphWeightCount {
            expected: 1,
            actual: 0
        })
    ));
    assert!(matches!(
        mesh().with_morph_targets(vec![MeshMorphTarget::default()], vec![f32::INFINITY]),
        Err(MeshAssetError::NonFiniteMorphWeight { target: 0 })
    ));
}

#[test]
fn mesh_rejects_malformed_morph_delta_streams() {
    let with_position_delta = |positions| {
        mesh().with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(positions),
                ..Default::default()
            }],
            vec![0.0],
        )
    };
    for (delta, expected, actual) in [
        (MorphDelta3d::Dense(vec![Vec3::ZERO; 2]), 3, 2),
        (
            MorphDelta3d::Sparse {
                indices: vec![1],
                values: Vec::new(),
            },
            1,
            0,
        ),
    ] {
        assert!(matches!(
            with_position_delta(delta),
            Err(MeshAssetError::MorphDeltaCount { target: 0, attribute: "position", expected: e, actual: a })
            if (e, a) == (expected, actual)
        ));
    }
    for (indices, bad_vertex) in [(vec![1, 1], 1), (vec![2, 0], 0), (vec![0, 3], 3)] {
        assert!(matches!(
            with_position_delta(MorphDelta3d::Sparse { indices, values: vec![Vec3::X; 2] }),
            Err(MeshAssetError::InvalidMorphIndex { target: 0, attribute: "position", vertex })
            if vertex == bad_vertex
        ));
    }
    assert!(matches!(
        with_position_delta(MorphDelta3d::Sparse {
            indices: vec![2],
            values: vec![Vec3::NAN],
        }),
        Err(MeshAssetError::NonFiniteMorphDelta {
            target: 0,
            attribute: "position",
            vertex: 2
        })
    ));
    with_position_delta(MorphDelta3d::Sparse {
        indices: Vec::new(),
        values: Vec::new(),
    })
    .unwrap();
}

#[test]
fn mesh_normal_and_tangent_morphs_require_their_base_streams() {
    let unshaded = MeshAsset::new(positions(), vec![0, 1, 2], MeshAttributes::default()).unwrap();
    let delta = MorphDelta3d::Dense(vec![Vec3::X; 3]);
    for (attribute, target) in [
        (
            "normal",
            MeshMorphTarget {
                normals: Some(delta.clone()),
                ..Default::default()
            },
        ),
        (
            "tangent",
            MeshMorphTarget {
                tangents: Some(delta),
                ..Default::default()
            },
        ),
    ] {
        assert!(matches!(
            unshaded.clone().with_morph_targets(vec![target], vec![1.0]),
            Err(MeshAssetError::MissingMorphBase { target: 0, attribute: found }) if found == attribute
        ));
    }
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
fn model_validates_local_attachments_and_morph_overrides() {
    let asset = model();
    for weights in [vec![], vec![f32::NAN]] {
        let mut nodes = asset.nodes().to_vec();
        nodes[0].morph_weights = Some(weights);
        assert!(matches!(
            ModelAsset::new(nodes),
            Err(ModelAssetError::InvalidMorphWeights { index: 0 })
        ));
    }

    let mut nodes = asset.nodes().to_vec();
    nodes[1].morph_weights = Some(vec![0.0]);
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::MorphWeightsWithoutMesh { index: 1 })
    ));

    let mut nodes = asset.nodes().to_vec();
    let mut camera = perspective_camera();
    camera.local_axes.forward = camera.local_axes.right;
    nodes[1].camera = Some(camera);
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::InvalidCameraAxes { index: 1 })
    ));

    let mut nodes = asset.nodes().to_vec();
    let mut light = spot_light();
    light.kind = ModelLightKind::Point { range: Some(0.0) };
    nodes[1].light = Some(light);
    assert!(matches!(
        ModelAsset::new(nodes),
        Err(ModelAssetError::InvalidLightKind { index: 1 })
    ));
}

#[test]
fn uv_transform_rotates_counterclockwise_in_top_left_coordinates() {
    let rotation = UvTransform2d {
        rotation: std::f32::consts::FRAC_PI_2,
        ..UvTransform2d::IDENTITY
    };
    assert!(rotation.apply(Vec2::Y).abs_diff_eq(Vec2::X, 1e-6));
    assert!(rotation.apply(Vec2::X).abs_diff_eq(-Vec2::Y, 1e-6));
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
            alpha_mode: AlphaMode::Mask { cutoff: -0.05 },
            ..Material3dDescriptor::default()
        }),
        Err(Material3dAssetError::InvalidFactor("alpha cutoff"))
    ));
}

#[cfg(feature = "serde")]
#[test]
fn primitive_ron_defaults_to_no_bands_and_preserves_bounds() {
    let mesh = AssetProductRef::primary("0193f601-2100-7000-8000-000000000017".parse().unwrap());
    let old = format!(
        "ModelPrimitive(mesh:{},material:None)",
        ron::to_string(&mesh).unwrap()
    );
    let mut manifest: ModelPrimitiveManifest = ron::from_str(&old).unwrap();
    assert!(manifest.lods.is_empty());
    manifest.lods.push(ModelPrimitiveLod {
        mesh,
        triangle_count: 2,
        geometric_error: 0.,
        max_distance: Some(10.),
        bounds: nara_core::Aabb3d::new(Vec3::ZERO, Vec3::ONE),
    });
    assert_eq!(
        ron::from_str::<ModelPrimitiveManifest>(&ron::to_string(&manifest).unwrap()).unwrap(),
        manifest
    );
}
