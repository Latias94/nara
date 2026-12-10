use std::collections::{BTreeMap, BTreeSet};

use nara_asset::model::{
    Indices, MeshAsset, MeshAttributes, MeshMorphTarget, MeshTopology, MorphDelta3d, SubMeshRange,
    VertexSkin,
};
use nara_core::{Vec2, Vec3, Vec4};

use super::{
    AutoLodSpec, ConvexHull3d, ConvexHullSetAsset, VhacdSettings, average_cache_miss_ratio,
    decode_convex_hulls, optimize_mesh_vertex_cache, simplify_mesh_qem, vhacd_decompose_mesh,
};

#[test]
fn cache_reordering_reduces_misses_and_preserves_triangle_ordering_and_streams() {
    let side = 16;
    let (mut positions, faces) = grid(side, |_, _| 0.0);
    // Leave an unused vertex in the authored streams to exercise fetch compaction.
    positions.push(Vec3::splat(90.0));
    let middle = faces.len() / 2;
    let shuffled = |start| (0..middle).map(move |face| start + (face * 73) % middle);
    let indices: Vec<_> = shuffled(0)
        .chain(shuffled(middle))
        .flat_map(|face| faces[face].map(|index| index as u16))
        .collect();
    let attributes = streams(&positions, side);
    let dense: Vec<_> = positions.iter().map(|p| Vec3::Z * p.x).collect();
    let sparse_values = vec![Vec3::X, Vec3::Y, Vec3::Z];
    let mesh = MeshAsset::from_streams(
        positions,
        Indices::U16(indices),
        attributes,
        MeshTopology::TriangleList,
        vec![
            SubMeshRange {
                first_index: 3,
                index_count: (middle * 3 - 3) as u32,
            },
            SubMeshRange {
                first_index: (middle * 3) as u32,
                index_count: (middle * 3) as u32,
            },
        ],
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(dense.clone())),
            normals: Some(MorphDelta3d::Sparse {
                indices: vec![0, 5, (side + 1).pow(2) as u32],
                values: sparse_values,
            }),
            tangents: Some(MorphDelta3d::Dense(dense.clone())),
        }],
        vec![0.5],
    )
    .unwrap();
    let optimized = optimize_mesh_vertex_cache(&mesh).unwrap();
    assert_eq!(optimized, optimize_mesh_vertex_cache(&mesh).unwrap());
    assert_eq!(optimized.submeshes(), mesh.submeshes());
    assert_eq!(optimized.default_morph_weights(), &[0.5]);
    assert!(matches!(optimized.indices(), Indices::U16(_)));
    assert_eq!(optimized.positions().len(), mesh.positions().len() - 1);
    let original: Vec<_> = mesh.indices().iter().collect();
    let reordered: Vec<_> = optimized.indices().iter().collect();
    let before = average_cache_miss_ratio(&original, 32);
    let after = average_cache_miss_ratio(&reordered, 32);
    assert!(after < 0.6 * before, "ACMR {before} -> {after}");
    assert_eq!(average_cache_miss_ratio(&[0, 1, 2], 0), 3.0);
    let id = |p: Vec3| (p.y as u32 * (side as u32 + 1)) + p.x as u32;
    let restored: Vec<_> = reordered
        .iter()
        .map(|&i| id(optimized.positions()[i as usize]))
        .collect();
    for (start, end) in [(0, 3), (3, middle * 3), (middle * 3, original.len())] {
        let sorted = |values: &[u32]| {
            let mut faces = values[start..end].as_chunks::<3>().0.to_vec();
            faces.sort_unstable();
            faces
        };
        assert_eq!(sorted(&original), sorted(&restored));
    }
    assert_eq!(
        optimized.attributes(),
        &streams(optimized.positions(), side)
    );
    let morph = &optimized.morph_targets()[0];
    let expected: Vec<_> = optimized
        .positions()
        .iter()
        .map(|&p| dense[id(p) as usize])
        .collect();
    assert_eq!(morph.positions, Some(MorphDelta3d::Dense(expected.clone())));
    assert_eq!(morph.tangents, Some(MorphDelta3d::Dense(expected)));
    let Some(MorphDelta3d::Sparse { indices, values }) = &morph.normals else {
        panic!("expected sparse deltas")
    };
    let sparse: BTreeMap<_, _> = indices
        .iter()
        .zip(values)
        .map(|(&i, &value)| (id(optimized.positions()[i as usize]), value))
        .collect();
    assert_eq!(sparse, BTreeMap::from([(0, Vec3::X), (5, Vec3::Y)]));
    let mut first_use = BTreeSet::new();
    for i in reordered {
        if first_use.insert(i) {
            assert_eq!(i as usize + 1, first_use.len());
        }
    }
}

