use super::*;

use CookedModelAssetError::InvalidCooked;
use nara_asset::image::AnisotropyClamp;

fn check_envelope<T>(
    bytes: &[u8],
    magic: &[u8; 4],
    decode: fn(&[u8]) -> Result<T, CookedModelAssetError>,
) {
    assert_eq!(&bytes[..magic.len()], magic);
    assert_eq!(&bytes[magic.len()..][..2], &1u16.to_le_bytes());
    for len in 0..bytes.len() {
        assert!(
            decode(&bytes[..len]).is_err(),
            "accepted a {len}-byte prefix"
        );
    }
    let mut corrupt = bytes.to_vec();
    corrupt.push(0);
    assert!(matches!(decode(&corrupt), Err(InvalidCooked(_))));
    corrupt.pop();
    for version in [0u16, 2, 3] {
        corrupt[magic.len()..][..2].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            decode(&corrupt),
            Err(CookedModelAssetError::UnsupportedVersion(found)) if found == version
        ));
    }
    corrupt[0] = b'!';
    assert!(matches!(
        decode(&corrupt),
        Err(InvalidCooked("incorrect magic"))
    ));
}

#[test]
fn nmsh_round_trips_static_and_skinned_meshes() {
    let static_mesh = MeshAsset::from_streams(
        positions(),
        Indices::U16(vec![0, 1, 1, 2]),
        MeshAttributes {
            tex_coords_1: Some(vec![Vec2::ONE; 3]),
            ..MeshAttributes::default()
        },
        MeshTopology::LineList,
        vec![SubMeshRange {
            first_index: 2,
            index_count: 2,
        }],
    )
    .unwrap();
    for asset in [mesh(), static_mesh, morphed_mesh()] {
        let bytes = asset.encode_cooked().unwrap();
        let decoded = MeshAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, asset);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);
        check_envelope(&bytes, b"NMSH", MeshAsset::from_cooked);
    }
}

#[test]
fn nmsh_v1_auxiliary_stream_is_optional_and_round_trips_with_morphs_and_uv1() {
    let morphing = morphed_mesh();
    let no_aux = morphing.encode_cooked().unwrap();
    assert_eq!(no_aux[6] & (1 << 6), 0);
    assert!(MeshAsset::from_cooked(&no_aux).unwrap().aux().is_none());
    let aux = [u32::MAX, 1 << 25, 3].map(|cluster_id| MeshAuxVertex {
        geo_normal: Vec3::NEG_Z.to_array(),
        thickness: 0.25,
        wind_bend_weight: 0.5,
        wind_tip_weight: 0.75,
        wind_phase: -2.25,
        accumulation_weight: 1.0,
        cluster_id,
        part_flags: 0x8bad_f00d,
    });
    let asset = morphing.with_aux(Some(aux.to_vec())).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(bytes[6] ^ no_aux[6], 1 << 6);
    assert_eq!(bytes.len() - no_aux.len(), 40 * aux.len());
    let decoded = MeshAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    assert_eq!(
        decoded.with_aux(None).unwrap().encode_cooked().unwrap(),
        no_aux
    );
    check_envelope(&bytes, b"NMSH", MeshAsset::from_cooked);

    // Bit 6 appends its rows ahead of the morph target payload.
    let aux_offset = mesh().encode_cooked().unwrap().len();
    let mut corrupt = bytes;
    corrupt[aux_offset + 12..][..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&corrupt),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidAttribute {
                attribute: "auxiliary data",
                vertex: 0
            }
        ))
    ));
}

#[test]
fn nmsh_rejects_unknown_streams_impossible_counts_and_invalid_values() {
    const FIRST_POSITION: usize = 26;
    let bytes = mesh().encode_cooked().unwrap();
    let mut invalid = bytes.clone();
    invalid[7] |= 0x80;
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked("unknown mesh stream flags"))
    ));

    invalid.clone_from(&bytes);
    invalid[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked(_)) | Err(CookedModelAssetError::TooLarge)
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_POSITION..][..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidAttribute {
                attribute: "position",
                vertex: 0
            }
        ))
    ));

    invalid.clone_from(&bytes);
    let first_index = FIRST_POSITION + 3 * 12;
    invalid[first_index..][..4].copy_from_slice(&3u32.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::IndexOutOfBounds {
                index: 0,
                vertex: 3
            }
        ))
    ));

    let mut invalid = bytes;
    let last_weight = invalid.len() - 4;
    invalid[last_weight..].copy_from_slice(&1.0f32.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidAttribute {
                attribute: "skin weights",
                vertex: 2
            }
        ))
    ));
}

