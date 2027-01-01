const PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 6.0,
    near: 0.1,
    far: 50.0,
};

const GREEN: [u8; 3] = [0, 255, 0];

fn image_target(width: u32, height: u32) -> RenderImagePacket {
    RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(width, height).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled)
}

fn spawn_view(world: &mut World, image: RenderImagePacket) -> ExtractedView {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let target = RenderTarget::Image(image.image());
    let camera = world
        .spawn(Camera {
            target,
            projection: PROJECTION,
            ..Camera::pbr_3d()
        })
        .id();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        target,
        viewport,
        PROJECTION.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn propagate_scene(world: &mut World) {
    register_spatial(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(world);
}

fn spawn_quad(world: &mut World, size: Vec2, position: Vec3, color: [u8; 3]) -> Entity {
    world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(size).unwrap()),
            Transform::from_translation(position),
            unlit(color),
        ))
        .id()
}

fn unlit([red, green, blue]: [u8; 3]) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::from_srgb_u8(red, green, blue, 255),
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap(),
    ))
}

#[track_caller]
fn assert_pixel(pixels: &[[u8; 4]], view: ExtractedView, point: Vec3, [red, green, blue]: [u8; 3]) {
    let projected = view.world_to_viewport_3d(point).unwrap();
    let extent = view.viewport.extent();
    assert!(
        (0.0..extent.width as f32).contains(&projected.x)
            && (0.0..extent.height as f32).contains(&projected.y)
            && (0.0..=1.0).contains(&projected.z),
        "{point:?} projects outside the view: {projected:?}"
    );
    let index = (projected.y as u32 * extent.width + projected.x as u32) as usize;
    assert_eq!(pixels[index], [red, green, blue, 255], "at {point:?}");
}

#[track_caller]
fn assert_pixel_parity(direct: &[[u8; 4]], indirect: &[[u8; 4]], label: &str) {
    assert_eq!(direct.len(), indirect.len(), "{label}");
    for (index, (direct, indirect)) in direct.iter().zip(indirect).enumerate() {
        assert!(
            direct
                .iter()
                .zip(indirect)
                .all(|(expected, actual)| expected.abs_diff(*actual) <= 1),
            "{label}: pixel {index}: CPU direct {direct:?}, indirect {indirect:?}"
        );
    }
}

struct Probe {
    gpu: GpuContext,
    renderer: Renderer,
    generation: RenderFrameSourceGeneration,
    frame: u64,
}

impl Probe {
    fn with_gpu(gpu: GpuContext) -> Self {
        let adapter = gpu.adapter().get_info();
        println!(
            "GPU-driven 3D readback on {:?} ({})",
            adapter.backend, adapter.name
        );
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_3D,
                Gpu3dPass::default(),
            )
            .unwrap();
        Self {
            gpu,
            renderer,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
        }
    }

    fn render<const TARGETS: usize>(
        &mut self,
        world: &World,
        targets: [(RenderImagePacket, ExtractedView); TARGETS],
    ) -> RenderFrameOutput {
        self.frame += 1;
        let mut views = ExtractedViews::default();
        for &(_, view) in &targets {
            views.push(view);
        }
        if let Some(origin) = world.get_resource::<WorldOriginOffset3d>() {
            views.set_world_origin_offset(origin.accumulated_offset);
        }
        let mut builder = RenderFrameBuilder::new(self.generation, self.frame, &views);
        for (image, _) in targets {
            builder.add_image(image);
        }
        self.renderer
            .render_frame(world, &builder.build().unwrap(), &[])
            .unwrap()
    }

    fn finish(&mut self, output: RenderFrameOutput) {
        drop(output.images);
        wait_for_submission(&self.gpu, output.report.submission);
        self.renderer.check_errors().unwrap();
    }

    fn render_pixels(
        &mut self,
        world: &World,
        image: RenderImagePacket,
        view: ExtractedView,
        readback: &ImageReadback,
    ) -> Vec<[u8; 4]> {
        let output = self.render(world, [(image, view)]);
        self.pixels(readback, &output, image)
    }

    fn pixels(
        &mut self,
        readback: &ImageReadback,
        output: &RenderFrameOutput,
        image: RenderImagePacket,
    ) -> Vec<[u8; 4]> {
        let (_, rendered) = output
            .images
            .iter()
            .find(|(packet, _)| *packet == image)
            .expect("rendered image target");
        let pixels = readback.read(&self.gpu, rendered);
        self.renderer.check_errors().unwrap();
        pixels
    }
}

fn pass(probe: &mut Probe) -> &mut Gpu3dPass {
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
}