#[test]
fn qem_lods_keep_the_terrain_boundary_and_bound_surface_error() {
    let side = 24;
    let height = |x: f32, y: f32| 0.3 * (x * 0.34).sin() * (y * 0.27).cos();
    let (positions, faces) = grid(side, height);
    let mesh = MeshAsset::new(
        positions.clone(),
        faces.into_iter().flatten().collect::<Vec<_>>(),
        streams(&positions, side),
    )
    .unwrap();
    let original_boundary = boundary(&mesh);
    assert_eq!(original_boundary.len(), 4 * side);
    for ratio in [0.5, 0.25] {
        let spec = AutoLodSpec {
            target_triangle_ratio: ratio,
            max_quadric_error: 0.03,
        };
        let lod = simplify_mesh_qem(&mesh, spec).unwrap();
        assert_eq!(lod, simplify_mesh_qem(&mesh, spec).unwrap());
        assert_eq!(
            lod.indices().len(),
            (mesh.indices().len() as f32 * ratio) as usize
        );
        assert_eq!(boundary(&lod), original_boundary);
        let attrs = lod.attributes();
        for (i, &position) in lod.positions().iter().enumerate() {
            let normal = attrs.normals.as_ref().unwrap()[i];
            let tangent = attrs.tangents.as_ref().unwrap()[i].truncate();
            let uv = attrs.tex_coords_0.as_ref().unwrap()[i];
            let uv1 = attrs.tex_coords_1.as_ref().unwrap()[i];
            let color = attrs.colors.as_ref().unwrap()[i];
            let skin = attrs.skin.as_ref().unwrap()[i];
            assert!((position.z - height(position.x, position.y)).abs() < 0.035);
            assert!(
                normal.is_normalized()
                    && tangent.is_normalized()
                    && normal.dot(tangent).abs() < 1e-5
            );
            assert!(uv.cmpge(Vec2::ZERO).all() && uv.cmple(Vec2::ONE).all());
            assert!(uv1.abs_diff_eq(Vec2::ONE - uv, 2e-6));
            assert!(color.truncate().abs_diff_eq(uv.extend(0.5), 1e-6));
            assert!((skin.weights.iter().sum::<f32>() - 1.0).abs() < 1e-6);
        }
        let original: Vec<_> = triangles(&mesh).collect();
        let simplified: Vec<_> = triangles(&lod).collect();
        // Vertical distances between the two triangulated heightfields bound the sampled
        // Hausdorff distance. Sample both directions, including triangle interiors.
        for (from, to) in [(&original, &simplified), (&simplified, &original)] {
            for &[a, b, c] in from {
                assert!(
                    (b - a).cross(c - a).z > 0.0,
                    "flipped or degenerate triangle"
                );
                for sample in [a, b, c, (a + b + c) / 3.0] {
                    let error = to
                        .iter()
                        .filter_map(|face| projected_error(*face, sample))
                        .reduce(f32::min)
                        .unwrap();
                    assert!(error < 0.045, "LOD ratio {ratio} sampled error {error}");
                }
            }
        }
    }
    let constrained = simplify_mesh_qem(
        &mesh,
        AutoLodSpec {
            target_triangle_ratio: 0.25,
            max_quadric_error: 0.0,
        },
    )
    .unwrap();
    assert!(constrained.indices().len() > mesh.indices().len() / 2);
}