#[test]
fn nmsh_rejects_invalid_mesh_counts_before_reading_morph_data() {
    const VERTEX_COUNT: usize = 8;
    const INDEX_COUNT: usize = 12;
    const TOPOLOGY: usize = 16;
    const TARGET_COUNT: usize = 22;
    const HEADER_SIZE: usize = 26;
    let bytes = mesh().encode_cooked().unwrap();
    let mut header: [u8; HEADER_SIZE] = bytes[..HEADER_SIZE].try_into().unwrap();
    header[TARGET_COUNT..].copy_from_slice(&u32::MAX.to_le_bytes());

    let mut no_vertices = header;
    no_vertices[VERTEX_COUNT..][..4].fill(0);
    assert!(matches!(
        MeshAsset::from_cooked(&no_vertices),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidVertexCount(0)
        ))
    ));

    for (count, topology) in [
        (0_u32, MeshTopology::PointList),
        (2, MeshTopology::TriangleList),
        (3, MeshTopology::LineList),
    ] {
        header[INDEX_COUNT..][..4].copy_from_slice(&count.to_le_bytes());
        header[TOPOLOGY] = topology as u8;
        assert!(matches!(
            MeshAsset::from_cooked(&header),
            Err(CookedModelAssetError::Mesh(MeshAssetError::InvalidIndexCount(found)))
                if found == count as usize
        ));
    }
}

#[test]
fn nmsh_rejects_bad_morph_counts_tags_indices_and_values() {
    const TARGET_COUNT: usize = 22;
    let first_weight = mesh().encode_cooked().unwrap().len();
    let first_stream = first_weight + 3 * 4;
    let first_sparse = first_stream + 1 + 3 * 12 + 1;
    let first_sparse_count = first_sparse + 1;
    let second_sparse_index = first_sparse_count + 4 + 4;
    let first_sparse_value = second_sparse_index + 4;
    let bytes = morphed_mesh().encode_cooked().unwrap();
    let mut invalid = bytes.clone();
    invalid[TARGET_COUNT..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::TooManyRows)
    ));

    invalid[TARGET_COUNT..][..4].copy_from_slice(&100u32.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked("record count exceeds remaining bytes"))
    ));

    invalid.clone_from(&bytes);
    invalid[first_stream] = 3;
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked("unknown morph delta stream tag"))
    ));

    invalid.clone_from(&bytes);
    invalid[first_sparse_count..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked("sparse morph count exceeds vertex count"))
    ));

    invalid.clone_from(&bytes);
    invalid[second_sparse_index..][..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidMorphIndex {
                target: 0,
                attribute: "tangent",
                vertex: 0,
            }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[first_sparse_value..][..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::NonFiniteMorphDelta {
                target: 0,
                attribute: "tangent",
                vertex: 0,
            }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[first_weight..][..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::NonFiniteMorphWeight { target: 0 }
        ))
    ));
}

#[test]
fn nskl_round_trips_in_palette_order_and_rejects_bad_joint_rows() {
    const FIRST_PARENT: usize = 10;
    const FIRST_NAME: usize = FIRST_PARENT + 4 + 48 + 2;
    const SECOND_PARENT: usize = FIRST_NAME + "hand".len() + 48;
    let asset = skeleton();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(SkeletonAsset::from_cooked(&bytes).unwrap(), asset);
    check_envelope(&bytes, b"NSKL", SkeletonAsset::from_cooked);

    let mut invalid = bytes.clone();
    invalid[SECOND_PARENT..][..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Skeleton(
            SkeletonAssetError::Hierarchy(HierarchyError::Cycle { .. })
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_PARENT..][..4].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Skeleton(
            SkeletonAssetError::Hierarchy(HierarchyError::ParentOutOfBounds {
                index: 0,
                parent: 2
            })
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_NAME] = 0xff;
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Utf8(_))
    ));

    let mut invalid = bytes;
    invalid[FIRST_NAME + "hand".len()..][..48].fill(0);
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Skeleton(
            SkeletonAssetError::InvalidInverseBind { index: 0 }
        ))
    ));
}

#[test]
fn nmat_round_trips_material_slots_and_alpha_modes() {
    let opaque = Material3dAsset::default();
    let blend = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        ..Material3dDescriptor::default()
    })
    .unwrap();
    let mut textured = material().descriptor().clone();
    let base_color = textured.base_color_texture.as_mut().unwrap();
    base_color.sampler.anisotropy_clamp = AnisotropyClamp::MAX;
    let textured = Material3dAsset::new(textured).unwrap();
    for asset in [opaque, textured, blend] {
        let bytes = asset.encode_cooked().unwrap();
        let decoded = Material3dAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, asset);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);
        check_envelope(&bytes, b"NMAT", Material3dAsset::from_cooked);
    }
}

