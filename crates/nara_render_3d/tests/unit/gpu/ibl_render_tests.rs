use std::{cell::RefCell, rc::Rc, sync::Arc};

use nara_asset::model::{
    AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
};
use nara_core::{Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderViewId, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, RenderPassContext, RenderViewPass, Renderer, ViewGraph,
        WgpuRenderError, post_process::HdrSettings,
    },
};
use nara_scene::spatial::{GlobalTransform, Transform, propagate_spatial, register_spatial};

#[cfg(feature = "shader-reflect")]
use crate::ShaderMaterial3d;
use crate::{
    Camera, CameraProjection, DirectionalLight, EnvironmentMap, EnvironmentSettings3d, Gpu3dPass,
    Mesh3d, PointLight, StandardMaterial, geometry,
    gpu::{
        readback::{read_image, wait_for_submission},
        schedule::{ATLAS, IBL_BAKE, OPAQUE, TRANSPARENT},
    },
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn two_camera_targets_share_one_ibl_bake_and_one_sampled_local_shadow_atlas() {
    #[derive(Default)]
    struct Recorded {
        bakes: Vec<RenderViewId>,
        atlas_owners: Vec<RenderViewId>,
        atlas_reads: Vec<(RenderViewId, nara_render_core::gpu::ViewStepId)>,
    }

    struct Probe {
        pass: Gpu3dPass,
        recorded: Rc<RefCell<Recorded>>,
        atlas: Option<wgpu::Texture>,
    }

    impl RenderViewPass for Probe {
        fn prepare_device(&mut self, gpu: &GpuContext) {
            self.pass.prepare_device(gpu);
        }

        fn begin_frame(&mut self, world: &World, frames: &[&RenderFramePacket]) {
            self.pass.begin_frame(world, frames);
        }

        fn begin_target(&mut self, target: nara_render_core::RenderFrameTarget) {
            self.pass.begin_target(target);
        }

        fn abort_frame(&mut self) {
            self.pass.abort_frame();
        }

        fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
            self.pass.finish_unpresented_target(frame, submitted);
        }

        fn presentation_hook(
            &mut self,
        ) -> Option<&mut dyn nara_render_core::gpu::RenderPresentationHook> {
            self.pass.presentation_hook()
        }

        fn extract(
            &mut self,
            world: &World,
            frame: &RenderFramePacket,
            has_consumer: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
        ) {
            self.atlas = None;
            self.pass.extract(world, frame, has_consumer);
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
            step: nara_render_core::gpu::ViewStepId,
            pass: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            if step == ATLAS {
                self.recorded.borrow_mut().atlas_owners.push(view.id);
                self.atlas = pass
                    .write(crate::gpu::schedule::texture::ATLAS)?
                    .texture
                    .cloned();
            } else if matches!(step, OPAQUE | TRANSPARENT) {
                assert!(self.atlas.is_some());
                assert_eq!(
                    pass.read(crate::gpu::schedule::texture::ATLAS)?.texture,
                    self.atlas.as_ref()
                );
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
    let material = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.65, 0.65, 0.65),
            ..Default::default()
        })
        .unwrap(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(10.0)).unwrap()),
        material.clone(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.9, 1.6, 0.9)).unwrap()),
        material.clone(),
        Transform::from_translation(Vec3::Y * 0.8),
    ));
    let mut transparent = material.0.inline_asset().unwrap().descriptor().clone();
    transparent.alpha_mode = AlphaMode::Blend(nara_asset::BlendMode::Premultiplied);
    transparent.base_color.a = 0.2;
    let glass = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.4)).unwrap()),
            StandardMaterial::from_asset(Arc::new(Material3dAsset::new(transparent).unwrap())),
            Transform::from_translation(Vec3::new(1.5, 0.5, 0.0)),
        ))
        .id();
    let light = world
        .spawn((
            PointLight {
                range: 12.0,
                intensity: 55.0,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(-2.3, 2.8, -0.9)),
        ))
        .id();
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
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
            let camera_to_world = Transform {
                rotation: Quat::from_rotation_arc(Vec3::NEG_Z, -eye.normalize()),
                ..Transform::from_translation(eye)
            }
            .matrix();
            let mapping = CameraProjection::default()
                .view_mapping(camera_to_world, viewport)
                .unwrap()
                .into();
            let id = RenderViewId::try_acquire().unwrap();
            let camera = world.spawn(HdrSettings::linear()).id();
            if order == 0 {
                owners.push(id);
            }
            views.push(ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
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
            nara_render_core::ViewPipelineId::RENDER_3D,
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
            .insert(EnvironmentMap::try_equirectangular(2, 1, vec![[0.05; 3]; 2]).unwrap());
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
    // A fade unique to one view must not split its atlas for a non-caster.
    let mut fades = nara_render_data_3d::ViewOcclusionFades3d::default();
    fades.set_view_fade(owners[0], glass, 0.5);
    fades.set_view_policy(
        owners[0],
        nara_render_data_3d::OcclusionFadeViewPolicy {
            affect_shadows: true,
            ..Default::default()
        },
    );
    world.insert_resource(fades);
    let warm = renderer.render_frame(&world, &frame, &[]).unwrap();
    assert!(recorded.borrow().bakes.is_empty());
    assert_eq!(recorded.borrow().atlas_owners, owners);
    assert_eq!(warm.report.work.issued_texture_write_calls, 0);
    drop(warm);
    world.remove_resource::<nara_render_data_3d::ViewOcclusionFades3d>();

    world.get_mut::<PointLight>(light).unwrap().shadows_enabled = false;
    let mut unshadowed = Renderer::new(gpu.clone());
    unshadowed
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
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
        let mut transition_pixels = [0; 2];
        for (index, (&shadow, &light)) in shadowed.iter().zip(&lit).enumerate() {
            let view = index % extent.width as usize / WIDTH as usize;
            let strength = light[0].saturating_sub(shadow[0]);
            if strength >= 16 {
                shadow_pixels[view] += 1;
                if u16::from(shadow[0]) * 2 > u16::from(light[0]) {
                    transition_pixels[view] += 1;
                }
            }
        }
        assert!(
            shadow_pixels.into_iter().all(|count| count >= 16),
            "{shadow_pixels:?}"
        );
        assert!(
            transition_pixels.into_iter().all(|count| count >= 8),
            "{transition_pixels:?}"
        );
    }
    unshadowed.check_errors().unwrap();
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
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
    let camera_entity = world
        .spawn((
            EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap(),
            HdrSettings::linear(),
        ))
        .id();
    world.spawn((
        Mesh3d::from_mesh(mesh),
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                roughness: 0.05,
                ..Default::default()
            })
            .unwrap(),
        )),
        ShaderMaterial3d::from_wgsl(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color * 0.5; }",
        )
        .unwrap(),
        GlobalTransform::IDENTITY,
        nara_scene::spatial::InheritedVisibility::VISIBLE,
    ));
    let viewport = ViewportRect::from_extent(target).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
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
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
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

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn image_environment_supplies_the_sky_and_ibl_for_every_slot_kind() {
    use nara_asset::{
        AssetProductRef, AssetServer, AssetSlot, Assets,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };

    let mut world = World::new();
    let camera = world.spawn((HdrSettings::linear(), Camera::pbr_3d())).id();
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        StandardMaterial::from_asset(
            Material3dAsset::new(Material3dDescriptor {
                metallic: 1.0,
                roughness: 0.05,
                ..Default::default()
            })
            .unwrap(),
        ),
    ));
    let reference =
        AssetProductRef::primary("ed887534-027e-4735-a0ff-871c4aeefab1".parse().unwrap());
    let environment = ImageAsset::new(
        ImageExtent::new(8, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        [0, 0, 255, 255].repeat(32),
    )
    .unwrap();
    let mut server = AssetServer::default();
    let handle = server.reserve_product(reference).unwrap();
    let mut assets = Assets::default();
    assets.insert(handle, environment.clone());
    world.insert_resource(server);
    world.insert_resource(assets);

    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        order: 0,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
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
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for (frame, (name, slot)) in [
        ("inline", AssetSlot::inline(environment)),
        ("product", AssetSlot::Product(reference)),
        ("handle", AssetSlot::Handle(handle)),
    ]
    .into_iter()
    .enumerate()
    {
        world
            .entity_mut(camera)
            .insert(EnvironmentMap::from_image(slot));
        let packet = build_image_render_frame_packet(generation, frame as u64, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
            let path =
                std::path::PathBuf::from(directory).join(format!("image-environment-{name}.png"));
            nara_render_host::write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(&pixels),
            )
            .unwrap();
        }
        for pixel in [pixels[0], pixels[16 * 32 + 16]] {
            assert!(
                pixel[2] > 200 && pixel[0] < 10 && pixel[1] < 10,
                "{name}: {pixel:?}"
            );
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn environment_settings_rotate_and_scale_the_sky_and_mirror_without_rebaking() {
    let mut world = World::new();
    let faces = [
        [0.0; 3],
        [0.0; 3],
        [0.0; 3],
        [0.0; 3],
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
    ];
    let camera = world
        .spawn((
            HdrSettings::linear(),
            Camera::pbr_3d(),
            EnvironmentMap::try_cubemap(4, faces.map(|color| vec![color; 16])).unwrap(),
        ))
        .id();
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(1.0)).unwrap()),
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                metallic: 1.0,
                roughness: 0.05,
                ..Default::default()
            })
            .unwrap(),
        )),
    ));
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut render = |world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        if frame > 1 {
            assert_eq!(report.work.issued_texture_write_calls, 0);
        }
        let pixels = read_image(&gpu, &output);
        [pixels[0], pixels[16 * 32 + 16]]
    };
    let [sky, mirror] = render(&world, 1);
    assert!(sky[2] > 200 && sky[0] < 10, "{sky:?}");
    assert!(mirror[0] > 200 && mirror[2] < 10, "{mirror:?}");

    world.entity_mut(camera).insert(EnvironmentSettings3d {
        intensity: 0.25,
        rotation_y: std::f32::consts::PI,
    });
    let [sky, mirror] = render(&world, 2);
    assert!((100..170).contains(&sky[0]) && sky[2] < 10, "{sky:?}");
    assert!(
        (100..170).contains(&mirror[2]) && mirror[0] < 10,
        "{mirror:?}"
    );

    world.entity_mut(camera).insert(Camera {
        pipeline: nara_render_data::CameraPipeline::Pbr3d(nara_render_data::Pbr3dCameraConfig {
            exposure: 2.0,
            ..Default::default()
        }),
        ..Camera::pbr_3d()
    });
    let [sky, mirror] = render(&world, 3);
    assert!(sky[0] > 200 && mirror[2] > 200, "{sky:?} {mirror:?}");
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn distance_height_and_sun_fog_render_in_linear_light_without_steady_allocations() {
    use crate::{Fog3d, FogMode3d};
    use nara_render_core::gpu::WgpuImageOutput;
    use nara_scene::components::Fog3dSource;

    let mut world = World::new();
    let camera = world
        .spawn((
            HdrSettings::linear(),
            Fog3dSource {
                mode: "linear".into(),
                color: Color::rgb(1.0, 0.0, 0.0),
                start: 0.0,
                end: 4.0,
                ..Default::default()
            },
        ))
        .id();
    let sun = world
        .spawn((
            DirectionalLight::default(),
            Transform {
                rotation: Quat::from_rotation_y(std::f32::consts::PI),
                ..Transform::IDENTITY
            },
        ))
        .id();
    let quad = world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::splat(2.0)).unwrap()),
            ShaderMaterial3d::from_wgsl(
                "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0); }",
            )
            .unwrap(),
        ))
        .id();
    crate::authored::hydrate(&mut world);
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);

    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.0,
        far: 20.0,
    };
    let view = RenderViewId::try_acquire().unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let draw = |renderer: &mut Renderer, world: &World, eye, frame| {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: view,
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: projection
                .view_mapping(Mat4::from_translation(eye), viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap()
    };
    let sample = |output: &WgpuImageOutput| {
        let pixel = read_image(&gpu, output)[36];
        assert_eq!(pixel[3], 255);
        pixel[..3]
            .iter()
            .map(|&value| {
                let srgb = f32::from(value) / 255.0;
                if srgb <= 0.04045 {
                    srgb / 12.92
                } else {
                    ((srgb + 0.055) / 1.055).powf(2.4)
                }
            })
            .collect::<Vec<_>>()
    };
    let expect = |actual: f32, expected: f32| {
        assert!((actual - expected).abs() < 0.012, "{actual} != {expected}")
    };
    let (near, _) = draw(&mut renderer, &world, Vec3::Z, 1);
    expect(sample(&near)[0], 0.25);
    drop(near);
    let (far, _) = draw(&mut renderer, &world, Vec3::Z * 3.0, 2);
    expect(sample(&far)[0], 0.75);
    drop(far);
    world.entity_mut(camera).remove::<Fog3dSource>();
    crate::authored::hydrate(&mut world);
    assert!(world.get::<Fog3d>(camera).is_none());

    for (frame, mode, optical_depth) in [
        (3, FogMode3d::Exponential { density: 0.25 }, 0.75_f32),
        (4, FogMode3d::ExponentialSquared { density: 0.25 }, 0.5625),
    ] {
        world.entity_mut(camera).insert(Fog3d {
            mode,
            color: Color::rgb(1.0, 0.0, 0.0),
            ..Default::default()
        });
        let (output, _) = draw(&mut renderer, &world, Vec3::Z * 3.0, frame);
        expect(sample(&output)[0], 1.0 - (-optical_depth).exp());
    }

    world.entity_mut(camera).insert(Fog3d {
        mode: FogMode3d::Linear {
            start: 0.0,
            end: 4.0,
        },
        color: Color::rgb(1.0, 0.0, 0.0),
        height_falloff: 0.5,
        sun_scattering: Color::rgb(0.0, 1.0, 0.0),
        ..Default::default()
    });
    let (ground, _) = draw(&mut renderer, &world, Vec3::Z * 3.0, 5);
    let ground_color = sample(&ground);
    expect(ground_color[0], 0.75);
    expect(ground_color[1], ground_color[0]);
    drop(ground);
    world.get_mut::<Transform>(quad).unwrap().translation.y = 4.0;
    world.entity_mut(sun).despawn();
    spatial.run(&mut world);
    let eye = Vec3::new(0.0, 4.0, 3.0);
    for frame in 6..15 {
        let (output, report) = draw(&mut renderer, &world, eye, frame);
        if frame == 6 {
            let high = sample(&output);
            expect(high[0], 0.75 * (-1.9375_f32).exp());
            expect(high[1], 0.0);
        } else {
            wait_for_submission(&gpu, report.submission);
            assert_eq!(report.work.created_buffer_calls, 0, "frame {frame}");
            assert_eq!(report.work.created_texture_calls, 0, "frame {frame}");
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn imported_material_layers_and_uv1_transform_change_pixels_and_preserve_mask_coverage() {
    use nara_asset::{
        AssetProductRef, AssetServer, Assets,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        model::{ShadingModel3d, TextureBinding3d, TextureUvSet, UvTransform2d},
    };
    use nara_render_core::gpu::GpuDeviceRequirements;

    use crate::{AmbientLight, ProceduralSky, ReflectionProbe3d, Skybox};

    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    let camera = world.spawn(HdrSettings::linear()).id();
    let sun = world
        .spawn((DirectionalLight::default(), GlobalTransform::IDENTITY))
        .id();
    let uv0 = [Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO];
    let mesh = |normal| {
        Mesh3d::from_mesh(Arc::new(
            MeshAsset::new(
                vec![
                    Vec3::new(-1.0, -1.0, 0.0),
                    Vec3::new(1.0, -1.0, 0.0),
                    Vec3::new(1.0, 1.0, 0.0),
                    Vec3::new(-1.0, 1.0, 0.0),
                ],
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes {
                    normals: Some(vec![normal; 4]),
                    tex_coords_0: Some(uv0.to_vec()),
                    tex_coords_1: Some(uv0.map(|uv| Vec2::ONE - uv).to_vec()),
                    ..Default::default()
                },
            )
            .unwrap(),
        ))
    };
    let quad = world.spawn((mesh(Vec3::Z), GlobalTransform::IDENTITY)).id();
    let mut put_image = |id, extent, pixels: Vec<u8>| {
        let mut key = [0; 32];
        key[15] = 1;
        key[31] = id;
        let reference = AssetProductRef::from_bytes(key).unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<ImageAsset>(reference)
            .unwrap();
        world.resource_mut::<Assets<ImageAsset>>().insert(
            handle,
            ImageAsset::new(extent, ImageFormat::Rgba8, ImageColorSpace::Linear, pixels).unwrap(),
        );
        TextureBinding3d {
            texture: (reference).into(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        }
    };
    let albedo = put_image(
        1,
        ImageExtent::new(2, 2),
        [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 0],
        ]
        .concat(),
    );
    let factors = put_image(2, ImageExtent::new(1, 1), vec![160, 140, 0, 230]);
    let coat_normal = put_image(3, ImageExtent::new(1, 1), vec![250, 128, 156, 255]);

    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_sampled_textures_per_shader_stage: 15,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let mut frame_index = 0;
    let mut render = |world: &mut World, descriptor| {
        // Run each material through the same codec as the Baozi-generated archive products.
        let cooked = Material3dAsset::new(descriptor)
            .unwrap()
            .encode_cooked()
            .unwrap();
        let material = Material3dAsset::from_cooked(&cooked).unwrap();
        world
            .entity_mut(quad)
            .insert(StandardMaterial::from_asset(Arc::new(material)));
        frame_index += 1;
        let packet = build_image_render_frame_packet(generation, frame_index, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 1);
        (read_image(&gpu, &output), report.work)
    };

    let unlit = Material3dDescriptor {
        shading_model: ShadingModel3d::Unlit,
        base_color_texture: Some(TextureBinding3d {
            uv_set: TextureUvSet::Uv1,
            uv_transform: UvTransform2d {
                rotation: std::f32::consts::FRAC_PI_2,
                offset: Vec2::Y,
                ..Default::default()
            },
            ..albedo
        }),
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        ..Default::default()
    };
    let (pixels, _) = render(&mut world, unlit.clone());
    assert_eq!(
        [pixels[9], pixels[14], pixels[49], pixels[54]],
        [
            [0, 255, 0, 255],
            [0, 0, 0, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
        ]
    );
    // With a +Z normal the projection is XY, independent of UV1. The masked
    // texel must be discarded by both depth and color passes.
    world.entity_mut(quad).insert(crate::DetailLayer3d {
        triplanar_scale: 0.5,
        ..Default::default()
    });
    let mut projected = unlit.clone();
    projected.base_color_texture.as_mut().unwrap().uv_transform = UvTransform2d {
        offset: Vec2::splat(0.5),
        ..UvTransform2d::IDENTITY
    };
    let (projected, _) = render(&mut world, projected);
    assert_eq!(
        [projected[9], projected[14], projected[49], projected[54]],
        [
            [0, 0, 255, 255],
            [0, 0, 0, 255],
            [255, 0, 0, 255],
            [0, 255, 0, 255]
        ]
    );
    let flat = render(&mut world, Material3dDescriptor::default()).0;
    let mapped = render(
        &mut world,
        Material3dDescriptor {
            normal_texture: Some(coat_normal.clone()),
            ..Default::default()
        },
    )
    .0;
    assert!(mapped[36][0].saturating_add(12) < flat[36][0]);
    world.entity_mut(quad).remove::<crate::DetailLayer3d>();
    world.get_mut::<DirectionalLight>(sun).unwrap().intensity = 0.0;
    assert_eq!(render(&mut world, unlit).0, pixels);
    world.get_mut::<DirectionalLight>(sun).unwrap().intensity = 1.0;

    let black = Material3dDescriptor {
        base_color: Color::BLACK,
        ..Default::default()
    };
    let (base, _) = render(&mut world, black.clone());
    let coat = Material3dDescriptor {
        clearcoat_factor: 1.0,
        clearcoat_roughness: 0.9,
        clearcoat_texture: Some(factors.clone()),
        clearcoat_roughness_texture: Some(factors.clone()),
        ..black.clone()
    };
    let (gloss, _) = render(&mut world, coat.clone());
    assert!(
        gloss[36][0].saturating_sub(base[36][0]) >= 25,
        "{:?} -> {:?}",
        base[36],
        gloss[36]
    );
    let (tilted, _) = render(
        &mut world,
        Material3dDescriptor {
            clearcoat_normal_texture: Some(coat_normal),
            ..coat
        },
    );
    assert!(
        gloss[36][0].saturating_sub(tilted[36][0]) >= 25,
        "{:?} -> {:?}",
        gloss[36],
        tilted[36]
    );

    world
        .entity_mut(quad)
        .insert(mesh(Vec3::new(0.96, 0.0, 0.28)));
    let (base, _) = render(&mut world, black.clone());
    let cloth = Material3dDescriptor {
        sheen_color: nara_core::LinearRgb::new(0.8, 0.04, 0.02),
        sheen_roughness: 0.72,
        sheen_roughness_texture: Some(factors),
        ..black
    };
    let (soft, _) = render(&mut world, cloth.clone());
    assert!(
        soft[36][0].saturating_sub(base[36][0]) >= 25 && soft[36][0] > soft[36][1],
        "{:?} -> {:?}",
        base[36],
        soft[36]
    );
    for _ in 0..8 {
        let (_, work) = render(&mut world, cloth.clone());
        assert_eq!(work.created_buffer_calls, 0);
        assert_eq!(work.created_texture_calls, 0);
    }

    let white = Material3dDescriptor::default();
    let fabric = Material3dDescriptor {
        sheen_color: nara_core::LinearRgb::new(1.0, 0.0, 0.0),
        sheen_roughness: 1.0,
        ..white.clone()
    };
    let direct_base = render(&mut world, white.clone()).0[36];
    let direct_sheen = render(&mut world, fabric.clone()).0[36];
    assert!(
        direct_base[1] > direct_sheen[1] + 3,
        "{direct_base:?} -> {direct_sheen:?}"
    );

    world
        .entity_mut(quad)
        .insert(mesh(Vec3::new(0.99_f32.sqrt(), 0.0, 0.1)));
    let grazing = render(
        &mut world,
        Material3dDescriptor {
            base_color: Color::BLACK,
            metallic: 1.0,
            sheen_color: nara_core::LinearRgb::new(1.0, 0.0, 0.0),
            sheen_roughness: 0.07,
            ..white.clone()
        },
    )
    .0[36];
    // Red encodes approximately 0.084 linear radiance for the grazing Smith lobe.
    assert!((75..=89).contains(&grazing[0]), "{grazing:?}");
    assert_eq!(&grazing[1..3], &[0, 0]);
    world
        .entity_mut(quad)
        .insert(mesh(Vec3::new(0.96, 0.0, 0.28)));
    world.despawn(sun);
    let ambient = world
        .spawn(AmbientLight {
            intensity: 0.4,
            ..Default::default()
        })
        .id();
    let ambient_base = render(&mut world, white.clone()).0[36];
    let ambient_pixels = render(&mut world, fabric.clone()).0;
    let ambient_sheen = ambient_pixels[36];
    assert!(ambient_base[0] > 128);
    assert!(
        ambient_base[0].abs_diff(ambient_sheen[0]) <= 1
            && ambient_base[1].saturating_sub(ambient_sheen[1]) >= 12
            && ambient_sheen[1] == ambient_sheen[2],
        "ambient-only sheen: {ambient_base:?} -> {ambient_sheen:?}"
    );

    let blue = Color::rgb(0.0, 0.0, 1.25);
    let blue_environment =
        EnvironmentMap::try_equirectangular(2, 1, vec![[blue.r, blue.g, blue.b]; 2]).unwrap();
    let probe = world
        .spawn((
            ReflectionProbe3d::new(blue_environment.clone(), Vec3::splat(0.3)),
            GlobalTransform::IDENTITY,
        ))
        .id();
    let probe_pixels = render(&mut world, fabric.clone()).0;
    // The middle texel is inside the box. Its right neighbor is outside the box
    // but within the clustering sphere.
    assert_eq!(
        probe_pixels[37], ambient_pixels[37],
        "outside probe coverage"
    );
    world.despawn(probe);

    let skybox = |sky| Skybox {
        procedural: Some(ProceduralSky {
            zenith: sky,
            horizon: sky,
            ground: sky,
        }),
        ..Default::default()
    };
    world.entity_mut(camera).insert(skybox(blue));
    let procedural = render(&mut world, fabric.clone()).0[36];
    world
        .entity_mut(camera)
        .remove::<Skybox>()
        .insert(blue_environment);
    let baked = render(&mut world, fabric.clone()).0[36];
    for (source, pixel) in [
        ("probe", probe_pixels[36]),
        ("procedural", procedural),
        ("baked", baked),
    ] {
        assert!(
            pixel[0].abs_diff(ambient_sheen[0]) <= 1 && pixel[2] > ambient_sheen[2] + 3,
            "{source} with ambient sheen: {ambient_sheen:?} -> {pixel:?}"
        );
    }

    world.despawn(ambient);
    world
        .entity_mut(camera)
        .remove::<EnvironmentMap>()
        .insert(skybox(Color::rgb(0.4, 0.4, 0.4)));
    let sky_base = render(&mut world, white).0[36];
    let sky_sheen = render(&mut world, fabric).0[36];
    assert!(
        sky_sheen[0] > sky_sheen[1] + 10 && sky_base[1] > sky_sheen[1] + 3,
        "{sky_base:?} -> {sky_sheen:?}"
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dense_and_sparse_morphs_match_baked_geometry_in_depth_color_and_shadows() {
    use nara_asset::model::{MeshMorphTarget, MorphDelta3d, VertexSkin};
    use nara_scene::spatial::{ChildOf, MorphWeights3d};

    let cube = geometry::cuboid(Vec3::ONE).unwrap();
    let indices: Vec<_> = cube.indices().iter().collect();
    let mut attributes = cube.attributes().clone();
    attributes.skin = Some(vec![
        VertexSkin {
            joints: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0]
        };
        cube.positions().len()
    ]);
    let top: Vec<_> = cube
        .positions()
        .iter()
        .enumerate()
        .filter_map(|(index, point)| (point.y > 0.0).then_some(index as u32))
        .collect();
    let sparse = |value| MorphDelta3d::Sparse {
        indices: top.clone(),
        values: vec![value; top.len()],
    };
    let base_positions: Vec<_> = cube
        .positions()
        .iter()
        .map(|&point| point + Vec3::X * 8.0)
        .collect();
    let morph = MeshAsset::new(base_positions, indices.clone(), attributes.clone())
        .unwrap()
        .with_morph_targets(
            vec![
                MeshMorphTarget {
                    positions: Some(MorphDelta3d::Dense(vec![
                        Vec3::NEG_X * 8.0;
                        cube.positions().len()
                    ])),
                    ..Default::default()
                },
                MeshMorphTarget {
                    positions: Some(sparse(Vec3::Y)),
                    normals: Some(sparse(Vec3::Z * 0.25)),
                    tangents: Some(sparse(Vec3::Y * 0.25)),
                },
            ],
            vec![1.0, 0.0],
        )
        .unwrap();
    let mut positions = cube.positions().to_vec();
    for index in top.into_iter().map(|index| index as usize) {
        positions[index] += Vec3::Y * 0.5;
        let normal = &mut attributes.normals.as_mut().unwrap()[index];
        *normal = (*normal + Vec3::Z * 0.125).normalize();
        let tangent = &mut attributes.tangents.as_mut().unwrap()[index];
        *tangent = (tangent.truncate() + Vec3::Y * 0.125)
            .normalize()
            .extend(tangent.w);
    }
    let baked = Mesh3d::from_mesh(Arc::new(
        MeshAsset::new(positions, indices, attributes).unwrap(),
    ));

    let mut world = World::new();
    let camera = world.spawn(HdrSettings::linear()).id();
    let parent = world
        .spawn(MorphWeights3d {
            weights: vec![1.0, 0.5],
        })
        .id();
    let extra = Mesh3d::from_mesh(Arc::new(morph.clone()));
    let caster = world
        .spawn((
            Mesh3d::from_mesh(Arc::new(morph)),
            crate::SkinnedMesh::new(vec![Mat4::from_translation(Vec3::Y * 0.25)]).unwrap(),
            Transform::from_translation(Vec3::Y),
            crate::model_scene::ModelMorphWeights(parent),
            ChildOf(parent),
        ))
        .id();
    let original = Mesh3d::from_mesh(geometry::plane(Vec2::splat(8.0)).unwrap());
    let floor = world.spawn(original.clone()).id();
    let light = world
        .spawn((
            DirectionalLight {
                shadows_enabled: true,
                ..Default::default()
            },
            Transform {
                rotation: Quat::from_rotation_x(-0.95),
                ..Default::default()
            },
        ))
        .id();
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);

    let extent = Extent2d::new(96, 96).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let eye = Vec3::new(3.0, 4.0, 6.0);
    let pose = nara_core::camera::rh::view::look_to_mat4(eye, -eye.normalize(), Vec3::Y).inverse();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 6.0,
            near: 0.1,
            far: 20.0,
        }
        .view_mapping(pose, viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 2);
        (read_image(&gpu, &output), report.work)
    };
    let (morphed, initial) = render(&mut renderer, &world, 1);
    assert!(initial.static_morph_uploaded_bytes > 0);
    for frame in 2..=9 {
        let (_, work) = render(&mut renderer, &world, frame);
        assert_eq!(work.static_morph_uploaded_bytes, 0);
        assert_eq!(work.created_buffer_calls, 0);
        assert_eq!(work.created_texture_calls, 0);
    }
    // Replace the floor with a distinct asset generation to force a layout change.
    world.entity_mut(floor).insert(extra);
    let (_, expanded) = render(&mut renderer, &world, 10);
    assert_eq!(
        expanded.static_morph_uploaded_bytes,
        initial.static_morph_uploaded_bytes
    );
    world.entity_mut(floor).insert(original);
    let (repacked, shrunk) = render(&mut renderer, &world, 11);
    assert_eq!(shrunk.static_morph_uploaded_bytes, 0);
    assert!(repacked == morphed);
    world.entity_mut(caster).insert(baked);
    let (baked_pixels, _) = render(&mut renderer, &world, 12);
    let mismatches = morphed
        .iter()
        .zip(&baked_pixels)
        .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 2))
        .count();
    assert!(
        mismatches <= 12,
        "{mismatches} pixels differ between morphed and baked geometry"
    );
    world
        .get_mut::<DirectionalLight>(light)
        .unwrap()
        .shadows_enabled = false;
    let (lit, _) = render(&mut renderer, &world, 13);
    let shadow = lit
        .iter()
        .zip(&baked_pixels)
        .filter(|(lit, shaded)| lit[0].saturating_sub(shaded[0]) > 16)
        .count();
    assert!(
        shadow >= 16,
        "expected a visible caster shadow, found {shadow} pixels"
    );
    let transition = lit
        .iter()
        .zip(&baked_pixels)
        .filter(|(lit, shaded)| shaded[0] > 0 && lit[0].saturating_sub(shaded[0]) > 8)
        .count();
    assert!(
        transition >= 8,
        "expected a graded shadow edge, found {transition} intermediate pixels"
    );
    renderer.check_errors().unwrap();
}
