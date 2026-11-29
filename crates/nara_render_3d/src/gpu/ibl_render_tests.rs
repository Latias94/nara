use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MeshAsset, MeshAttributes,
};
use nara_core::{Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderViewId, ViewDimension, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, GraphPass, RenderInput, RenderPassContext, RenderViewPass, Renderer, ViewGraph,
        WgpuImageOutput, WgpuRenderError, post_process::HdrSettings,
    },
};
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Transform3d, propagate_spatial_3d, register_spatial_3d,
};

use crate::{
    EnvironmentMap, Gpu3dPass, Material3d, Mesh3d, PointLight, Projection3d, StandardMaterial,
    geometry,
    gpu::schedule::{ATLAS, IBL_BAKE, OPAQUE, TRANSPARENT},
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn two_camera_targets_share_one_ibl_bake_and_one_sampled_local_shadow_atlas() {
    #[derive(Default)]
    struct Recorded {
        bakes: Vec<RenderViewId>,
        atlas_owners: Vec<RenderViewId>,
        atlas_reads: Vec<(RenderViewId, u8)>,
    }

    struct Probe {
        pass: Gpu3dPass,
        recorded: Rc<RefCell<Recorded>>,
        atlas: Option<wgpu::Texture>,
    }

    impl RenderViewPass for Probe {
        fn begin_frame(&mut self) {
            self.pass.begin_frame();
        }

        fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
            self.atlas = None;
            self.pass.prepare(world, frame);
        }

        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            self.pass.plan(graph, view)
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            step: u8,
            pass: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            if step == ATLAS {
                self.recorded.borrow_mut().atlas_owners.push(view.id);
                self.atlas = pass.write(0)?.texture.cloned();
            } else if matches!(step, OPAQUE | TRANSPARENT) {
                assert!(self.atlas.is_some());
                assert_eq!(pass.read(1)?.texture, self.atlas.as_ref());
                self.recorded.borrow_mut().atlas_reads.push((view.id, step));
            }
            self.pass.record(context, view, step, pass)?;
            if step == IBL_BAKE {
                self.recorded.borrow_mut().bakes.push(view.id);
            }
            Ok(())
        }
    }

    let mut world = World::new();
    let material = StandardMaterial(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.65, 0.65, 0.65),
            ..Default::default()
        })
        .unwrap(),
    ));
    world.spawn((
        Mesh3d(geometry::plane(Vec2::splat(10.0)).unwrap()),
        material.clone(),
    ));
    world.spawn((
        Mesh3d(geometry::cuboid(Vec3::new(0.9, 1.6, 0.9)).unwrap()),
        material.clone(),
        Transform3d::from_translation(Vec3::Y * 0.8),
    ));
    let mut transparent = material.0.descriptor().clone();
    transparent.alpha_mode = MaterialAlphaMode::Blend;
    transparent.base_color.a = 0.2;
    world.spawn((
        Mesh3d(geometry::cuboid(Vec3::splat(0.4)).unwrap()),
        StandardMaterial(Arc::new(Material3dAsset::new(transparent).unwrap())),
        Transform3d::from_translation(Vec3::new(1.5, 0.5, 0.0)),
    ));
    let light = world
        .spawn((
            PointLight {
                range: 12.0,
                intensity: 55.0,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::new(-2.3, 2.8, -0.9)),
        ))
        .id();
    register_spatial_3d(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial_3d);
    schedule.run(&mut world);

    const WIDTH: u32 = 192;
    const HEIGHT: u32 = 144;
    let extent = Extent2d::new(2 * WIDTH, HEIGHT).unwrap();
    let images = [(); 2].map(|()| {
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()
    });
    let mut views = ExtractedViews::default();
    let mut owners = Vec::new();
    for image in images {
        for order in 0..2 {
            let viewport = ViewportRect::new(order as u32 * WIDTH, 0, WIDTH, HEIGHT).unwrap();
            let eye = Vec3::new(3.5, 3.2, 5.0);
            let camera_to_world = Transform3d {
                rotation: Quat::from_rotation_arc(Vec3::NEG_Z, -eye.normalize()),
                ..Transform3d::from_translation(eye)
            }
            .matrix();
            let mapping = Projection3d::default()
                .view_mapping(camera_to_world, viewport)
                .unwrap()
                .into();
            let id = RenderViewId::try_acquire().unwrap();
            let camera = world.spawn_empty().id();
            if order == 0 {
                owners.push(id);
            }
            views.push(ExtractedView {
                id,
                camera_entity: camera,
                target: RenderTarget::Image(image.image()),
                viewport,
                mapping,
                order,
                load: if order == 0 {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::Load
                },
            });
        }
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(generation, 1, &views);
    for image in images {
        builder.add_image(image);
    }
    let frame = builder.build().unwrap();

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let recorded = Rc::new(RefCell::new(Recorded::default()));
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            ViewDimension::ThreeD,
            Probe {
                pass: Gpu3dPass::default(),
                recorded: Rc::clone(&recorded),
                atlas: None,
            },
        )
        .unwrap();
    // Warm the white image and material caches before measuring uploads for the new HDR source.
    let primer = renderer
        .render_frame(&world, &frame, &[])
        .unwrap()
        .report
        .submission;
    wait_for_submission(&gpu, primer);
    *recorded.borrow_mut() = Recorded::default();
    for view in views.as_slice() {
        world
            .entity_mut(view.camera_entity)
            .insert(EnvironmentMap::equirectangular(2, 1, vec![[0.05; 3]; 2]).unwrap());
    }

    let cold = renderer.render_frame(&world, &frame, &[]).unwrap();
    let expected_reads = views
        .as_slice()
        .iter()
        .flat_map(|view| [(view.id, OPAQUE), (view.id, TRANSPARENT)])
        .collect::<Vec<_>>();
    {
        let recorded = recorded.borrow();
        assert_eq!(recorded.bakes, owners);
        assert_eq!(recorded.atlas_owners, owners);
        assert_eq!(recorded.atlas_reads, expected_reads);
    }
    assert_eq!(cold.report.work.issued_texture_write_calls, 1);
    wait_for_submission(&gpu, cold.report.submission.clone());
    *recorded.borrow_mut() = Recorded::default();
    let warm = renderer.render_frame(&world, &frame, &[]).unwrap();
    assert!(recorded.borrow().bakes.is_empty());
    assert_eq!(recorded.borrow().atlas_owners, owners);
    assert_eq!(warm.report.work.issued_texture_write_calls, 0);
    drop(warm);

    world.get_mut::<PointLight>(light).unwrap().shadows_enabled = false;
    let mut unshadowed = Renderer::new(gpu.clone());
    unshadowed
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let lit = unshadowed.render_frame(&world, &frame, &[]).unwrap();
    assert_eq!(cold.images.len(), 2);
    assert_eq!(lit.images.len(), 2);
    for ((target, shadowed), (lit_target, lit)) in cold.images.iter().zip(&lit.images) {
        assert_eq!(target, lit_target);
        assert_eq!(
            cold.report
                .world_instances(RenderFrameTarget::Image(*target)),
            6
        );
        let shadowed = read_image(&gpu, shadowed);
        let lit = read_image(&gpu, lit);
        let mut shadow_pixels = [0; 2];
        for (index, (&shadow, &light)) in shadowed.iter().zip(&lit).enumerate() {
            if light[0].saturating_sub(shadow[0]) >= 16 {
                shadow_pixels[index % extent.width as usize / WIDTH as usize] += 1;
            }
        }
        assert!(
            shadow_pixels.into_iter().all(|count| count >= 16),
            "{shadow_pixels:?}"
        );
    }
    unshadowed.check_errors().unwrap();
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn white_hdr_environment_conserves_dielectric_energy_at_grazing_angles() {
    const EPSILON: f32 = 0.02;
    let no_v: f32 = 0.02;
    let normal = Vec3::new((1.0 - no_v * no_v).sqrt(), 0.0, no_v);
    let mesh = Arc::new(
        MeshAsset::new(
            [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
                .map(|(x, y)| Vec3::new(x, y, 0.0))
                .to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![normal; 4]),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let target = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), target).unwrap();
    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    let camera_entity = world
        .spawn(EnvironmentMap::equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap())
        .id();
    world.spawn((
        Mesh3d(mesh),
        StandardMaterial(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                roughness: 0.05,
                ..Default::default()
            })
            .unwrap(),
        )),
        Material3d::from_wgsl(
            "fn material_color(input: MaterialInput) -> vec3f { return input.shaded_color * 0.5; }",
        )
        .unwrap(),
        GlobalTransform3d::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let viewport = ViewportRect::from_extent(target).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: Projection3d::Orthographic {
            viewport_height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, packet);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(report.world_instances(input.packet().target()), 1);
    let pixels = read_image(&gpu, &output);
    for encoded in pixels[(target.width * target.height / 2 + target.width / 2) as usize][..3]
        .iter()
        .copied()
    {
        // Undo sRGB encoding and the hook's half exposure, which preserves values above one.
        let srgb = f32::from(encoded) / 255.0;
        let radiance = 2.0 * ((srgb + 0.055) / 1.055).powf(2.4);
        assert!(
            (1.0 - EPSILON..=1.0 + EPSILON).contains(&radiance),
            "{radiance}"
        );
    }
    renderer.check_errors().unwrap();
}

fn wait_for_submission(gpu: &GpuContext, submission: wgpu::SubmissionIndex) {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
}

fn read_image(gpu: &GpuContext, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
    let texture = output.native_texture().unwrap();
    let size = texture.size();
    let row = (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_ibl_readback"),
        size: u64::from(row) * u64::from(size.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(row),
                ..Default::default()
            },
        },
        size,
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (mapped, received) = std::sync::mpsc::channel();
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        mapped.send(result).unwrap();
    });
    wait_for_submission(gpu, submission);
    received
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    slice
        .get_mapped_range()
        .unwrap()
        .chunks_exact(row as usize)
        .flat_map(|pixels| pixels[..size.width as usize * 4].chunks_exact(4))
        .map(|pixel| pixel.try_into().unwrap())
        .collect()
}
