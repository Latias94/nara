use nara_app::{App, CoreStage};
use nara_core::{Mat4, Vec3};
use nara_ecs::{
    IntoScheduleConfigs, ResMut,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_render_core::{Extent2d, RenderImage2d, RenderImagePacket, RenderTarget, ViewportRect};
use nara_scene::spatial::SpatialPlugin;

use nara_render_3d::camera::{
    Camera, CameraProjection, CameraShotOverrides, PbrViewSet, ShotOverride,
    install_pbr_view_extraction,
};

fn fixture() -> App {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    install_pbr_view_extraction(&mut app).unwrap();
    app
}

#[test]
fn selection_mask_uses_the_extracted_shot_after_overrides_are_cleared() {
    use nara_render_core::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};

    let mut app = fixture();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn(Camera {
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            viewport: ViewportRect::new(0, 0, 64, 64),
            ..Camera::pbr_3d()
        })
        .id();
    let offset = Mat4::from_translation(Vec3::X);
    let shot = ShotOverride::Pbr {
        world_from_camera: Mat4::from_translation(Vec3::new(4.0, 2.0, 5.0)),
        projection: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.1,
            far: 20.0,
        },
        local_offset: Some(offset),
    };
    app.add_systems(
        CoreStage::Extract,
        (move |mut overrides: ResMut<CameraShotOverrides>| overrides.insert(camera, shot))
            .in_set(PbrViewSet::PrepareOverrides),
    )
    .unwrap();
    app.update().unwrap();
    let ShotOverride::Pbr {
        projection,
        world_from_camera,
        ..
    } = shot
    else {
        unreachable!()
    };
    app.world_mut()
        .unwrap()
        .resource_mut::<CameraShotOverrides>()
        .clear();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut pass = nara_render_3d::SelectionMask3dPass::from_materials(image, camera, |_| true);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let empty = ExtractedViews::default();
    for width in [32, 64] {
        let extent = Extent2d::new(width, 32).unwrap();
        let mut builder = RenderFrameBuilder::new(source, 1, &empty);
        builder.add_image(RenderImagePacket::new(image, extent).unwrap());
        let frame = builder.build().unwrap();
        let frozen = pass.extract(app.world(), &frame.packets()[0], 1);
        let expected = projection.view_mapping(
            world_from_camera * offset,
            ViewportRect::from_extent(extent).unwrap(),
        );
        assert_eq!(frozen.snapshot().camera, expected);
    }
}