#[test]
fn vhacd_splits_a_welded_concave_solid_and_bounds_cooked_hulls() {
    let cells = [[0, 0, 0], [1, 0, 0], [2, 0, 0], [0, 1, 0], [0, 2, 0]];
    let mesh = voxel_fixture(&cells);
    let settings = VhacdSettings {
        resolution: 48,
        concavity: 0.015,
        max_convex_hulls: 8,
        max_vertices_per_hull: 8,
    };
    let single = vhacd_decompose_mesh(
        &mesh,
        VhacdSettings {
            max_convex_hulls: 1,
            max_vertices_per_hull: 64,
            ..settings
        },
    )
    .unwrap();
    let pieces = vhacd_decompose_mesh(&mesh, settings).unwrap();
    assert_eq!(single.len(), 1);
    assert!((2..=8).contains(&pieces.len()));
    let occupied = cells.len() as f32;
    let volume: f32 = pieces.iter().map(|piece| piece.volume).sum();
    assert!(volume >= occupied);
    assert!(
        volume - occupied < (single[0].volume - occupied) * 0.25,
        "single volume {}, decomposed {volume}",
        single[0].volume
    );
    assert_eq!(pieces, vhacd_decompose_mesh(&mesh, settings).unwrap());
    for hull in &pieces {
        assert!(hull.is_convex());
        assert!(hull.vertices.len() <= settings.max_vertices_per_hull);
        assert!(
            hull.vertices
                .iter()
                .all(|p| p.cmpge(hull.bounds.min()).all() && p.cmple(hull.bounds.max()).all())
        );
    }
    for &point in mesh.positions() {
        assert!(
            pieces.iter().any(|piece| contains(piece, point)),
            "uncovered vertex {point}"
        );
    }
    let cooked = ConvexHullSetAsset::new(pieces.clone())
        .unwrap()
        .encode_cooked();
    assert_eq!(decode_convex_hulls(&cooked).unwrap(), pieces);
    assert!(decode_convex_hulls(&cooked[..cooked.len() - 1]).is_err());
    let mut invalid = cooked;
    *invalid.last_mut().unwrap() = 64;
    assert!(decode_convex_hulls(&invalid).is_err());
    let convex = vhacd_decompose_mesh(&voxel_fixture(&[[0, 0, 0]]), settings).unwrap();
    assert_eq!(convex.len(), 1);
    assert!((convex[0].volume - 1.0).abs() < 1e-5);
}

#[test]
fn vhacd_bounds_an_open_surface_with_the_minimum_vertex_budget() {
    let positions = vec![
        Vec3::ZERO,
        Vec3::new(2.0, 0.0, 0.0),
        Vec3::new(0.6, 1.8, 0.0),
    ];
    let mesh = MeshAsset::new(
        positions.clone(),
        vec![0u32, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let hulls = vhacd_decompose_mesh(
        &mesh,
        VhacdSettings {
            max_convex_hulls: 1,
            max_vertices_per_hull: 8,
            ..Default::default()
        },
    )
    .unwrap();
    let [hull] = hulls.as_slice() else {
        panic!("expected one hull")
    };
    assert!(hull.is_convex() && hull.vertices.len() <= 8 && hull.volume > 0.0);
    assert!(positions.into_iter().all(|point| contains(hull, point)));
}

fn grid(side: usize, height: impl Fn(f32, f32) -> f32) -> (Vec<Vec3>, Vec<[u32; 3]>) {
    let positions = (0..=side)
        .flat_map(|y| (0..=side).map(move |x| (x as f32, y as f32)))
        .map(|(x, y)| Vec3::new(x, y, height(x, y)))
        .collect();
    let mut faces = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let a = (y * (side + 1) + x) as u32;
            let b = a + 1;
            let c = a + side as u32 + 1;
            let d = c + 1;
            faces.extend([[a, b, d], [a, d, c]]);
        }
    }
    (positions, faces)
}

