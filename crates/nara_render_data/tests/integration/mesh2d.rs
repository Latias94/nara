use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use nara_core::Vec2;
use nara_render_data::SkinWeight2d;
use nara_render_data::mesh2d::{MAX_MESH2D_VERTICES, Mesh2dAsset, Mesh2dError};

const WHITE: [f32; 4] = [1.0; 4];

thread_local! {
    pub(super) static FAIL_NEXT_RESERVATION: Cell<bool> = const { Cell::new(false) };
    pub(super) static DECODE_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: A thread may opt into a single null allocation result. All other
// requests, including all deallocations, are forwarded unchanged to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if FAIL_NEXT_RESERVATION
            .try_with(|fail| fail.replace(false))
            .unwrap_or(false)
        {
            return std::ptr::null_mut();
        }
        let _ = DECODE_ALLOCATIONS.try_with(|allocations| {
            if let Some(count) = allocations.get() {
                allocations.set(Some(count.saturating_add(1)));
            }
        });
        // SAFETY: The caller supplies a valid layout for this allocation.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The pointer and layout came from the allocator above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn cooked_geometry_round_trips_and_rejects_invalid_values() {
    let mesh = Mesh2dAsset::try_rect(Vec2::new(4.0, 2.0), WHITE).unwrap();
    assert_eq!(mesh.bounds_min(), Vec2::new(-2.0, -1.0));
    assert_eq!(mesh.bounds_max(), Vec2::new(2.0, 1.0));
    let cooked = mesh.encode_cooked().unwrap();
    assert_eq!(&cooked[..16], b"NMS2\x01\0\0\0\x04\0\0\0\x06\0\0\0");
    assert_eq!(&cooked[16..20], &(-2.0f32).to_le_bytes());
    let decoded = Mesh2dAsset::from_cooked(&cooked).unwrap();
    assert_eq!(decoded, mesh);
    assert_eq!(decoded.encode_cooked().unwrap(), cooked);
    for end in 0..cooked.len() {
        assert!(Mesh2dAsset::from_cooked(&cooked[..end]).is_err());
    }
    let mut trailing = cooked.clone();
    trailing.push(0);
    assert!(matches!(
        Mesh2dAsset::from_cooked(&trailing),
        Err(Mesh2dError::InvalidCooked(_))
    ));
    for version in [0u16, 2] {
        let mut wrong_version = cooked.clone();
        wrong_version[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            Mesh2dAsset::from_cooked(&wrong_version),
            Err(Mesh2dError::UnsupportedVersion(actual)) if actual == version
        ));
    }
    for flags in [2u16, 0x8001] {
        let mut wrong_flags = cooked.clone();
        wrong_flags[6..8].copy_from_slice(&flags.to_le_bytes());
        assert!(matches!(
            Mesh2dAsset::from_cooked(&wrong_flags),
            Err(Mesh2dError::InvalidCooked("unsupported mesh flags"))
        ));
    }
    let mut wrong_count = cooked.clone();
    wrong_count[8..12].copy_from_slice(&(MAX_MESH2D_VERTICES as u32 + 1).to_le_bytes());
    assert!(matches!(
        Mesh2dAsset::from_cooked(&wrong_count),
        Err(Mesh2dError::VertexCount { .. })
    ));
    assert!(matches!(
        Mesh2dAsset::new(mesh.vertices().to_vec(), vec![0, 1]),
        Err(Mesh2dError::IndexCount { count: 2 })
    ));
}

#[test]
fn cooked_geometry_rejects_the_first_invalid_vertex_or_index_before_allocating() {
    let mesh = Mesh2dAsset::try_rect(Vec2::ONE, WHITE).unwrap();
    let cooked = mesh.encode_cooked().unwrap();
    let reject = |cooked: &[u8]| {
        let (result, count) = DECODE_ALLOCATIONS.with(|allocations| {
            allocations.set(Some(0));
            let result = Mesh2dAsset::from_cooked(cooked);
            (result, allocations.take().unwrap())
        });
        assert_eq!(count, 0, "invalid geometry allocated during preflight");
        result.unwrap_err()
    };
    for offset in [16, 24, 32, 44] {
        let mut non_finite = cooked.clone();
        non_finite[offset..offset + 4].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert!(matches!(
            reject(&non_finite),
            Mesh2dError::NonFiniteVertex { index: 0 }
        ));
    }
    let mut wrong_index = cooked;
    let first_index = 16 + 4 * 32;
    wrong_index[first_index] = 4;
    wrong_index[first_index + 4] = 5;
    assert!(matches!(
        reject(&wrong_index),
        Mesh2dError::InvalidIndex { index: 4 }
    ));
}