#[test]
fn nmat_rejects_invalid_texture_tags_references_and_factors() {
    const FACTORS: usize = 6;
    const MASK: usize = FACTORS + 33 * 4 + 1;
    const FIRST_IMAGE: usize = MASK + 1 + 4 + 1 + 1 + 1;
    const FIRST_SAMPLER: usize = FIRST_IMAGE + 32 + 1;
    let bytes = material().encode_cooked().unwrap();
    for (offset, tag) in [
        (MASK, 3),
        (FIRST_IMAGE - 1, 2),
        (FIRST_SAMPLER - 1, 2),
        (FIRST_SAMPLER, 2),
        (FIRST_SAMPLER + 3, 3),
        (FIRST_SAMPLER + 5, 0),
        (FIRST_SAMPLER + 5, 17),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset] = tag;
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(InvalidCooked(_))
        ));
    }

    let mut invalid = bytes.clone();
    invalid[FIRST_IMAGE..][..16].fill(0);
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Product(_))
    ));

    invalid.clone_from(&bytes);
    invalid[FACTORS + 5 * 4..][..4].copy_from_slice(&1.5f32.to_le_bytes());
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Material(
            Material3dAssetError::InvalidFactor("roughness")
        ))
    ));
}

#[test]
fn nmdl_round_trips_the_model_hierarchy_and_checks_nested_records() {
    const FIRST_NODE_UUID: usize = 10;
    const FIRST_PARENT: usize = FIRST_NODE_UUID + 16;
    const FIRST_SKELETON: usize = FIRST_PARENT + 4 + 48 + 2 + "body".len();
    const FIRST_JOINT: usize = FIRST_SKELETON + 1 + 32 + 4;
    const FIRST_PRIMITIVE_COUNT: usize = FIRST_JOINT + 2 * 4;
    const FIRST_MESH: usize = FIRST_PRIMITIVE_COUNT + 4;
    let asset = model();
    let bytes = asset.encode_cooked().unwrap();
    let decoded = ModelAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.animation_clips(), &[product(10, 6), product(10, 5)]);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    check_envelope(&bytes, b"NMDL", ModelAsset::from_cooked);

    let mut invalid = bytes.clone();
    invalid[6..10].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::TooManyRows)
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_NODE_UUID..][..16].fill(0);
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(InvalidCooked("nil model node UUID"))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_JOINT..][..4].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidJointNodes { index: 0 }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_PARENT..][..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(ModelAssetError::Hierarchy(
            HierarchyError::Cycle { index: 0 }
        )))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_PRIMITIVE_COUNT..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(InvalidCooked("record count exceeds remaining bytes"))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_MESH..][..16].fill(0);
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Product(_))
    ));

    invalid.clone_from(&bytes);
    let last_clip = invalid.len() - 32;
    invalid[last_clip..].copy_from_slice(&product(10, 6).to_bytes());
    assert!(
        matches!(ModelAsset::from_cooked(&invalid), Err(CookedModelAssetError::Model(ModelAssetError::DuplicateAnimationClip(reference))) if reference == product(10, 6))
    );

    let mut invalid = bytes;
    invalid[FIRST_PARENT + 4..][..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::NonFiniteTransform { index: 0 }
        ))
    ));
}

#[test]
fn nmdl_rejects_sheared_wire_transforms_and_preserves_signed_and_zero_scales() {
    const FIRST_TRANSFORM: usize = 10 + 16 + 4;
    let original = model();
    let mut nodes = original.nodes().to_vec();
    for scale in [Vec3::new(-1.0, 1.0, 1.0), Vec3::new(0.0, 1.0, 1.0)] {
        nodes[0].local_transform = Affine3A::from_scale(scale);
        let model = ModelAsset::new(nodes.clone()).unwrap();
        let decoded = ModelAsset::from_cooked(&model.encode_cooked().unwrap()).unwrap();
        assert_eq!(decoded, model);
    }

    let mut bytes = original.encode_cooked().unwrap();
    bytes[FIRST_TRANSFORM..][..4].copy_from_slice(&1.0f32.to_le_bytes());
    bytes[FIRST_TRANSFORM + 3 * 4..][..4].copy_from_slice(&1.0f32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&bytes),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidLocalTransform { index: 0 }
        ))
    ));
}

