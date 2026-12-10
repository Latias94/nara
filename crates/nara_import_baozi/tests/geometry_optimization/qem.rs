use nara_asset::model::{
    Indices, MeshAsset, MeshAttributes, MeshMorphTarget, MorphDelta3d, VertexSkin,
};
use nara_core::{Vec2, Vec3};
use nara_import_baozi::optimize::{
    AutoLodSpec, optimize_mesh_vertex_cache_with_reorder, simplify_mesh_qem,
};

// A planar patch with four locked boundary vertices and exactly one collapsible edge, 0–1.
const PATCH_POSITIONS: [Vec3; 6] = [
    Vec3::new(-0.5, 0.0, 0.0),
    Vec3::new(0.5, 0.0, 0.0),
    Vec3::new(-2.0, -1.0, 0.0),
    Vec3::new(2.0, -1.0, 0.0),
    Vec3::new(2.0, 1.0, 0.0),
    Vec3::new(-2.0, 1.0, 0.0),
];
const PATCH_INDICES: [u32; 18] = [2, 3, 0, 3, 1, 0, 3, 4, 1, 4, 5, 1, 5, 0, 1, 5, 2, 0];

#[test]
fn sparse_morphs_stay_sparse_and_interpolate_only_the_merged_entries() {
    let positions = PATCH_POSITIONS.map(|point| point * 1e20);
    let attributes = MeshAttributes {
        normals: Some(vec![Vec3::Z; positions.len()]),
        tangents: Some(vec![Vec3::X.extend(1.0); positions.len()]),
        ..Default::default()
    };
    let targets = vec![
        MeshMorphTarget {
            positions: Some(sparse(&[1, 4], &[Vec3::Z * 2.0, Vec3::X])),
            normals: Some(sparse(&[0, 1], &[Vec3::Y, Vec3::NEG_Y])),
            tangents: Some(sparse(&[0], &[Vec3::Y])),
        };
        128
    ];
    let source = MeshAsset::new(positions.to_vec(), PATCH_INDICES.to_vec(), attributes)
        .unwrap()
        .with_morph_targets(targets, vec![0.25; 128])
        .unwrap();
    let lod = simplify_mesh_qem(&source, AutoLodSpec::default()).unwrap();
    assert_eq!(lod.indices().len(), 12);
    let merged = lod
        .positions()
        .iter()
        .position(|point| *point == Vec3::ZERO)
        .unwrap() as u32;
    let untouched = lod
        .positions()
        .iter()
        .position(|point| *point == positions[4])
        .unwrap() as u32;
    let mut entries = [(merged, Vec3::Z), (untouched, Vec3::X)];
    entries.sort_by_key(|&(index, _)| index);
    for target in lod.morph_targets() {
        assert_eq!(
            target.positions,
            Some(sparse(
                &entries.map(|entry| entry.0),
                &entries.map(|entry| entry.1)
            ))
        );
        assert_eq!(target.normals, Some(sparse(&[], &[])));
        assert_eq!(target.tangents, Some(sparse(&[merged], &[Vec3::Y * 0.5])));
    }
    assert_eq!(lod.default_morph_weights(), &[0.25; 128]);
    let cooked = lod.encode_cooked().unwrap();
    assert_eq!(MeshAsset::from_cooked(&cooked).unwrap(), lod);
}

