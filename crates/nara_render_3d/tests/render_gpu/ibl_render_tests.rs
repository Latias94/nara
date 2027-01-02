use std::{cell::RefCell, rc::Rc, sync::Arc};

use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderViewId, ViewLoadOp, ViewportRect,
    gpu::{
        GpuContext, RenderPassContext, RenderViewPass, Renderer, ViewGraph, WgpuRenderError,
        post_process::HdrSettings,
    },
};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use crate::common::{read_image, wait_for_submission};
#[cfg(feature = "shader-reflect")]
use nara_render_3d::ShaderMaterial3d;
use nara_render_3d::{
    CameraProjection, EnvironmentMap, Gpu3dPass, Mesh3d, PointLight, StandardMaterial, geometry,
};
use nara_render_core::gpu::{GraphResourceKey, ViewStepId};

const ATLAS: ViewStepId = ViewStepId::new("atlas");
const IBL_BAKE: ViewStepId = ViewStepId::new("ibl_bake");
const OPAQUE: ViewStepId = ViewStepId::new("opaque");
const TRANSPARENT: ViewStepId = ViewStepId::new("transparent");
const SHADOW_ATLAS: GraphResourceKey = GraphResourceKey::new("nara.3d", "3d.local_shadow_atlas");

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
                self.atlas = pass.write(SHADOW_ATLAS)?.texture.cloned();
            } else if matches!(step, OPAQUE | TRANSPARENT) {
                assert!(self.atlas.is_some());
                assert_eq!(pass.read(SHADOW_ATLAS)?.texture, self.atlas.as_ref());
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

    let gpu = crate::request_gpu();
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
fn distance_height_and_sun_fog_render_in_linear_light_without_steady_allocations() {
    use nara_core::Mat4;
    use nara_render_3d::{DirectionalLight, Fog3d, FogMode3d};
    use nara_render_core::gpu::WgpuImageOutput;
    use nara_render_core::{build_image_render_frame_packet, gpu::RenderInput};
    use nara_scene::components::Fog3dSource;

    let mut app = nara_app::App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        nara_scene::spatial::SpatialPlugin,
        nara_render_3d::Render3dCorePlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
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
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();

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
    let gpu = crate::request_gpu();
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
    let (near, _) = draw(&mut renderer, world, Vec3::Z, 1);
    expect(sample(&near)[0], 0.25);
    drop(near);
    let (far, _) = draw(&mut renderer, world, Vec3::Z * 3.0, 2);
    expect(sample(&far)[0], 0.75);
    drop(far);
    world.entity_mut(camera).remove::<Fog3dSource>();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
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
        let (output, _) = draw(&mut renderer, world, Vec3::Z * 3.0, frame);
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
    let (ground, _) = draw(&mut renderer, world, Vec3::Z * 3.0, 5);
    let ground_color = sample(&ground);
    expect(ground_color[0], 0.75);
    expect(ground_color[1], ground_color[0]);
    drop(ground);
    world.get_mut::<Transform>(quad).unwrap().translation.y = 4.0;
    world.entity_mut(sun).despawn();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let eye = Vec3::new(0.0, 4.0, 3.0);
    for frame in 6..15 {
        let (output, report) = draw(&mut renderer, world, eye, frame);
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