#[test]
fn weighted_nms2_round_trips_and_validates_before_allocating() {
    let quad = Mesh2dAsset::try_rect(Vec2::ONE, WHITE).unwrap();
    let unskinned = quad.encode_cooked().unwrap();
    let weights = vec![
        SkinWeight2d::rigid(0),
        SkinWeight2d {
            joints: [0, 4, u16::MAX, 0],
            weights: [0.25, 0.75, 0.0, 0.0],
        },
        SkinWeight2d::rigid(4),
        SkinWeight2d::rigid(2),
    ];
    let construct = |weights| {
        Mesh2dAsset::new_skinned(quad.vertices().to_vec(), quad.indices().to_vec(), weights)
    };
    let weighted = construct(weights.clone()).unwrap();
    assert_eq!(weighted.required_joint_count(), 5);
    assert_eq!(weighted.required_joints(), &[0, 2, 4]);
    let skinned = weighted.encode_cooked().unwrap();
    assert_eq!(&skinned[..8], b"NMS2\x01\0\x01\0");
    assert_eq!(&skinned[8..unskinned.len()], &unskinned[8..]);
    let decoded = Mesh2dAsset::from_cooked(&skinned).unwrap();
    assert_eq!(decoded.skin_weights(), Some(weights.as_slice()));
    assert_eq!(decoded.required_joints(), &[0, 2, 4]);
    assert_eq!(decoded.encode_cooked().unwrap(), skinned);
    assert_eq!(
        Mesh2dAsset::from_cooked(&unskinned).unwrap().skin_weights(),
        None
    );
    assert!(matches!(
        construct(weights[..3].to_vec()),
        Err(Mesh2dError::SkinWeightCount { .. })
    ));
    for invalid in [[0.0; 4], [f32::NAN, 0.0, 0.0, 0.0], [1.25, -0.25, 0.0, 0.0]] {
        let mut bad = weights.clone();
        bad[3].weights = invalid;
        assert!(matches!(
            construct(bad),
            Err(Mesh2dError::InvalidSkinWeight { vertex: 3 })
        ));
    }

    assert!(Mesh2dAsset::from_cooked(&skinned[..skinned.len() - 1]).is_err());
    let mut bad = skinned;
    bad[unskinned.len() + 8..unskinned.len() + 12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    let (error, allocations) = DECODE_ALLOCATIONS.with(|allocations| {
        allocations.set(Some(0));
        let error = Mesh2dAsset::from_cooked(&bad).unwrap_err();
        (error, allocations.take().unwrap())
    });
    assert_eq!(allocations, 0);
    assert!(matches!(
        error,
        Mesh2dError::InvalidSkinWeight { vertex: 0 }
    ));
}

#[test]
fn procedural_geometry_has_expected_topology_and_rejects_degeneracy() {
    let square = [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y];
    for points in [square, [square[0], square[3], square[2], square[1]]] {
        let mesh = Mesh2dAsset::polygon(&points, WHITE).unwrap();
        assert_eq!(mesh.indices().len(), 6);
        for &triangle in mesh.solid_triangles() {
            let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].position);
            assert_eq!((b - a).perp_dot(c - a), 1.0);
        }
    }
    let star =
        [0, 2, 4, 1, 3].map(|step| Vec2::from_angle(std::f32::consts::TAU * step as f32 / 5.0));
    assert!(Mesh2dAsset::polygon(&star, WHITE).is_err());
    assert!(Mesh2dAsset::polygon(&[Vec2::ZERO, Vec2::X, Vec2::X * 2.0], WHITE).is_err());
    assert!(Mesh2dAsset::try_rect(Vec2::new(f32::NAN, 1.0), WHITE).is_err());

    let ring = Mesh2dAsset::ring(1.0, 2.0, 8, WHITE).unwrap();
    assert_eq!(ring.vertices().len(), 16);
    assert_eq!(&ring.indices()[42..], &[14, 15, 0, 0, 15, 1]);
    assert_eq!(ring.bounds_max(), Vec2::splat(2.0));
    assert!(Mesh2dAsset::ring(0.0, 2.0, 8, WHITE).is_err());
    assert!(Mesh2dAsset::ring(1.0, 2.0, usize::MAX, WHITE).is_err());

    let ribbon = Mesh2dAsset::polyline_ribbon(&square, 0.5, true, WHITE).unwrap();
    assert_eq!(ribbon.indices().len(), 24);
    assert_eq!(ribbon.vertices()[0].position, ribbon.vertices()[8].position);
    assert_eq!(ribbon.vertices()[8].uv, Vec2::X);
    let open = Mesh2dAsset::polyline_ribbon(&square[..2], 0.5, false, WHITE).unwrap();
    assert_eq!(open.bounds_min(), Vec2::new(0.0, -0.25));
    assert_eq!(open.bounds_max(), Vec2::new(1.0, 0.25));
    for points in [
        [Vec2::ZERO, Vec2::X, Vec2::ZERO],
        [Vec2::ZERO, Vec2::ZERO, Vec2::Y],
    ] {
        assert!(Mesh2dAsset::polyline_ribbon(&points, 0.5, false, WHITE).is_err());
    }
}

