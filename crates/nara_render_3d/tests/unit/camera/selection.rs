use nara_app::{App, CoreStage};
use nara_core::{Mat4, Vec3};
use nara_ecs::{
    IntoScheduleConfigs, ResMut,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_render_core::{Extent2d, RenderImage2d, RenderImagePacket, RenderTarget, ViewportRect};
use nara_scene::spatial::Spatial3dPlugin;

use crate::camera::{
    Camera3d, Camera3dExtractSet, CameraShotOverride3d, CameraShotOverrides3d, Projection3d,
    install_camera3d_extraction,
};

fn fixture() -> App {
    let mut app = App::new();
    app.add_plugin(Spatial3dPlugin).unwrap();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    install_camera3d_extraction(&mut app).unwrap();
    app
}

#[test]
fn selection_mask_uses_the_extracted_shot_after_overrides_are_cleared() {
    use nara_render_core::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};

    let mut app = fixture();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn(Camera3d {
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            viewport: ViewportRect::new(0, 0, 64, 64),
            ..Default::default()
        })
        .id();
    let offset = Mat4::from_translation(Vec3::X);
    let shot = CameraShotOverride3d {
        world_from_camera: Mat4::from_translation(Vec3::new(4.0, 2.0, 5.0)),
        projection: Projection3d::Orthographic {
            viewport_height: 4.0,
            near: 0.1,
            far: 20.0,
        },
        local_offset: Some(offset),
    };
    app.add_systems(
        CoreStage::Extract,
        (move |mut overrides: ResMut<CameraShotOverrides3d>| overrides.insert(camera, shot))
            .in_set(Camera3dExtractSet::PrepareOverrides),
    )
    .unwrap();
    app.update().unwrap();
    assert!(app.world().resource::<CameraShotOverrides3d>().is_empty());
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut pass = crate::SelectionMask3dPass::from_materials(image, camera, |_| true);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let empty = ExtractedViews::default();
    for width in [32, 64] {
        let extent = Extent2d::new(width, 32).unwrap();
        let mut builder = RenderFrameBuilder::new(source, 1, &empty);
        builder.add_image(RenderImagePacket::new(image, extent).unwrap());
        let frame = builder.build().unwrap();
        let frozen = pass.extract(app.world(), &frame.packets()[0], 1);
        let expected = shot.projection.view_mapping(
            shot.world_from_camera * offset,
            ViewportRect::from_extent(extent).unwrap(),
        );
        assert_eq!(frozen.snapshot().camera, expected);
    }
}
