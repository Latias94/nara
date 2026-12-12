use nara_shader_build::{dispatch_workgroups_1d, dispatch_workgroups_2d, dispatch_workgroups_3d};

#[test]
fn computes_const_dispatch_dimensions_without_overflow() {
    const MAX: u32 = u32::MAX;
    const ONE: [u32; 3] = dispatch_workgroups_1d(MAX, [2, 1, 1]);
    const TWO: [u32; 3] = dispatch_workgroups_2d([MAX, 16], [3, 8, 1]);
    const THREE: [u32; 3] = dispatch_workgroups_3d([1, 17, MAX], [8, 8, MAX]);
    assert_eq!(ONE, [2_147_483_648, 1, 1]);
    assert_eq!(TWO, [1_431_655_765, 2, 1]);
    assert_eq!(THREE, [1, 3, 1]);
    assert_eq!(dispatch_workgroups_1d(0, [64, 1, 1]), [0; 3]);
    assert_eq!(dispatch_workgroups_2d([1, 0], [8, 8, 1]), [0; 3]);
    assert_eq!(dispatch_workgroups_3d([7; 3], [1, 0, 1]), [0; 3]);
}