#[test]
fn closed_ribbon_rejects_folded_miter_segments() {
    let points = [Vec2::ZERO, Vec2::new(2.0, 0.0), Vec2::new(0.0, 0.25)];
    assert!(matches!(
        Mesh2dAsset::polyline_ribbon(&points, 0.25, true, WHITE),
        Err(Mesh2dError::InvalidGeometry(_))
    ));
}

#[cfg(feature = "authoring")]
const SOURCE: &str = r#"Mesh2d(
    version: 1,
    vertices: [
        (position: (0.0, 0.0), uv: (0.0, 1.0), color: (1.0, 1.0, 1.0, 1.0)),
        (position: (2.0, 0.0), uv: (1.0, 1.0), color: (1.0, 1.0, 1.0, 1.0)),
        (position: (0.0, 3.0), uv: (0.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
    ],
    indices: [0, 1, 2],
)"#;

#[cfg(feature = "authoring")]
#[test]
fn importer_emits_the_canonical_mesh_product() {
    use nara_asset::{AssetMeta, ImportContext, ImporterRegistry, NpakEntryKind};
    use nara_render_data::mesh2d::register_mesh2d_importer;

    let asset = Mesh2dAsset::from_ron(SOURCE).unwrap();
    assert_eq!(asset.bounds_max(), Vec2::new(2.0, 3.0));
    assert!(matches!(
        Mesh2dAsset::from_ron(&SOURCE.replace("version: 1", "version: 2")),
        Err(Mesh2dError::UnsupportedVersion(2))
    ));
    let mut registry = ImporterRegistry::new();
    register_mesh2d_importer(&mut registry).unwrap();
    assert_eq!(
        registry.get("nara.mesh2d").unwrap().version(),
        "nara.mesh2d.nms2.v1"
    );
    let meta = AssetMeta::from_ron(
        r#"(id: "0193a100-1111-7000-8000-000000000001", importer: "nara.mesh2d", settings: ())"#,
    )
    .unwrap();
    let bundle = registry
        .import(SOURCE.as_bytes(), &ImportContext::new(&meta, "test"))
        .unwrap();
    assert_eq!(bundle.primary().kind, NpakEntryKind::Mesh2d);
    assert_eq!(bundle.primary().bytes, asset.encode_cooked().unwrap());
}

#[cfg(feature = "authoring")]
#[test]
fn weighted_mesh_source_emits_the_skinned_v1_payload() {
    let source = SOURCE.replace(
        "indices: [0, 1, 2],",
        "indices: [0, 1, 2], skin_weights: [\
        (joints: (1, 0, 0, 0), weights: (1.0, 0.0, 0.0, 0.0)),\
        (joints: (1, 0, 0, 0), weights: (0.5, 0.5, 0.0, 0.0)),\
        (joints: (0, 0, 0, 0), weights: (1.0, 0.0, 0.0, 0.0))],",
    );
    let weighted = Mesh2dAsset::from_ron(&source).unwrap();
    assert_eq!(weighted.required_joint_count(), 2);
    assert_eq!(&weighted.encode_cooked().unwrap()[..8], b"NMS2\x01\0\x01\0");
    assert!(matches!(
        Mesh2dAsset::from_ron(&source.replace("version: 1", "version: 2")),
        Err(Mesh2dError::UnsupportedVersion(2))
    ));
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_loader_reads_cooked_products() {
    use nara_asset::{
        NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource, prepare_asset, source::asset_id_path,
    };
    use nara_core::vfs::MemoryAssetSource;
    use nara_render_data::mesh2d::Mesh2dLoader;

    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let asset = Mesh2dAsset::try_rect(Vec2::ONE, WHITE).unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_id_path(id), asset.encode_cooked().unwrap())
        .unwrap();
    let source = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(id, NpakEntryKind::Mesh2d)],
    );
    assert_eq!(
        prepare_asset(&source, id, &Mesh2dLoader).unwrap().value(),
        &asset
    );
}

