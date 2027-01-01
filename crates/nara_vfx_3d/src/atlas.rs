pub(crate) fn atlas_rate(grid: [u32; 2], lifetime: f32) -> f32 {
    if !lifetime.is_finite() || lifetime <= 0. {
        return 0.;
    }
    ((u64::from(grid[0]) * u64::from(grid[1])) as f32 / lifetime).min(f32::MAX)
}

#[test]
fn atlas_rate_handles_large_grids_and_invalid_lifetimes() {
    assert_eq!(atlas_rate([65536; 2], 2.), 2147483648.);
    assert_eq!(atlas_rate([2; 2], 0.), 0.);
}
