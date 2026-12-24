use super::*;

#[test]
fn cloud_and_godray_dispatch_on_history_reset_and_targets_busy() {
    use VolumeMode::*;
    let full = Extent2d {
        width: 400,
        height: 225,
    };
    let compact = Extent2d {
        width: 200,
        height: 113,
    };
    for (sparse, active, valid, mode, grids) in [
        (true, true, true, SparseResolve, (compact, full)),
        (true, true, false, Refresh, (full, full)),
        (true, false, false, SingleFrame, (compact, compact)),
        (false, true, true, DenseResolve, (full, full)),
        (false, false, false, SingleFrame, (full, full)),
    ] {
        assert_eq!(VolumeMode::select(sparse, active, valid), mode);
        assert_eq!(mode.grids(full, sparse), grids);
    }
}