#[test]
fn layered_geometry_separates_coverage_from_paint_alpha() {
    use nara_core::geom2d::{self, FillStyle2d, Path2d, StrokeStyle2d};
    let mut path = Path2d::from_polygon(
        &[(0., 0.), (24., 0.), (24., 12.), (12., 10.), (0., 12.)].map(Vec2::from),
        true,
    )
    .unwrap();
    for x in [4., 16.] {
        path.move_to(Vec2::new(x, 3.)).unwrap();
        path.line_to(Vec2::new(x, 7.)).unwrap();
        path.line_to(Vec2::new(x + 4., 7.)).unwrap();
        path.line_to(Vec2::new(x + 4., 3.)).unwrap();
        path.close().unwrap();
    }
    let style = FillStyle2d {
        feather_width: 1.,
        ..Default::default()
    };
    let mut geom = geom2d::triangulate_fill(&path, &style).unwrap();
    let mesh = Mesh2dAsset::path_fill(&path, &style, [0.; 4]).unwrap();
    let area: f32 = mesh
        .solid_triangles()
        .map(|&tri| {
            let [a, b, c] = tri.map(|i| mesh.vertices()[i as usize].position);
            (b - a).perp_dot(c - a) * 0.5
        })
        .sum();
    assert_eq!(area, 232.);
    assert_eq!(
        (mesh.bounds_min(), mesh.bounds_max()),
        (geom.bounds_min, geom.bounds_max)
    );
    assert!(mesh.indices().len() > 3 * mesh.solid_triangles().count());
    geom.vertices[0].coverage = 0.5;
    let mesh = Mesh2dAsset::from_geom_mesh2d(&geom, [0.2, 0.4, 0.6, 0.8]).unwrap();
    assert_eq!(mesh.vertices()[0].color, [0.2, 0.4, 0.6, 0.4]);
    geom.vertices[0].coverage = f32::NAN;
    assert!(Mesh2dAsset::from_geom_mesh2d(&geom, WHITE).is_err());
    let mut curve = Path2d::new();
    curve.move_to(Vec2::ZERO).unwrap();
    curve
        .quad_to(Vec2::new(6., 8.), Vec2::new(12., 0.))
        .unwrap();
    let stroke = Mesh2dAsset::path_stroke(
        &curve,
        &StrokeStyle2d {
            feather_width: 1.,
            ..Default::default()
        },
        WHITE,
    )
    .unwrap();
    assert!(stroke.solid_triangles().count() > 2);
    let mut encoded = stroke.encode_cooked().unwrap();
    assert_eq!(Mesh2dAsset::from_cooked(&encoded).unwrap(), stroke);
    *encoded.last_mut().unwrap() = 2;
    assert!(Mesh2dAsset::from_cooked(&encoded).is_err());
}
