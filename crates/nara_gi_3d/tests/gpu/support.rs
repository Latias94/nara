use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use nara_asset::model::{Material3dAsset, Material3dDescriptor};
use nara_core::{Color, Mat4, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Entity, World};
use nara_gi_3d::install_gi_3d;
use nara_render_3d::{
    Camera, CameraProjection, Gi3dViewStatus, Gpu3dPass, Mesh3d, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewPipelineId,
    ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuDeviceRequirements, RenderInput, RenderReport, Renderer,
        post_process::HdrSettings, readback_rgba8,
    },
};
use nara_render_host::write_rgba8_png;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, Transform},
};

pub(super) fn vulkan() -> GpuContext {
    static GPU: OnceLock<GpuContext> = OnceLock::new();
    GPU.get_or_init(|| {
        let gpu = GpuContext::request_with_requirements(
            wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: if cfg!(target_os = "macos") {
                    wgpu::Backends::METAL
                } else {
                    wgpu::Backends::VULKAN
                },
                ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
            }),
            None,
            GpuDeviceRequirements {
                contract: nara_render_core::gpu::GpuShaderContract::PortableWebGpu,
                strict_contract: true,
                ..Default::default()
            },
        )
        .expect("Vulkan WebGPU Core device");
        let info = gpu.adapter().get_info();
        assert_eq!(
            info.backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        let limits = gpu.device().limits();
        assert_eq!(
            [
                limits.max_sampled_textures_per_shader_stage,
                limits.max_samplers_per_shader_stage,
                limits.max_storage_buffers_per_shader_stage,
                limits.max_storage_textures_per_shader_stage,
                limits.max_uniform_buffers_per_shader_stage
            ],
            [16, 16, 8, 4, 12]
        );
        eprintln!(
            "Vulkan WebGPU Core adapter: {} ({})",
            info.name, info.driver_info
        );
        gpu
    })
    .clone()
}

pub(super) struct RenderTest {
    pub(super) world: World,
    pub(super) camera: Entity,
    pub(super) pose: Mat4,
    pub(super) projection: CameraProjection,
    gpu: GpuContext,
    renderer: Renderer,
    image: RenderImagePacket,
    view: RenderViewId,
    source: RenderFrameSourceGeneration,
    frame: u64,
}

impl RenderTest {
    pub(super) fn new(extra: impl FnOnce(&mut Gpu3dPass)) -> Self {
        Self::with_features(|pass| {
            install_gi_3d(pass);
            extra(pass);
        })
    }

    pub(super) fn with_features(install: impl FnOnce(&mut Gpu3dPass)) -> Self {
        Self::with_gpu(vulkan(), install)
    }