#[test]
fn qem_welds_identical_corners_and_retains_corner_morph_seams() {
    let positions = vec![
        Vec3::ZERO,
        Vec3::ZERO,
        Vec3::X,
        Vec3::Y,
        Vec3::X * 2.0,
        Vec3::X,
    ];
    let indices = vec![0, 2, 3, 1, 3, 5, 0, 1, 2, 0, 2, 4];
    let source = MeshAsset::new(positions, indices, MeshAttributes::default())
        .unwrap()
        .with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(sparse(&[5], &[Vec3::Z])),
                ..Default::default()
            }],
            vec![0.0],
        )
        .unwrap();
    let lod = simplify_mesh_qem(
        &source,
        AutoLodSpec {
            target_triangle_ratio: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(lod.positions(), &[Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X]);
    assert_eq!(lod.indices(), &Indices::U16(vec![0, 1, 2, 0, 2, 3]));
    assert_eq!(
        lod.morph_targets()[0].positions,
        Some(sparse(&[3], &[Vec3::Z]))
    );
}

#[test]
fn qem_protects_a_second_vertex_fan_and_same_direction_half_edges() {
    let make =
        |positions, indices| MeshAsset::new(positions, indices, MeshAttributes::default()).unwrap();
    let clean = make(PATCH_POSITIONS.to_vec(), PATCH_INDICES.to_vec());
    assert_eq!(
        simplify_mesh_qem(&clean, AutoLodSpec::default())
            .unwrap()
            .indices()
            .len(),
        12
    );

    let mut positions = PATCH_POSITIONS.to_vec();
    positions.extend([Vec3::Z, Vec3::Z + Vec3::X, Vec3::Z + Vec3::Y]);
    let mut indices = PATCH_INDICES.to_vec();
    indices.extend([0, 6, 7, 0, 8, 6, 0, 7, 8, 6, 8, 7]);
    let bow_tie = make(positions, indices);
    let mut indices = PATCH_INDICES.to_vec();
    indices.swap(4, 5);
    let bad_winding = make(PATCH_POSITIONS.to_vec(), indices);
    for mesh in [bow_tie, bad_winding] {
        let lod = simplify_mesh_qem(&mesh, AutoLodSpec::default()).unwrap();
        assert_eq!(lod.indices().len(), mesh.indices().len());
        assert!(lod.positions().contains(&PATCH_POSITIONS[0]));
    }
}

#[test]
fn qem_rejects_collapse_that_flips_uv0_or_uv1() {
    let mut uv: Vec<_> = PATCH_POSITIONS.map(Vec3::truncate).to_vec();
    // Merging 0 and 1 moves triangle [5, 2, 0] across its UV edge at x = -2.
    uv[1] = Vec2::new(-8.0, 0.0);
    for (tex_coords_0, tex_coords_1) in [(Some(uv.clone()), None), (None, Some(uv))] {
        let source = MeshAsset::new(
            PATCH_POSITIONS.to_vec(),
            PATCH_INDICES.to_vec(),
            MeshAttributes {
                tex_coords_0,
                tex_coords_1,
                ..Default::default()
            },
        )
        .unwrap();
        let lod = simplify_mesh_qem(&source, AutoLodSpec::default()).unwrap();
        assert_eq!(lod.indices().len(), PATCH_INDICES.len());
    }
}

#[test]
fn qem_reprojects_fallback_tangents_and_rejects_skin_weight_loss() {
    let mut normals = vec![Vec3::Z; PATCH_POSITIONS.len()];
    normals[1] = Vec3::X;
    let mut tangents = vec![Vec3::X.extend(1.0); PATCH_POSITIONS.len()];
    tangents[1] = Vec3::Z.extend(-1.0);
    let mut attributes = MeshAttributes {
        normals: Some(normals),
        tangents: Some(tangents),
        ..Default::default()
    };
    let make = |attributes| {
        MeshAsset::new(PATCH_POSITIONS.to_vec(), PATCH_INDICES.to_vec(), attributes).unwrap()
    };
    let lod = simplify_mesh_qem(&make(attributes.clone()), AutoLodSpec::default()).unwrap();
    let merged = lod
        .positions()
        .iter()
        .position(|point| *point == Vec3::ZERO)
        .unwrap();
    let normal = lod.attributes().normals.as_ref().unwrap()[merged];
    let tangent = lod.attributes().tangents.as_ref().unwrap()[merged];
    assert!(tangent.truncate().is_normalized() && normal.dot(tangent.truncate()).abs() < 1e-5);
    assert!(tangent.w.abs() == 1.0);

    let mut skin = vec![
        VertexSkin {
            joints: [0, 1, 2, 3],
            weights: [0.25; 4]
        };
        PATCH_POSITIONS.len()
    ];
    skin[1].joints = [4, 5, 6, 7];
    attributes.skin = Some(skin);
    let lod = simplify_mesh_qem(&make(attributes), AutoLodSpec::default()).unwrap();
    assert_eq!(lod.indices().len(), PATCH_INDICES.len());
}

#[test]
fn compacted_maximum_index_chooses_the_smallest_lossless_width() {
    let fits = u32::from(u16::MAX) + 1;
    for vertex_count in [fits, fits + 1] {
        let positions = (0..vertex_count).map(|i| Vec3::X * i as f32).collect();
        let mut indices: Vec<_> = (0..vertex_count).collect();
        indices.resize(indices.len().next_multiple_of(3), 0);
        let mesh = MeshAsset::new(positions, indices, MeshAttributes::default()).unwrap();
        let compacted = optimize_mesh_vertex_cache_with_reorder(&mesh, false).unwrap();
        assert_eq!(
            matches!(compacted.indices(), Indices::U16(_)),
            vertex_count == fits
        );
        assert!(compacted.indices().iter().eq(mesh.indices().iter()));
    }
}

fn sparse(indices: &[u32], values: &[Vec3]) -> MorphDelta3d {
    MorphDelta3d::Sparse {
        indices: indices.to_vec(),
        values: values.to_vec(),
    }
}
