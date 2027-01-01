#[test]
fn camera_shadow_policy_respects_scene_and_device_limits() {
    use crate::CameraShadows3d;
    use nara_render_data_3d::ShadowConfig3d;
    let inherited = CameraShadows3d::default();
    assert_eq!(inherited, CameraShadows3d::Inherit);
    assert!(inherited.local_enabled());
    assert_eq!(inherited.cascade_resolution(2048, 1024), 1024);
    assert_eq!(CameraShadows3d::Disabled.cascade_resolution(2048, 4096), 0);
    assert!(!CameraShadows3d::Disabled.local_enabled());
    let reduced = CameraShadows3d::Reduced {
        max_cascade_resolution: 512,
        local_shadows: false,
    };
    assert!(!reduced.local_enabled());
    assert_eq!(reduced.cascade_resolution(2048, 4096), 512);
    assert_eq!(reduced.cascade_resolution(256, 4096), 256);
    let minimum = CameraShadows3d::Reduced {
        max_cascade_resolution: 0,
        local_shadows: true,
    };
    assert!(minimum.local_enabled());
    assert_eq!(
        minimum.cascade_resolution(2048, 4096),
        ShadowConfig3d::MIN_CASCADE_RESOLUTION
    );
}
