use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shadow_feature_receives_the_native_relative_cascade_projection() {
    struct Sample {
        relative: Mat4,
        shifted: Mat4,
        reconstructed: Mat4,
    }

    struct Caster(Arc<Mutex<Vec<Sample>>>);

    impl RenderFeature3d for Caster {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: crate::FeatureFlags::CAST_SHADOWS,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterOpaque)
            }
        }

        fn prepare_shadow_cascade(
            &mut self,
            cascade: &RenderFeature3dShadowCasterView<'_>,
            _: &mut RenderFeature3dPrepare<'_, '_>,
            _board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let origin = cascade.camera.raster_origin();
            let mut samples = self.0.lock().unwrap();
            assert_eq!(cascade.cascade_index, samples.len());
            samples.push(Sample {
                relative: cascade.clip_from_origin(origin),
                shifted: cascade.clip_from_origin(origin + Vec3::new(2.0, -0.25, 0.5)),
                reconstructed: rebase_projection(cascade.clip_from_origin(Vec3::ZERO), origin),
            });
            Ok(())
        }

        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let (mut world, image, view) = oblique_cascade_scene();
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu);
    let samples = Arc::new(Mutex::new(Vec::new()));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(Caster(Arc::clone(&samples)));
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut render = |world: &World, frame, eye| {
        let packet = cascade_frame(image, view, generation, frame, eye);
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap();
        let samples = std::mem::take(&mut *samples.lock().unwrap());
        assert_eq!(samples.len(), CASCADE_COUNT);
        samples
    };
    let eye = Vec3::X * 16_777_216.0;
    let far = render(&world, 1, eye);
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: eye.as_dvec3().to_array(),
        generation: 1,
        last_delta: eye,
    });
    let near = render(&world, 2, Vec3::ZERO);
    assert!(
        far.iter()
            .any(|sample| !sample.relative.abs_diff_eq(sample.reconstructed, 1e-3))
    );
    for (far, near) in far.into_iter().zip(near) {
        assert!(far.relative.abs_diff_eq(near.relative, 1e-6));
        assert!(far.shifted.abs_diff_eq(near.shifted, 1e-6));
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn camera_layers_isolate_geometry_and_lights_with_overflowing_shadow_atlases() {
    let mut world = World::new();
    let config = ShadowConfig3d {
        cascade_resolution: 64,
        local_shadow_resolution: 32,
        ..Default::default()
    };
    world.insert_resource(config);
    let extent = Extent2d::new(128, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    let mesh = geometry::quad(Vec2::new(0.6, 1.4)).unwrap();
    for (side, layers, x, color) in [
        (0, RenderLayers::DEFAULT, -0.5, Color::rgb(1.0, 0.0, 0.0)),
        (1, RenderLayers::layer(4), 0.5, Color::rgb(0.0, 1.0, 0.0)),
    ] {
        let camera = world
            .spawn((
                crate::Camera::pbr_3d().with_render_layers(layers),
                HdrSettings::linear(),
            ))
            .id();
        let receiver = world
            .spawn((
                Mesh3d::from_mesh(Arc::clone(&mesh)),
                Transform::from_translation(Vec3::X * x),
            ))
            .id();
        let sun = world
            .spawn(DirectionalLight {
                color,
                intensity: 0.2,
                shadows_enabled: true,
            })
            .id();
        if side != 0 {
            for entity in [receiver, sun] {
                world.entity_mut(entity).insert(layers);
            }
        }
        for _ in 0..if side == 0 { 70 } else { 1 } {
            world.spawn((
                SpotLight {
                    color,
                    intensity: if side == 0 { 0.04 } else { 2.8 },
                    shadows_enabled: true,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::new(x, 0.0, 1.0)),
                layers,
            ));
        }
        let viewport = ViewportRect::new(side * 64, 0, 64, 64).unwrap();
        let mapping = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 3.0), viewport)
        .unwrap();
        views.push(ExtractedView {
            view_layers: layers.mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: mapping.into(),
            order: side as i32,
            load: if side == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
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
        assert_eq!(report.world_instances(input.packet().target()), 2);
        read_image(&gpu, &output)
    };
    let shadowed = render(&world, 1);
    world.insert_resource(ShadowConfig3d {
        local_shadow_budget: 0,
        ..config
    });
    let unshadowed = render(&world, 2);
    assert!(render(&world, 3) == unshadowed);
    world
        .entity_mut(views.as_slice()[0].camera_entity)
        .insert(crate::CameraLightingCut3d::default());
    assert!(render(&world, 4) == unshadowed);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let [a, b] = views.as_slice() else {
        unreachable!()
    };
    assert_eq!(
        pass.cascade_stats(a.id).unwrap().reasons[2],
        Some(crate::CascadeRedraw::Cut)
    );
    assert_eq!(pass.cascade_stats(b.id).unwrap().reused_cascades, [0, 0, 1]);
    assert_ne!(
        pass.csm.submitted(a.id).unwrap().depth.id.id(),
        pass.csm.submitted(b.id).unwrap().depth.id.id()
    );
    let pixel = |x: usize| 32 * 128 + x;
    let red = shadowed[pixel(16)];
    let green = shadowed[pixel(112)];
    assert!(red[0] > 100 && red[1..3] == [0, 0], "{red:?}");
    assert!(
        green[1] > 100 && green[0] == 0 && green[2] == 0,
        "{green:?}"
    );
    assert_eq!(shadowed[pixel(48)], [0, 0, 0, 255]);
    assert_eq!(shadowed[pixel(80)], [0, 0, 0, 255]);
    for (x, channel) in [(16, 0), (112, 1)] {
        assert!(shadowed[pixel(x)][channel].abs_diff(unshadowed[pixel(x)][channel]) <= 2);
    }
    renderer.check_errors().unwrap();

    capture_pixels("camera-layers", MsaaSamples::Off, extent, &shadowed);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn csm_idle_asset_plugin_preserves_textured_rows_and_retires_removed_camera() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetServer, Assets, RuntimeAssetSource, TextureRef,
        cooked::{NpakArchive, encode_npak},
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::AlphaMode,
    };
    use nara_render_core::{ViewPipelineId, gpu::RenderViewPass};
    use nara_scene::spatial::SpatialPlugin;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin)).unwrap();
    let archive = NpakArchive::from_bytes(encode_npak(&[]).unwrap()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_anonymous::<ImageAsset>()
        .unwrap();
    let texel = |alpha| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 255, 255, alpha],
        )
        .unwrap()
    };
    world.init_resource::<Assets<ImageAsset>>();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, texel(255));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: CASCADE_RESOLUTION,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::default(),
    ));
    let (_, image, mut view) = oblique_cascade_scene();
    view.camera_entity = world
        .spawn((crate::Camera::pbr_3d(), HdrSettings::linear()))
        .id();
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 13.),
        StandardMaterial::default()
            .alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .base_color_texture(TextureRef::handle(handle)),
    ));
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut previous = std::sync::Weak::new();
    for frame in 1..=8 {
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        // Exercise the idle mutable borrow even if the loader later elides it.
        world.resource_mut::<AssetServer>().dependency_graph_mut();
        match frame {
            4 => {
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .insert(handle, texel(255));
            }
            5 => {
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .insert(handle, texel(0));
            }
            7 => world.resource_mut::<ShadowConfig3d>().cascade_resolution *= 2,
            _ => {}
        }
        let input = RenderInput::capture(
            world,
            cascade_frame(image, view, generation, frame, Vec3::ZERO),
        );
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let cache = pass.csm.submitted(view.id).unwrap();
        let reason = match frame {
            1 | 7 => Some(crate::CascadeRedraw::Cold),
            5 => Some(crate::CascadeRedraw::Casters),
            _ => None,
        };
        eprintln!(
            "idle asset frame {frame}, mesh calls {}, {:?}",
            pass.scene.instances.mesh_calls, cache.stats
        );
        assert_eq!(pass.scene.instances.mesh_calls, usize::from(frame == 1));
        assert_eq!(cache.stats.reasons[2], reason);
        assert_eq!(cache.stats.reused_cascades[2], u8::from(reason.is_none()));
        assert_eq!(pixels.iter().any(|p| p[0] > 0), frame < 5);
        if frame == 7 {
            assert!(previous.upgrade().is_none());
        }
        previous = Arc::downgrade(&cache.depth);
        assert!(pass.csm.take_recycled(view.id).is_none());
    }
    let world = app.world_mut().unwrap();
    world
        .entity_mut(view.camera_entity)
        .remove::<crate::Camera>();
    assert!(world.get_entity(view.camera_entity).is_ok());
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(pipeline)
        .unwrap();
    for submitted in [false, true] {
        pass.begin_frame_extraction(world, &[], false);
        pass.finish_frame_extraction(submitted);
        assert_eq!(pass.cascade_stats(view.id).is_none(), submitted);
        assert_eq!(previous.upgrade().is_none(), submitted);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn csm_pending_write_blocks_reuse_and_abort_releases_staged_depth() {
    use nara_render_core::{ViewPipelineId, gpu::RenderViewPass};
    let (mut world, image, view) = oblique_cascade_scene();
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 13.),
    ));
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut held = None;
    for frame in 1..=4 {
        let packet = cascade_frame(image, view, generation, frame, Vec3::ZERO);
        let input = RenderInput::capture(&world, packet.clone());
        let (_output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let mut sample = pass.csm.submitted(view.id).unwrap().clone();
        let reason = match frame {
            1 => Some(crate::CascadeRedraw::Cold),
            2 => Some(crate::CascadeRedraw::Unverified),
            _ => None,
        };
        assert_eq!(sample.stats.reasons[2], reason);
        let temporal = crate::ViewTemporalContext {
            prev_world_to_clip: Mat4::IDENTITY,
            prev_relative_world_to_clip: Mat4::IDENTITY,
            prev_origin: Vec3::ZERO,
            prev_forward: Vec3::NEG_Z,
            world_origin_offset: [0.; 3],
            time_seconds: 0.,
            delta_seconds: 0.,
            frame_index: frame as u32 - 1,
            reset_geometry: false,
            reset_lighting: false,
            target: packet.temporal_target(),
            target_sequence: frame,
        };
        if frame <= 2 {
            // Reproduce the WebGPU verification window on native by holding the write token.
            let token = Arc::new(());
            sample.pending = Arc::downgrade(&token);
            pass.csm.stage(&packet, &view, temporal, sample);
            pass.csm.finish(&packet, true);
            pass.csm.take_recycled(view.id);
            held = (frame == 1).then_some(token);
        } else if frame == 3 {
            assert!(held.is_none());
            let old = Arc::downgrade(&sample.depth);
            sample.depth = Arc::new(super::super::Depth {
                view: sample.depth.view.clone(),
                layers: sample.depth.layers.clone(),
                id: Default::default(),
            });
            let temporary = Arc::downgrade(&sample.depth);
            pass.csm.stage(&packet, &view, temporal, sample);
            pass.abort_frame();
            assert!(temporary.upgrade().is_none());
            assert!(old.upgrade().is_some());
            assert!(pass.csm.take_recycled(view.id).is_none());
        }
    }
    renderer.check_errors().unwrap();
}
