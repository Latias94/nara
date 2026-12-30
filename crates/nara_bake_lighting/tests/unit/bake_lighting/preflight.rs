use super::*;
use nara_asset::model::MeshAttributes;
use nara_core::Vec3;

fn charts(offsets: &[f32]) -> MeshAsset {
    let mut positions = Vec::new();
    let mut uv = Vec::new();
    for &x in offsets {
        positions.extend([Vec3::ZERO, Vec3::X, Vec3::Y]);
        uv.extend([Vec2::ZERO, Vec2::X, Vec2::Y].map(|v| (Vec2::new(x, 3.) + v * 2.) / 16.));
    }
    let indices = (0..positions.len() as u32).collect();
    MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            tex_coords_1: Some(uv),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn second_channel_density_padding_and_missing_channel() {
    let mesh = charts(&[3., 9.]);
    let mut source = Lightmap3dSource::default();
    let report = preflight_lightmap_uvs(&mesh, source, 16, 3);
    assert!(report.ready, "{report:?}");
    assert_eq!(report.uv_channel_used, LightmapUvSet::Uv1);
    assert_eq!(
        (report.texel_density_min, report.texel_density_max),
        (2., 2.)
    );
    assert_eq!(report.min_chart_padding_px, 3);
    source.uv_set = LightmapUvSet::Uv0;
    let missing = preflight_lightmap_uvs(&mesh, source, 16, 0);
    assert!(!missing.ready);
    assert_eq!(
        missing.rebake_reasons,
        [LightmapUvRebakeReason::MissingChannel]
    );
}

#[test]
fn overlapping_faces_report_all_pairs_once_and_exact_half_open_cells() {
    let report = preflight_lightmap_uvs(&charts(&[3.; 3]), Default::default(), 16, 0);
    assert!(!report.ready);
    assert_eq!(report.overlapping_triangles, [[0, 1], [0, 2], [1, 2]]);
    assert_eq!(report.overlap_heatmap_cells, [[3, 3], [4, 3], [3, 4]]);
    assert_eq!(report.rebake_reasons, [LightmapUvRebakeReason::Overlap]);
}

#[test]
fn cramped_charts_report_the_deficit_and_subpixel_faces_are_uncovered() {
    let mesh = charts(&[3., 6.]);
    let report = preflight_lightmap_uvs(&mesh, Default::default(), 16, 3);
    assert!(!report.ready);
    assert_eq!(report.min_chart_padding_px, 1);
    assert_eq!(
        report.rebake_reasons,
        [LightmapUvRebakeReason::InsufficientPadding {
            required_px: 3,
            deficit_px: 2,
        }]
    );
    let tiny = preflight_lightmap_uvs(&mesh, Default::default(), 1, 0);
    assert_eq!(tiny.uncovered_triangles, [0, 1]);
    assert!(!tiny.ready);
}

#[test]
fn stacked_charts_count_unique_pairs_with_bounded_examples() {
    let mesh = charts(&[3.; 10000]);
    let report = preflight_lightmap_uvs(&mesh, Default::default(), 16, 0);
    assert_eq!(report.overlap_count, 49_995_000);
    assert_eq!(report.overlapping_triangles.len(), 1024);
    assert!(report.pairs_truncated);
    assert_eq!(report.overlap_heatmap_cells.len(), 3);
    assert!(matches!(
        preflight_with_cancel(&mesh, Default::default(), 16, 0, &|| true),
        Err(crate::BakeError::Interrupted)
    ));
}

#[test]
fn full_overlap_preserves_confirmed_pair_when_scan_stops() {
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2, 0, 1, 2],
        MeshAttributes {
            tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
    )
    .unwrap();
    let report = preflight_lightmap_uvs(&mesh, Default::default(), 2048, 0);
    assert!(report.scan_incomplete && !report.pairs_truncated && !report.ready);
    assert_eq!(report.overlap_count, 1);
    assert_eq!(report.overlapping_triangles, [[0, 1]]);
    assert!(
        report
            .rebake_reasons
            .contains(&LightmapUvRebakeReason::BudgetExceeded)
    );
    assert_eq!(report.overlap_heatmap_cells.len(), 1_048_576);
    assert!(
        report
            .overlap_heatmap_cells
            .is_sorted_by_key(|&[x, y]| (y, x))
    );
}
