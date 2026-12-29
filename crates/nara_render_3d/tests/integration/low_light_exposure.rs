use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::VirtualTime;
use nara_core::{Color, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    AtmosphericSky3d, AutoExposure3d, Camera, CameraCut3d, CameraProjection, Gpu3dPass,
};
use nara_render_core::{
    CapturedRenderTime, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration,
    RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp,
    ViewportRect, build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
    graph::PassId,
};
use nara_scene::spatial::Transform;

use crate::common::{ImageReadback, wait_for_submission};

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn low_light_toe_retains_starry_night_and_bright_to_dim_adaptation() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    assert_eq!(
        gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();

    let mut world = World::new();
    let settings = AutoExposure3d::default();
    let unbiased = AutoExposure3d {
        low_light_bias_ev: 0.0,
        ..settings
    };
    let camera = world
        .spawn((HdrSettings::linear(), Camera::pbr_3d(), settings))
        .id();
    let image = RenderImage2d::allocate_handle().unwrap();
    let extent = Extent2d::new(129, 129).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image_packet = RenderImagePacket::new(image, extent).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let pose = Transform::from_looking_to(Vec3::ZERO, Vec3::Y, Vec3::Z).unwrap();
    let projection = CameraProjection::Perspective {
        fov_y: 0.9,
        near: 0.1,
        far: None,
    };
    let view = ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image),
        order: 0,
        viewport,
        mapping: projection
            .view_mapping(pose.matrix(), viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let readback = ImageReadback::new(renderer.context(), extent);
    let mut frames = 0;
    let mut draw = |world: &World, luminance| {
        frames += 1;
        let mut views = ExtractedViews::default();
        views.replace(
            &mut vec![ExtractedView {
                load: ViewLoadOp::Clear(Color::rgb(luminance, luminance, luminance)),
                ..view
            }],
            None,
            &Default::default(),
            CapturedRenderTime::new(
                Default::default(),
                VirtualTime {
                    delta: Duration::from_millis(250),
                    elapsed: Duration::from_millis(250 * frames),
                    frame: frames,
                },
                Default::default(),
                Default::default(),
            ),
        );
        let packet = build_image_render_frame_packet(source, frames, &views, image_packet)
            .unwrap()
            .unwrap();
        let (output, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        assert!(
            report
                .pass_ids(RenderFrameTarget::Image(image_packet))
                .contains(&PassId("nara.3d.auto_exposure"))
        );
        wait_for_submission(renderer.context(), report.submission);
        renderer.check_errors().unwrap();
        readback.read(renderer.context(), &output)
    };

    // An ordinary dim scene remains within the toe and adapts over virtual time.
    let bright = draw(&world, 0.5)[0][0];
    let dim_start = draw(&world, 0.02)[0][0];
    let mut dim_end = dim_start;
    for _ in 0..24 {
        dim_end = draw(&world, 0.02)[0][0];
    }
    assert!(
        dim_end > dim_start.saturating_add(10),
        "{dim_start} -> {dim_end}"
    );
    world.entity_mut(camera).insert(CameraCut3d::default());
    let dim_snap = draw(&world, 0.02)[0][0];
    assert!(
        dim_end.abs_diff(dim_snap) <= 3,
        "{dim_end} versus {dim_snap}"
    );

    world
        .entity_mut(camera)
        .insert((unbiased, CameraCut3d::default()));
    let dim_unbiased = draw(&world, 0.02)[0][0];
    let linear = |channel| Color::from_srgb_u8(channel, 0, 0, 255).r;
    let dim_ratio = linear(dim_snap) / linear(dim_unbiased);
    assert!(
        (0.5..0.7).contains(&dim_ratio),
        "dim gain ratio: {dim_ratio}"
    );
    world.entity_mut(camera).insert(CameraCut3d::default());
    let bright_unbiased = draw(&world, 0.5)[0][0];
    assert_eq!(bright, bright_unbiased);

    // A moonless, cloudless zenith isolates the atmospheric night floor and the stars.
    let night = AtmosphericSky3d {
        sun_direction: Vec3::NEG_Y,
        sun_intensity: 0.0,
        moon_direction: Vec3::NEG_Y,
        moon_intensity: 0.0,
        star_intensity: 2.0,
        sidereal_angle_rad: 0.0,
        observer_latitude_rad: FRAC_PI_2,
        milky_way_intensity: 0.0,
        cirrus_coverage: 0.0,
        ..AtmosphericSky3d::midnight()
    };
    world
        .entity_mut(camera)
        .insert((night, CameraCut3d::default()));
    let night_unbiased = draw(&world, 0.0);
    let median_blue = |pixels: &[[u8; 4]]| {
        let mut channels: Vec<_> = pixels.iter().map(|pixel| pixel[2]).collect();
        let middle = channels.len() / 2;
        *channels.select_nth_unstable(middle).1
    };
    let unbiased_background = median_blue(&night_unbiased);

    world.entity_mut(camera).insert((
        AutoExposure3d {
            low_light_threshold_ev: settings.min_ev,
            ..settings
        },
        CameraCut3d::default(),
    ));
    let collapsed_toe = draw(&world, 0.0);
    assert_eq!(median_blue(&collapsed_toe), unbiased_background);

    world
        .entity_mut(camera)
        .insert((settings, CameraCut3d::default()));
    let protected_night = draw(&world, 0.0);
    let protected_background = median_blue(&protected_night);
    let night_ratio = linear(protected_background) / linear(unbiased_background);
    assert!(
        protected_background < 30 && (0.28..0.44).contains(&night_ratio),
        "night background: {unbiased_background} -> {protected_background}, gain ratio: {night_ratio}"
    );
    for _ in 0..8 {
        let steady = median_blue(&draw(&world, 0.0));
        assert!(steady.abs_diff(protected_background) <= 1);
    }

    world.entity_mut(camera).insert((
        AtmosphericSky3d {
            star_intensity: 0.0,
            ..night
        },
        CameraCut3d::default(),
    ));
    let no_stars = draw(&world, 0.0);
    let stars = protected_night
        .iter()
        .zip(&no_stars)
        .filter(|(lit, dark)| lit[2] > dark[2].saturating_add(25))
        .count();
    assert!(
        stars >= 8,
        "visible stars after low-light protection: {stars}"
    );
    println!(
        "Bright {bright}, dim {dim_start} to {dim_end}, dim gain {dim_ratio:.3}; \
         night background {unbiased_background} to {protected_background}, \
         night gain {night_ratio:.3}, {stars} visible star pixels"
    );

    if let Some(directory) = std::env::var_os("NARA_ATMOSPHERE_TEST_CAPTURES") {
        for (name, pixels) in [
            ("night-unbiased.png", night_unbiased),
            ("night-protected.png", protected_night),
        ] {
            nara_render_host::write_rgba8_png(
                std::path::Path::new(&directory).join(name),
                extent.width,
                extent.height,
                bytemuck::cast_slice(&pixels),
            )
            .unwrap();
        }
    }
}