#[test]
fn nmdl_round_trips_node_attachments_and_weight_overrides() {
    let original = model();
    let mut nodes = original.nodes().to_vec();
    nodes[0].morph_weights = Some(vec![-0.75, 2.0]);
    nodes[0].camera = Some(perspective_camera());
    nodes[0].light = Some(spot_light());
    nodes[1].camera = Some(ModelCamera {
        name: None,
        local_axes: ModelLocalAxes {
            forward: -local_axes().forward,
            ..local_axes()
        },
        projection: ModelCameraProjection::Orthographic {
            half_width: 9.0,
            half_height: 3.0,
            near: 0.0,
            far: 100.0,
        },
    });
    nodes[1].light = Some(ModelLight {
        name: Some(String::new()),
        kind: ModelLightKind::Directional,
        ..spot_light()
    });
    let mut finite_camera_node = nodes[1].clone();
    finite_camera_node.id = "0193a100-1111-7000-8000-000000000003".parse().unwrap();
    finite_camera_node.camera = Some(ModelCamera {
        projection: ModelCameraProjection::Perspective {
            vertical_fov: 1.1,
            aspect_ratio: Some(16.0 / 9.0),
            near: 0.5,
            far: Some(400.0),
        },
        ..perspective_camera()
    });
    finite_camera_node.light = Some(ModelLight {
        kind: ModelLightKind::Point { range: None },
        ..spot_light()
    });
    nodes.push(finite_camera_node);
    let asset = ModelAsset::with_animations(nodes, original.animation_clips().to_vec()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    let decoded = ModelAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    assert!(decoded.dependencies().eq(original.dependencies()));
    check_envelope(&bytes, b"NMDL", ModelAsset::from_cooked);
}

#[test]
fn nmdl_rejects_corrupt_attachment_tags_and_values() {
    const WEIGHT_PRESENCE: usize = 10 + 16 + 4 + 48 + 2 + 1 + 4 + 32 + 1;
    const FIRST_WEIGHT: usize = WEIGHT_PRESENCE + 1 + 4;
    const CAMERA_PRESENCE: usize = FIRST_WEIGHT + 4;
    const CAMERA_AXES: usize = CAMERA_PRESENCE + 1 + 1;
    const CAMERA_TAG: usize = CAMERA_AXES + 9 * 4;
    const LIGHT_PRESENCE: usize = CAMERA_TAG + 1 + 2 * 4 + 2;
    const LIGHT_AXES: usize = LIGHT_PRESENCE + 1 + 1;
    const LIGHT_INTENSITY: usize = LIGHT_AXES + 9 * 4 + 3 * 4;
    const LIGHT_TAG: usize = LIGHT_INTENSITY + 4;

    let original = model();
    let mut node = original.nodes()[0].clone();
    node.parent = None;
    node.name.clear();
    node.skin = None;
    node.primitives = vec![ModelPrimitive {
        mesh: product(10, 1),
        material: None,
    }];
    node.morph_weights = Some(vec![0.5]);
    node.camera = Some(ModelCamera {
        name: None,
        ..perspective_camera()
    });
    node.light = Some(spot_light());
    let bytes = ModelAsset::new(vec![node])
        .unwrap()
        .encode_cooked()
        .unwrap();
    for (offset, error) in [
        (WEIGHT_PRESENCE, "invalid boolean or presence tag"),
        (CAMERA_PRESENCE + 1, "invalid boolean or presence tag"),
        (CAMERA_TAG, "unknown model camera projection"),
        (LIGHT_TAG, "unknown model light kind"),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset] = 0xff;
        assert!(matches!(
            ModelAsset::from_cooked(&invalid),
            Err(InvalidCooked(message)) if message == error
        ));
    }

    let mut invalid = bytes.clone();
    invalid[WEIGHT_PRESENCE + 1..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::TooManyRows)
    ));

    invalid.clone_from(&bytes);
    invalid[WEIGHT_PRESENCE + 1..][..4].fill(0);
    invalid.drain(FIRST_WEIGHT..CAMERA_PRESENCE);
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(InvalidCooked("empty model morph weight override"))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_WEIGHT..][..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidMorphWeights { index: 0 }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[CAMERA_AXES..][..4].copy_from_slice(&2.0f32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidCameraAxes { index: 0 }
        ))
    ));

    let axes = attachment_axes_at_raw_dot_limit();
    let axes_bytes: Vec<_> = [axes.right, axes.up, axes.forward]
        .into_iter()
        .flat_map(|axis| axis.to_array())
        .flat_map(f32::to_le_bytes)
        .collect();
    for offset in [CAMERA_AXES, LIGHT_AXES] {
        invalid.clone_from(&bytes);
        invalid[offset..][..axes_bytes.len()].copy_from_slice(&axes_bytes);
        let error = ModelAsset::from_cooked(&invalid).unwrap_err();
        assert!(matches!(
            (offset, error),
            (
                CAMERA_AXES,
                CookedModelAssetError::Model(ModelAssetError::InvalidCameraAxes { index: 0 })
            ) | (
                LIGHT_AXES,
                CookedModelAssetError::Model(ModelAssetError::InvalidLightAxes { index: 0 })
            )
        ));
    }

    invalid.clone_from(&bytes);
    invalid[CAMERA_TAG + 1..][..4].fill(0);
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidCameraProjection { index: 0 }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[LIGHT_INTENSITY..][..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidLightEmission { index: 0 }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[LIGHT_TAG + 1..][..4].copy_from_slice(&0.75f32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidLightKind { index: 0 }
        ))
    ));
}