fn streams(positions: &[Vec3], side: usize) -> MeshAttributes {
    let uv: Vec<_> = positions
        .iter()
        .map(|point| point.truncate() / side as f32)
        .collect();
    MeshAttributes {
        normals: Some(
            positions
                .iter()
                .map(|p| Vec3::new(0.0, p.z, 1.0).normalize())
                .collect(),
        ),
        tangents: Some(vec![Vec4::new(1.0, 0.0, 0.0, -1.0); positions.len()]),
        tex_coords_0: Some(uv.clone()),
        tex_coords_1: Some(uv.iter().map(|&value| Vec2::ONE - value).collect()),
        colors: Some(
            uv.iter()
                .map(|v| v.clamp(Vec2::ZERO, Vec2::ONE).extend(0.5).extend(1.0))
                .collect(),
        ),
        skin: Some(
            positions
                .iter()
                .map(|p| {
                    let weight = (p.x / side as f32).clamp(0.0, 1.0);
                    VertexSkin {
                        joints: [0, 1, 0, 0],
                        weights: [weight, 1.0 - weight, 0.0, 0.0],
                    }
                })
                .collect(),
        ),
    }
}

fn boundary(mesh: &MeshAsset) -> BTreeSet<[[u32; 3]; 2]> {
    let mut edges = BTreeMap::new();
    let indices: Vec<_> = mesh.indices().iter().collect();
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        for (start, end) in [(a, b), (b, c), (c, a)] {
            let (count, winding) = edges
                .entry((start.min(end), start.max(end)))
                .or_insert((0, 0));
            *count += 1;
            *winding += if start < end { 1 } else { -1 };
        }
    }
    edges
        .into_iter()
        .filter_map(|((a, b), (count, winding))| {
            if count == 2 {
                assert_eq!(winding, 0);
                return None;
            }
            assert_eq!(count, 1);
            let mut edge =
                [a, b].map(|i| mesh.positions()[i as usize].to_array().map(f32::to_bits));
            edge.sort_unstable();
            Some(edge)
        })
        .collect()
}

fn triangles(mesh: &MeshAsset) -> impl Iterator<Item = [Vec3; 3]> + '_ {
    let mut indices = mesh.indices().iter();
    std::iter::from_fn(move || {
        Some(
            [indices.next()?, indices.next()?, indices.next()?]
                .map(|i| mesh.positions()[i as usize]),
        )
    })
}

fn projected_error([a, b, c]: [Vec3; 3], sample: Vec3) -> Option<f32> {
    let [ab, ac, ap] = [b - a, c - a, sample - a].map(Vec3::truncate);
    let area = ab.perp_dot(ac);
    let v = ap.perp_dot(ac) / area;
    let w = ab.perp_dot(ap) / area;
    (v >= -1e-5 && w >= -1e-5 && v + w <= 1.000_01)
        .then_some((a.z + (b.z - a.z) * v + (c.z - a.z) * w - sample.z).abs())
}

fn voxel_fixture(cells: &[[i32; 3]]) -> MeshAsset {
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    for &cell in cells {
        for axis in 0..3 {
            for sign in [-1, 1] {
                let mut neighbor = cell;
                neighbor[axis] += sign;
                if cells.contains(&neighbor) {
                    continue;
                }
                let mut a = Vec3::from_array(cell.map(|coord| coord as f32));
                a[axis] += f32::from(sign > 0);
                let (mut u, mut v) = (Vec3::ZERO, Vec3::ZERO);
                u[(axis + 1) % 3] = 1.0;
                v[(axis + 2) % 3] = 1.0;
                if sign < 0 {
                    std::mem::swap(&mut u, &mut v);
                }
                let first = positions.len() as u32;
                positions.extend([a, a + u, a + u + v, a + v]);
                indices.extend([first, first + 1, first + 2, first, first + 2, first + 3]);
            }
        }
    }
    MeshAsset::new(positions, indices, MeshAttributes::default()).unwrap()
}

fn contains(hull: &ConvexHull3d, point: Vec3) -> bool {
    hull.indices.as_chunks::<3>().0.iter().all(|face| {
        let [a, b, c] = face.map(|i| hull.vertices[i as usize]);
        (b - a).cross(c - a).normalize().dot(point - a) <= 1e-5
    })
}
