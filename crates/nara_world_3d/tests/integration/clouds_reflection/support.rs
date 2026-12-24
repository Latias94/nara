use std::{path::PathBuf, sync::Arc};

use nara_asset::model::{Material3dAsset, Material3dDescriptor};
use nara_core::{Color, Mat4, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewPipelineId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderFrameOutput, RenderInput, RenderReport, Renderer, TextureReadback,
        WgpuImageOutput, poll_gpu, readback_rgba8, wgpu,
    },
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_world_3d::{
    PlanarReflectionView3d, WaterPlanarReflectionRig3d, install_world_3d_features,
};

pub(super) fn batch_with_reflection(
    scene: &mut Scene,
    world: &mut World,
    main: ExtractedView,
    rig: &WaterPlanarReflectionRig3d,
) -> RenderFrameOutput {
    let reflection = rig
        .prepare_reflection_view(world, &main, scene.generation, scene.frame + 1)
        .unwrap();
    scene.render_batch(world, main, Some(reflection))
}

pub(super) fn pose(eye: Vec3, target: Vec3) -> Mat4 {
    Transform::from_translation(eye)
        .try_looking_at(target, Vec3::Y)
        .unwrap()
        .affine()
        .into()
}

pub(super) fn image(extent: Extent2d) -> RenderImagePacket {
    RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()
}

pub(super) fn perspective(fov_y: f32) -> CameraProjection {
    CameraProjection::Perspective {
        fov_y,
        near: 0.1,
        far: None,
    }
}

pub(super) fn view(
    camera: Entity,
    image: RenderImagePacket,
    world_from_camera: Mat4,
    projection: CameraProjection,
) -> ExtractedView {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        projection
            .view_mapping(world_from_camera, viewport)
            .unwrap(),
        0,
        Some(Color::rgb(0.22, 0.39, 0.60)),
    )
}

pub(super) struct Scene {
    pub(super) renderer: Renderer,
    pub(super) destination: RenderImagePacket,
    pub(super) generation: RenderFrameSourceGeneration,
    pub(super) frame: u64,
}

impl Scene {
    pub(super) fn new(world_features: bool) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        eprintln!("Adapter: {:?}", gpu.adapter().get_info());
        let mut renderer = Renderer::new(gpu);
        let mut pass = Gpu3dPass::default();
        if world_features {
            install_world_3d_features(&mut pass);
        }
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let (width, height) = if capture_dir().is_some() {
            (960, 540)
        } else {
            (320, 180)
        };
        Self {
            renderer,
            destination: image(Extent2d::new(width, height).unwrap()),
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
        }
    }

    pub(super) fn render(
        &mut self,
        world: &World,
        view: ExtractedView,
    ) -> (WgpuImageOutput, RenderReport) {
        self.frame += 1;
        let mut views = ExtractedViews::default();
        views.push(view);
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &views, self.destination)
                .unwrap()
                .unwrap();
        let (output, report) = self
            .renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        self.renderer
            .context()
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission.clone()),
                timeout: Some(std::time::Duration::from_secs(30)),
            })
            .unwrap();
        self.renderer.check_errors().unwrap();
        (output, report)
    }

    pub(super) fn render_batch(
        &mut self,
        world: &World,
        main: ExtractedView,
        reflection: Option<PlanarReflectionView3d>,
    ) -> RenderFrameOutput {
        self.frame += 1;
        let mut views = ExtractedViews::default();
        views.push(main);
        if let Some(reflection) = reflection {
            views.push(reflection.view);
        }
        let mut builder = RenderFrameBuilder::new(self.generation, self.frame, &views);
        builder.add_image(self.destination);
        if let Some(reflection) = reflection {
            builder.add_image(reflection.target);
            builder.add_dependency(reflection.dependency);
        }
        let output = self
            .renderer
            .render_frame(world, &builder.build().unwrap(), &[])
            .unwrap();
        poll_gpu(
            self.renderer.context(),
            Some(output.report.submission.clone()),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        self.renderer.poll_gpu().unwrap();
        output
    }

    pub(super) fn hdr_pixels(&self, output: &WgpuImageOutput) -> Vec<[u16; 4]> {
        let gpu = self.renderer.context();
        let texture = output.native_texture().unwrap();
        assert_eq!(texture.format(), WgpuImageOutput::HDR_FORMAT);
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        let readback = TextureReadback::record(gpu, &mut encoder, texture).unwrap();
        gpu.queue().submit([encoder.finish()]);
        readback
            .read(gpu)
            .unwrap()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|pixel| {
                std::array::from_fn(|channel| {
                    u16::from_le_bytes(pixel[channel * 2..channel * 2 + 2].try_into().unwrap())
                })
            })
            .collect()
    }

    pub(super) fn pixels(&self, output: &WgpuImageOutput) -> Vec<u8> {
        readback_rgba8(self.renderer.context(), output.native_texture().unwrap()).unwrap()
    }

    pub(super) fn capture(&self, output: &WgpuImageOutput, filename: &str) -> Vec<u8> {
        let pixels = self.pixels(output);
        if let Some(dir) = capture_dir() {
            std::fs::create_dir_all(&dir).unwrap();
            let extent = output.extent();
            write_rgba8_png(dir.join(filename), extent.width, extent.height, &pixels).unwrap();
        }
        pixels
    }
}

pub(super) fn capture_dir() -> Option<PathBuf> {
    std::env::var_os("NARA_W21C2_CAPTURE_DIR").map(PathBuf::from)
}

pub(super) fn light(world: &mut World, sun: Vec3, strength: f32) {
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.91, 0.75),
            intensity: strength,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(
            Transform::from_looking_to(Vec3::ZERO, -sun, Vec3::Y).unwrap(),
        ),
    ));
}

pub(super) fn material(descriptor: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(Material3dAsset::new(descriptor).unwrap()))
}

pub(super) fn shape(
    world: &mut World,
    mesh: Mesh3d,
    position: Vec3,
    descriptor: Material3dDescriptor,
) {
    world.spawn((
        mesh,
        material(descriptor),
        GlobalTransform::from_transform(Transform::from_translation(position)),
    ));
}

pub(super) fn box_at(world: &mut World, position: Vec3, size: Vec3, color: Color) {
    shape(
        world,
        Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
        position,
        Material3dDescriptor {
            base_color: color,
            roughness: 0.72,
            ..Default::default()
        },
    );
}

pub(super) fn sum_rgb(pixel: &[u8]) -> i32 {
    pixel[..3].iter().map(|&channel| i32::from(channel)).sum()
}

pub(super) fn assert_no_allocations(report: &RenderReport) {
    assert_eq!(report.work.created_buffer_calls, 0, "{:?}", report.work);
    assert_eq!(report.work.created_texture_calls, 0, "{:?}", report.work);
    assert_eq!(report.work.created_pipeline_calls, 0, "{:?}", report.work);
}