    pub(super) fn with_gpu(gpu: GpuContext, install: impl FnOnce(&mut Gpu3dPass)) -> Self {
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let mut world = World::new();
        world.insert_resource(nara_gi_3d::GiOriginExemption(
            nara_scene::spatial::is_origin_exempt,
        ));
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(320, 216).unwrap(),
        )
        .unwrap();
        Self {
            world,
            camera,
            pose: looking_at(Vec3::new(2.3, 3.7, 6.5), Vec3::new(0.0, 0.45, -0.5)),
            projection: CameraProjection::default(),
            gpu,
            renderer,
            image,
            view: RenderViewId::try_acquire().unwrap(),
            source: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
        }
    }

    pub(super) fn view(&self) -> ExtractedView {
        let viewport = ViewportRect::from_extent(self.image.extent()).unwrap();
        ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: self.view,
            camera_entity: self.camera,
            target: RenderTarget::Image(self.image.image()),
            viewport,
            mapping: self
                .projection
                .view_mapping(self.pose, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::rgb(0.025, 0.037, 0.055)),
        }
    }

    pub(super) fn draw(&mut self) -> Frame {
        let view = self.view();
        let mut views = ExtractedViews::default();
        views.push(view);
        if let Some(origin) = self.world.get_resource::<WorldOriginOffset3d>() {
            views.set_world_origin_offset(origin.accumulated_offset);
        }
        let packet = build_image_render_frame_packet(self.source, self.frame, &views, self.image)
            .unwrap()
            .unwrap();
        self.frame += 1;
        let input = RenderInput::capture(&self.world, packet);
        let target = input.packet().target();
        let (output, report) = self.renderer.render_to_image(&self.world, &input).unwrap();
        let pixels = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        drop(output);
        self.renderer.poll_gpu().unwrap();
        self.renderer.check_errors().unwrap();
        Frame {
            extent: self.image.extent(),
            pixels,
            view,
            target,
            report,
        }
    }

    pub(super) fn active_textures(&self, frame: &Frame) -> u64 {
        let mut budget = nara_app::profiling::RuntimeBudgetSnapshot::default();
        self.renderer
            .populate_gpu_budget(&mut budget, &frame.report);
        budget.gpu_active_textures
    }

    pub(super) fn gi_status(&mut self) -> Gi3dViewStatus {
        self.renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .gi_status(self.view)
            .unwrap()
            .clone()
    }

    pub(super) fn rebase(&mut self, shift: Vec3) {
        self.translate(shift);
        self.world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: (-shift).as_dvec3().to_array(),
            generation: 1,
            last_delta: -shift,
        });
    }

    pub(super) fn translate(&mut self, shift: Vec3) {
        let mut transforms = self.world.query::<(&mut Transform, &mut GlobalTransform)>();
        for (mut transform, mut global) in transforms.iter_mut(&mut self.world) {
            transform.translation += shift;
            *global = GlobalTransform::from_transform(*transform);
        }
        self.pose.w_axis += shift.extend(0.0);
    }
}

pub(super) struct Frame {
    pub(super) extent: Extent2d,
    pub(super) pixels: Vec<u8>,
    view: ExtractedView,
    target: RenderFrameTarget,
    pub(super) report: RenderReport,
}

impl Frame {
    pub(super) fn at(&self, point: Vec3) -> [u8; 4] {
        let pixel = self
            .view
            .world_to_viewport_3d(point)
            .expect("subject visible");
        self.pixels.as_chunks::<4>().0
            [(pixel.y as u32 * self.extent.width + pixel.x as u32) as usize]
    }

    pub(super) fn save(&self, name: &str) {
        if let Some(directory) = std::env::var_os("NARA_GI_TEST_CAPTURES") {
            let file = Path::new(&directory).join(format!("{name}.png"));
            write_rgba8_png(file, self.extent.width, self.extent.height, &self.pixels).unwrap();
        }
    }

    pub(super) fn save_side_by_side(&self, right: &Self, name: &str) {
        let Some(directory) = std::env::var_os("NARA_GI_TEST_CAPTURES") else {
            return;
        };
        assert_eq!(self.extent, right.extent);
        let stride = self.extent.width as usize * 4;
        let mut pixels = Vec::new();
        for (a, b) in self
            .pixels
            .chunks_exact(stride)
            .zip(right.pixels.chunks_exact(stride))
        {
            pixels.extend_from_slice(a);
            pixels.extend_from_slice(&[16, 16, 16, 255].repeat(4));
            pixels.extend_from_slice(b);
        }
        let file = Path::new(&directory).join(format!("{name}.png"));
        write_rgba8_png(file, self.extent.width * 2 + 4, self.extent.height, &pixels).unwrap();
    }

    pub(super) fn passes(&self) -> Vec<&str> {
        self.report
            .pass_ids(self.target)
            .iter()
            .map(|pass| pass.0)
            .collect()
    }
}

pub(super) fn looking_at(eye: Vec3, center: Vec3) -> Mat4 {
    look_to_mat4(eye, (center - eye).normalize(), Vec3::Y).inverse()
}

pub(super) fn material(desc: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(Material3dAsset::new(desc).unwrap()))
}

pub(super) fn cuboid(
    world: &mut World,
    position: Vec3,
    size: Vec3,
    surface: StandardMaterial,
) -> Entity {
    let transform = Transform::from_translation(position);
    world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
            surface,
            transform,
            GlobalTransform::from_transform(transform),
        ))
        .id()
}
