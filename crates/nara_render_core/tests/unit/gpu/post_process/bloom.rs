
use super::*;

#[test]
fn fractional_radius_fades_in_the_next_mip() {
    let extent = Extent2d::new(17, 9).unwrap();
    let weight = |radius, fine_mip| upsample_weight(mip_depth(extent, radius), fine_mip);
    let just_wider = 4.01;

    assert_eq!(SceneComposite::bloom_mip_steps(extent, 4.0), 1);
    assert_eq!(SceneComposite::bloom_mip_steps(extent, just_wider), 2);
    assert_eq!(weight(4.0, 0), 0.5);
    assert_eq!(weight(just_wider, 0), 0.5);
    assert!((0.0..0.01).contains(&weight(just_wider, 1)));
    assert!(weight(just_wider, 1) > 0.0);
    assert!(weight(7.0, 1) > weight(6.0, 1));
    assert_eq!(SceneComposite::bloom_mip_steps(extent, f32::INFINITY), 0);
}
