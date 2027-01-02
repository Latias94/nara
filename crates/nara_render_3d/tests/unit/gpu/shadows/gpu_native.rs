use super::*;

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
    renderer.poll_gpu().unwrap();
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
    let mut previous = std::sync::Weak::<super::super::Depth>::new();
    let mut first_page = None;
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
        renderer.poll_gpu().unwrap();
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
        if frame == 1 {
            first_page = Some(cache.depth.id.id());
        } else if frame == 2 {
            // The committed page remains owned by the bank while its successor is written.
            assert!(cache.stats.final_page_allocated);
            assert_ne!(Some(cache.depth.id.id()), first_page);
            assert_eq!(previous.upgrade().unwrap().id.id(), first_page.unwrap());
        } else if frame == 3 {
            assert!(!cache.stats.final_page_allocated);
            assert_eq!(Some(cache.depth.id.id()), first_page);
        } else if frame == 7 {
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
    // An abandoned extraction retains the committed page. Publishing a new view
    // set on the same target retires the removed camera's transaction chain.
    let replacement = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world
            .spawn((crate::Camera::pbr_3d(), HdrSettings::linear()))
            .id(),
        ..view
    };
    for submitted in [false, true] {
        if submitted {
            let packet = cascade_frame(image, replacement, generation, 9, Vec3::ZERO);
            let (_, report) = renderer
                .render_to_image(world, &RenderInput::capture(world, packet))
                .unwrap();
            crate::gpu::readback::wait_for_submission(&gpu, report.submission);
            renderer.poll_gpu().unwrap();
        } else {
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(pipeline)
                .unwrap();
            pass.begin_frame_extraction(world, &[], false);
            pass.finish_frame_extraction(false);
        }
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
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
    use nara_render_core::gpu::{HistoryTransactions, HistoryVersionPoolConfig, TemporalViewId};
    let mut transactions = HistoryTransactions::new(gpu.epoch());
    let mut held = None;
    for frame in 1..=4 {
        let packet = cascade_frame(image, view, generation, frame, Vec3::ZERO);
        let input = RenderInput::capture(&world, packet.clone());
        let (_output, report) = renderer.render_to_image(&world, &input).unwrap();
        crate::gpu::readback::wait_for_submission(&gpu, report.submission);
        renderer.poll_gpu().unwrap();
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
        if frame == 4 {
            continue;
        }
        let tx = transactions
            .reserve(
                TemporalViewId {
                    epoch: gpu.epoch(),
                    source: generation,
                    target: packet.temporal_target(),
                    registration_generation: packet
                        .image_registration()
                        .map_or(0, |r| r.generation()),
                    view_id: view.id,
                },
                HistoryVersionPoolConfig { max_in_flight: 2 },
                vec![],
            )
            .unwrap();
        let handle = transactions.handle(tx).unwrap();
        if frame <= 2 {
            // Reproduce the WebGPU verification window on native by holding the write token.
            let token = Arc::new(());
            sample.pending = Arc::downgrade(&token);
            pass.csm.stage_version(handle, sample).unwrap();
            assert!(transactions.record(tx));
            assert!(transactions.submit(tx, report.ticket.ticket()));
            assert!(transactions.commit(tx, &mut pass.csm));
            assert!(transactions.retire(tx, &mut pass.csm));
            assert!(pass.csm.take_recycled(view.id).is_none());
            held = (frame == 1).then_some(token);
        } else {
            assert!(held.is_none());
            let old = Arc::downgrade(&sample.depth);
            sample.depth = Arc::new(super::super::Depth {
                view: sample.depth.view.clone(),
                layers: sample.depth.layers.clone(),
                id: Default::default(),
            });
            let temporary = Arc::downgrade(&sample.depth);
            pass.csm.stage_version(handle, sample).unwrap();
            pass.abort_frame();
            assert!(transactions.abort(tx, &mut pass.csm));
            assert!(pass.csm.staged(view.id).is_none());
            assert!(temporary.upgrade().is_some());
            assert!(transactions.retire(tx, &mut pass.csm));
            assert!(temporary.upgrade().is_none());
            assert!(old.upgrade().is_some());
            assert!(pass.csm.take_recycled(view.id).is_none());
        }
    }
    renderer.check_errors().unwrap();
}

#[cfg(feature = "shader-reflect")]
fn cascade_depth(gpu: &GpuContext, texture: &wgpu::Texture) -> [Vec<u8>; 3] {
    let side = texture.width();
    let bytes = (side * side * 4) as usize;
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("csm_depth_oracle"),
        size: (3 * bytes) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.create_command_encoder("csm_depth_oracle");
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(side * 4),
                rows_per_image: Some(side),
            },
        },
        texture.size(),
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |result| result.unwrap());
    crate::gpu::readback::wait_for_submission(gpu, submission);
    let depth: [Vec<u8>; 3] = std::array::from_fn(|i| {
        buffer
            .slice((i * bytes) as u64..((i + 1) * bytes) as u64)
            .get_mapped_range()
            .unwrap()
            .to_vec()
    });
    buffer.unmap();
    depth
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_csm_cache_gpu_anchored_wind_seasons_and_spinning_wheel() {
    use crate::{
        CascadeAction, GpuDrivenConfig, GpuDrivenMode, Material3dOptions, ShaderMaterial3d,
        ShadowMobility3d,
    };
    use CascadeAction::*;
    use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d};
    let (mut world, image, view) = oblique_cascade_scene();
    world
        .entity_mut(view.camera_entity)
        .insert(crate::Camera::pbr_3d());
    // Request directional lighting independently of the custom caster pipeline.
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(2.)).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 14.),
        StandardMaterial::default(),
        crate::NotShadowCaster,
    ));
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let config = world.resource_mut::<ShadowConfig3d>().into_inner();
    config.static_cascade_cache = true;
    config.anchored_displacement_freeze_texels = 8.;
    let tree = geometry::cuboid(Vec3::new(0.5, 1.2, 0.5)).unwrap();
    let mut grove = MultiMesh3d::from_mesh(
        tree.clone(),
        MultiMesh3dInstances::new(
            (0..3)
                .map(|i| MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(-0.6, 0., -3. - 5. * i as f32)),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    )
    .with_shadow_proxy(tree);
    grove.displacement_margin = 0.28;
    let shader = ShaderMaterial3d::from_wgsl_with_options(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let x = 0.05 * input.wind_direction_speed.z + 0.02 * input.time_seconds;
            return VertexDisplacement(vec3f(x, 0.0, 0.0), input.world_normal, input.world_tangent);
        }",
        Material3dOptions {
            vertex_bounds_padding: 0.28,
            ..Default::default()
        },
    )
    .unwrap();
    world.spawn((grove, shader, ShadowMobility3d::anchored_displacement(0.28)));
    let set_weather = |world: &mut World, season, speed, seconds| {
        let mut env = EnvironmentFrame3d::from_cyclic_phase(season);
        env.wind.speed = speed;
        env.wind_phase = WindPhase3d::at_time(&env.wind, seconds);
        world.insert_resource(EnvironmentHistory3d::new(env));
    };
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    eprintln!("CSM vegetation adapter {:?}", gpu.adapter().get_info());
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = nara_render_core::ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0;
    let mut render = |world: &mut World| {
        spatial.run(world);
        frame += 1;
        let packet = cascade_frame(image, view, generation, frame, Vec3::ZERO);
        let input = RenderInput::capture(world, packet);
        let (_, report) = renderer.render_to_image(world, &input).unwrap();
        crate::gpu::readback::wait_for_submission(&gpu, report.submission);
        renderer.poll_gpu().unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let cache = pass
            .csm
            .submitted(view.id)
            .expect("visible PBR receiver requests CSM");
        let survival = pass
            .readback_shadow_cull_survival(&gpu, view.target, view.id)
            .unwrap();
        let (roster, first_tail_write) = pass.driven.csm_roster(view.target, view.id);
        if (7..=10).contains(&frame) {
            // Every spin and the departure change the wheel AABB. A full upload, a
            // skipped write or an offset inside the immutable forest all fail here.
            let stride = size_of::<crate::gpu::gpu_driven::ShadowInstanceBounds>() as u64;
            assert!(first_tail_write.is_some_and(|offset| offset / stride == 3));
        }
        let identity = (roster.generation, roster.dynamic_start, roster.bounds.len());
        let depth = cascade_depth(&gpu, cache.depth.view.texture());
        eprintln!(
            "frame {frame} {:?} {identity:?} survivors {survival:?}",
            cache.stats.actions
        );
        (cache.stats, depth, survival, identity)
    };
    set_weather(&mut world, 1., 0., 0.);
    let (cold, neutral, survivors, _) = render(&mut world);
    assert_eq!(cold.wind_frozen_candidates, [0, 0, 3]);
    assert_eq!(cold.proxy_candidates, [0, 0, 3]);
    assert!(survivors.iter().all(|&n| n > 0));
    assert!(neutral.iter().all(|layer| layer.iter().any(|&b| b != 0)));
    set_weather(&mut world, 1., 4., 3.);
    let (warm, live, _, _) = render(&mut world);
    assert_eq!(warm.actions, [CopyThenDynamic, ReuseFinal, ReuseFinal]);
    assert!(live[0] != neutral[0] && live[1] == neutral[1] && live[2] == neutral[2]);
    let (mid, updated, _, _) = render(&mut world);
    assert_eq!(mid.actions[1], CopyThenDynamic);
    assert!(updated[1] != neutral[1]);
    // Force a fresh C2 raster at another wind phase. A cache hit alone cannot prove neutrality.
    set_weather(&mut world, 3., 4., 3.);
    let (winter, redrawn, _, _) = render(&mut world);
    assert_eq!(
        winter.static_reasons,
        [Some(crate::CascadeRedraw::Casters); 3]
    );
    assert_eq!(winter.actions[2], RedrawStaticThenCopy);
    assert!(redrawn[2] == neutral[2] && redrawn[0] != neutral[0]);
    let wheel = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.55, 1., 11.)).unwrap()),
            Transform::from_translation(Vec3::new(0.7, 0., -8.)),
            ShadowMobility3d::Dynamic,
        ))
        .id();
    let (enter, occupied, _, _) = render(&mut world);
    assert_eq!(enter.actions, [CopyThenDynamic; 3]);
    assert!(occupied[2] != neutral[2]);
    let (_, _, _, identity) = render(&mut world);
    assert_eq!((identity.1, identity.2), (3, 4));
    for angle in [0.2, 0.5, 0.8] {
        world.get_mut::<Transform>(wheel).unwrap().rotation = Quat::from_rotation_z(angle);
        let (spin, depth, _, next) = render(&mut world);
        assert_eq!(spin.actions, [CopyThenDynamic; 3]);
        assert!(depth[2] != occupied[2]);
        assert_eq!(identity, next);
    }
    world.get_mut::<Transform>(wheel).unwrap().translation.x = 100.;
    let (exit, cleared, survivors, after) = render(&mut world);
    assert_eq!(identity, after);
    assert_eq!(
        exit.actions,
        [CopyThenDynamic, CopyThenDynamic, CopyStaticOnly]
    );
    assert_eq!(survivors[2], 0);
    assert!(cleared[2] == neutral[2]);
    assert_eq!(render(&mut world).0.actions[2], ReuseFinal);
    world
        .resource_mut::<ShadowConfig3d>()
        .anchored_displacement_freeze_texels = 0.;
    let (disabled, unfrozen, _, _) = render(&mut world);
    assert_eq!(disabled.wind_frozen_candidates, [0; 3]);
    assert!(unfrozen[2] != neutral[2]);
    assert_eq!(render(&mut world).0.actions, [CopyThenDynamic; 3]);
    // Direct vertices have no per-slot wind bit. They must stay live even when
    // the displacement would otherwise fit comfortably inside the threshold.
    world
        .resource_mut::<ShadowConfig3d>()
        .anchored_displacement_freeze_texels = 8.;
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let (direct, depth, survivors, _) = render(&mut world);
    assert_eq!(direct.wind_frozen_candidates, [0; 3]);
    assert_eq!(survivors, [0; 3]);
    assert!(direct.direct_spans[2] > 0);
    assert!(depth[2] == unfrozen[2]);
    assert_eq!(render(&mut world).0.actions[2], CopyThenDynamic);
    renderer.check_errors().unwrap();
}

#[cfg(feature = "shader-reflect")]
mod depth_regressions {
    use super::*;
    use crate::{
        CascadeAction, CascadeRedraw, CascadeStats, GpuDrivenConfig, GpuDrivenMode,
        Material3dOptions, ShaderMaterial3d, ShadowMobility3d,
    };
    use nara_render_core::ViewPipelineId;
    use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d};

    struct Fixture {
        world: World,
        image: RenderImagePacket,
        view: ExtractedView,
        gpu: GpuContext,
        renderer: Renderer,
        generation: RenderFrameSourceGeneration,
        frame: u64,
        spatial: Schedule,
        projection: CameraProjection,
    }

    impl Fixture {
        fn new() -> Self {
            let (mut world, image, view) = oblique_cascade_scene();
            world
                .entity_mut(view.camera_entity)
                .insert(crate::Camera::pbr_3d());
            world.spawn((
                Mesh3d::from_mesh(geometry::quad(Vec2::splat(2.)).unwrap()),
                StandardMaterial::default(),
                Transform::from_translation(Vec3::NEG_Z * 14.),
                crate::NotShadowCaster,
            ));
            world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
            let config = world.resource_mut::<ShadowConfig3d>().into_inner();
            config.static_cascade_cache = true;
            config.anchored_displacement_freeze_texels = 8.;
            let gpu = GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .unwrap();
            let mut renderer = Renderer::new(gpu.clone());
            renderer
                .passes_mut()
                .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
                .unwrap();
            let mut spatial = Schedule::default();
            spatial.add_systems(propagate_spatial);
            Self {
                world,
                image,
                view,
                gpu,
                renderer,
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame: 0,
                spatial,
                projection: CASCADE_PROJECTION,
            }
        }

        fn submit(&mut self, eye: Vec3) -> [u32; 3] {
            self.spatial.run(&mut self.world);
            self.frame += 1;
            let mut views = ExtractedViews::default();
            views.push(ExtractedView {
                mapping: self
                    .projection
                    .view_mapping(Mat4::from_translation(eye), self.view.viewport)
                    .unwrap()
                    .into(),
                ..self.view
            });
            let packet =
                build_image_render_frame_packet(self.generation, self.frame, &views, self.image)
                    .unwrap()
                    .unwrap();
            let input = RenderInput::capture(&self.world, packet);
            let (_, report) = self.renderer.render_to_image(&self.world, &input).unwrap();
            crate::gpu::readback::wait_for_submission(&self.gpu, report.submission);
            self.renderer.poll_gpu().unwrap();
            self.renderer.check_errors().unwrap();
            self.renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                .unwrap()
                .readback_shadow_cull_survival(&self.gpu, self.view.target, self.view.id)
                .unwrap()
        }

        fn render(&mut self, eye: Vec3) -> (CascadeStats, [Vec<u8>; 3], [u32; 3]) {
            let counts = self.submit(eye);
            let pass = self
                .renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                .unwrap();
            let cache = pass.csm.submitted(self.view.id).unwrap();
            (
                cache.stats,
                cascade_depth(&self.gpu, cache.depth.view.texture()),
                counts,
            )
        }

        fn pass(&mut self) -> &mut Gpu3dPass {
            self.renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                .unwrap()
        }

        fn weather(&mut self, phase: f32, speed: f32) {
            let mut env = EnvironmentFrame3d::from_cyclic_phase(phase);
            env.wind.speed = speed;
            self.world.insert_resource(EnvironmentHistory3d::new(env));
        }
    }

    fn caster() -> (Mesh3d, Transform) {
        (
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.6, 1., 0.6)).unwrap()),
            Transform::from_translation(Vec3::new(-0.6, 0., -13.)),
        )
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn static_custom_wind_depth_matches_direct_indirect_and_disabled_freeze() {
        let mut f = Fixture::new();
        let shader = ShaderMaterial3d::from_wgsl_with_options(r"
            fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
                return VertexDisplacement(vec3f(0.1 * input.wind_direction_speed.z, 0., 0.), input.world_normal, input.world_tangent);
            }", Material3dOptions { vertex_bounds_padding: 0.5, ..Default::default() }).unwrap();
        f.world.spawn((caster(), shader, ShadowMobility3d::Static));
        f.weather(1., 4.);
        let (stats, indirect, counts) = f.render(Vec3::ZERO);
        assert_eq!(counts[2], 1);
        assert_eq!(stats.static_candidates, [1; 3]);
        assert_eq!(stats.wind_frozen_candidates, [0; 3]);
        f.world
            .resource_mut::<ShadowConfig3d>()
            .anchored_displacement_freeze_texels = 0.;
        let (_, disabled, counts) = f.render(Vec3::ZERO);
        assert_eq!(counts[2], 1);
        assert!(indirect == disabled);
        f.world
            .insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
        let (stats, direct, counts) = f.render(Vec3::ZERO);
        assert!(stats.direct_spans[2] > 0);
        assert_eq!(counts, [0; 3]);
        assert!(direct == indirect);
        f.weather(2., 0.);
        assert!(f.render(Vec3::ZERO).1[2] != direct[2]);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn frozen_mesh_keeps_same_entity_dynamic_multimesh_and_disabled_csm_clears_survival() {
        let mut f = Fixture::new();
        let mut multi = MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::splat(0.5)).unwrap(),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::X * 1.3),
                ..Default::default()
            }])
            .unwrap(),
        );
        multi.max_distance = Some(30.);
        f.world.spawn((
            caster(),
            multi,
            ShadowMobility3d::anchored_displacement(0.01),
        ));
        let (stats, cold, counts) = f.render(Vec3::ZERO);
        assert_eq!(stats.wind_frozen_candidates[2], 1);
        assert_eq!(stats.dynamic_candidates[2], 1);
        assert_eq!(counts[2], 2);
        let (stats, warm, counts) = f.render(Vec3::ZERO);
        assert_eq!(stats.actions[2], CascadeAction::CopyThenDynamic);
        assert_eq!(counts[2], 1);
        assert!(warm[2] == cold[2]);
        f.world
            .query::<&mut DirectionalLight>()
            .single_mut(&mut f.world)
            .unwrap()
            .shadows_enabled = false;
        assert_eq!(f.submit(Vec3::ZERO), [0; 3]);
        f.world
            .query::<&mut DirectionalLight>()
            .single_mut(&mut f.world)
            .unwrap()
            .shadows_enabled = true;
        f.world
            .insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
        assert!(f.render(Vec3::ZERO).1[2] == cold[2]);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn live_shadow_promotion_replaces_pending_far_depth() {
        use crate::Shader3dAsset;
        use nara_asset::{Assets, allocate_anonymous_handle};
        let mut f = Fixture::new();
        let handle = allocate_anonymous_handle().unwrap();
        let shader = |x: f32| {
            let source = format!(
                r"
                fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {{
                    return VertexDisplacement(vec3f({x:.2}, 0., 0.), input.world_normal, input.world_tangent);
                }}"
            );
            let options = Material3dOptions {
                vertex_bounds_padding: 0.5,
                ..Default::default()
            };
            Shader3dAsset::from_compiled(
                nara_pbr_shader::compile_material_3d(&source, None, options).unwrap(),
            )
        };
        let mut assets = Assets::default();
        assets.insert(handle, shader(0.));
        let material = ShaderMaterial3d::from_live_asset(handle, &assets).unwrap();
        f.world.insert_resource(assets);
        f.world.spawn((
            caster(),
            material,
            ShadowMobility3d::anchored_displacement(0.1),
        ));
        let (stats, original, _) = f.render(Vec3::ZERO);
        assert_eq!(stats.wind_frozen_candidates[2], 1);
        assert!(original[2].iter().any(|&b| b != 0));
        assert_eq!(f.render(Vec3::ZERO).0.actions[2], CascadeAction::ReuseFinal);
        struct Redraw(std::sync::mpsc::Sender<()>);
        impl std::task::Wake for Redraw {
            fn wake(self: Arc<Self>) {
                let _ = self.0.send(());
            }
        }
        let (send, ready) = std::sync::mpsc::channel();
        f.pass()
            .set_redraw_waker(Some(Arc::new(Redraw(send)).into()));
        f.world
            .resource_mut::<Assets<Shader3dAsset>>()
            .insert(handle, shader(0.45));
        let (pending, old, _) = f.render(Vec3::ZERO);
        assert_eq!(pending.static_reasons[2], Some(CascadeRedraw::Casters));
        assert!(old[2] == original[2]);
        let pass = f.pass();
        assert!(pass.gpu.as_ref().unwrap().pipelines.replacement_pending());
        let revision = pass.scene.instances.static_caster_revision;
        // Let the actual replacement job wake the host. The first frame after
        // validation must already have the new silhouette with unchanged ECS inputs.
        ready
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("shadow pipeline did not wake the host");
        let (stats, promoted, _) = f.render(Vec3::ZERO);
        assert_eq!(f.pass().scene.instances.static_caster_revision, revision);
        assert!(
            !f.pass()
                .gpu
                .as_ref()
                .unwrap()
                .pipelines
                .replacement_pending()
        );
        assert_eq!(stats.static_reasons[2], Some(CascadeRedraw::Casters));
        assert!(promoted[2] != old[2]);
        assert!(promoted[2].iter().any(|&b| b != 0));
        let (next, reused, _) = f.render(Vec3::ZERO);
        assert_eq!(next.actions[2], CascadeAction::ReuseFinal);
        assert!(reused[2] == promoted[2]);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn seasonal_transition_reuses_identical_far_depth_after_camera_walk() {
        use nara_asset::model::{AlphaMode, MeshAsset, MeshAttributes};
        use nara_world_3d::{ProceduralTree3d, TreeParams, TreeSpecies3d};
        let mut f = Fixture::new();
        f.projection = CameraProjection::Orthographic {
            zoom: 1.,
            height: 16.,
            near: 0.25,
            far: 96.,
        };
        let species = TreeSpecies3d::Oak;
        let mut params = TreeParams::from_species(species, 7);
        params.phenology = Some(species.phenology());
        let tree = ProceduralTree3d::generate(&params).unwrap();
        let mut shader =
            ShaderMaterial3d::from_cooked(&ProceduralTree3d::wind_sway_shader().unwrap());
        shader
            .set_uniform_bytes(
                tree.wind_sway_material()
                    .unwrap()
                    .uniform_data()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        // A single leaf card with its cluster centered on the transition threshold.
        let mesh = MeshAsset::new(
            vec![
                Vec3::new(-6., -6., 0.),
                Vec3::new(6., -6., 0.),
                Vec3::new(6., 6., 0.),
                Vec3::new(-6., 6., 0.),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
                tex_coords_1: Some(vec![Vec2::new(1640.25, 2.25); 4]),
                ..Default::default()
            },
        )
        .unwrap();
        f.world.spawn((
            Mesh3d::from_mesh(Arc::new(mesh)),
            Transform::from_translation(Vec3::NEG_Z * 80.),
            StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.42 }),
            shader,
            ShadowMobility3d::anchored_displacement(0.1),
        ));
        f.weather(2.5, 0.);
        let (stats, transition, _) = f.render(Vec3::ZERO);
        assert_eq!(stats.wind_frozen_candidates[2], 1);
        let eye = Vec3::X * 0.5;
        let (walk, cached, _) = f.render(eye);
        assert_eq!(walk.actions[2], CascadeAction::ReuseFinal);
        assert!(cached[2] == transition[2]);
        // Change only an unrelated environmental key, retaining the same frozen grid.
        let mut env = EnvironmentFrame3d::from_cyclic_phase(2.5);
        env.wind.speed = 0.;
        env.temperature_c += 1.;
        f.world.insert_resource(EnvironmentHistory3d::new(env));
        let (forced, redrawn, _) = f.render(eye);
        assert_eq!(forced.static_reasons[2], Some(CascadeRedraw::Casters));
        assert_eq!(forced.actions[2], CascadeAction::RedrawStaticThenCopy);
        assert!(redrawn[2] == cached[2]);
        f.weather(1., 0.);
        let (_, summer, _) = f.render(eye);
        let occupied = |depth: &[u8]| {
            depth
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| **pixel != [0; 4])
                .count()
        };
        assert!(occupied(&cached[2]) > 0 && occupied(&cached[2]) < occupied(&summer[2]));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn telephoto_shadow_near_distance_gpu_sharper_shadows_and_clean_near_cutoff() {
    let mut world = World::new();
    let base_config = ShadowConfig3d {
        cascade_resolution: 64,
        shadow_distance: 52.0,
        shadow_near_distance: 0.0,
        softness: 0.0,
        static_cascade_cache: true,
        ..Default::default()
    };
    world.insert_resource(base_config);
    world.spawn(crate::AmbientLight {
        color: Color::BLACK,
        intensity: 0.0,
    });
    let camera_entity = world
        .spawn((crate::Camera::pbr_3d(), HdrSettings::linear()))
        .id();

    // Light angled downward and forward (-Z): illuminates +Z receiver quads while keeping
    // casters above the camera sightline to y = 0.
    let light_rotation = Quat::from_rotation_x(-0.55);
    let toward_light = -(light_rotation * Vec3::NEG_Z);
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.0,
            shadows_enabled: true,
        },
        Transform {
            rotation: light_rotation,
            ..Default::default()
        },
    ));

    let matte = StandardMaterial::default().roughness(1.0).metallic(0.0);

    // 1) Foreground receiver at z = -10.3 (depth = 10.0m, < shadow_near_distance = 20.0),
    // placed in the left half of the 256x128 viewport (ndc.x = -0.5 -> x = -2.76m).
    let fg_center = Vec3::new(-2.76, 0.0, -10.3);
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(3.2, 2.4)).unwrap()),
        Transform::from_translation(fg_center),
        matte.clone(),
        crate::NotShadowCaster,
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.2, 0.8, 0.4)).unwrap()),
        Transform::from_translation(fg_center + toward_light * 2.0),
        matte.clone(),
    ));

    // 2) Tabletop receiver at z = -24.3 (depth = 24.0m, inside [20.0, 52.0]),
    // placed in the right half of the viewport (ndc.x = +0.5 -> x = +6.51m).
    let board_center = Vec3::new(6.51, 0.0, -24.3);
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(9.0, 6.0)).unwrap()),
        Transform::from_translation(board_center),
        matte.clone(),
        crate::NotShadowCaster,
    ));
    // Two narrow bars separated by a 0.65m gap centered at board_center (resolution target):
    // at resolution = 64, Cascade 2 texels (~0.75m) alias the gap, while Cascade 0 (~0.28m)
    // resolves both bars and the bright lit slit between them.
    for dx in [-0.65_f32, 0.65_f32] {
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.65, 2.2, 0.4)).unwrap()),
            Transform::from_translation(board_center + Vec3::X * dx + toward_light * 4.0),
            matte.clone(),
        ));
    }

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);

    let extent = Extent2d::new(256, 128).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let proj = CameraProjection::Perspective {
        fov_y: 30.0_f32.to_radians(),
        near: 0.3,
        far: Some(120.0),
    };
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera_entity,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(view);

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = nara_render_core::ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let mut render = |world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        crate::gpu::readback::wait_for_submission(&gpu, report.submission);
        renderer.poll_gpu().unwrap();
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        (read_image(&gpu, &output), stats)
    };

    let luma = |pixels: &[[u8; 4]], x: usize, y: usize| pixels[y * 256 + x][0];

    let (baseline_px, baseline_stats) = render(&world, 1);
    assert_eq!(
        baseline_stats.static_reasons,
        [Some(crate::CascadeRedraw::Cold); 3]
    );

    // Switch shadow_near_distance from 0.0 -> 20.0; static cache must invalidate via Settings.
    world.insert_resource(base_config.with_shadow_near_distance(20.0));
    let (compressed_px, compressed_stats) = render(&world, 2);
    assert_eq!(
        compressed_stats.static_reasons,
        [Some(crate::CascadeRedraw::Settings); 3]
    );

    // 1) Near foreground receiver (depth = 10m < 20m):
    //    - Baseline (near = 0.0): shadowed at center (64, 64), lit at side (38, 64).
    //    - Compressed (near = 20.0): cleanly unshadowed (1.0 visibility) at (64, 64).
    let fg_lit_base = luma(&baseline_px, 38, 64);
    let fg_center_base = luma(&baseline_px, 64, 64);
    let fg_lit_comp = luma(&compressed_px, 38, 64);
    let fg_center_comp = luma(&compressed_px, 64, 64);
    assert!(
        fg_lit_base > 100 && fg_center_base < fg_lit_base / 2,
        "expected foreground shadowed at near=0: lit={fg_lit_base}, center={fg_center_base}"
    );
    assert!(
        fg_lit_comp > 100 && fg_center_comp.abs_diff(fg_lit_comp) <= 2,
        "expected foreground cleanly unshadowed at near=20: lit={fg_lit_comp}, center={fg_center_comp}"
    );

    // 2) Tabletop receiver (depth = 24m inside [20m, 52m]):
    //    Check the lit reference at (156, 64), both bar shadows around x = 186 and x = 198,
    //    and the bright slit between them at x = 192.
    let board_lit = luma(&compressed_px, 156, 64);
    assert!(board_lit > 100, "expected lit tabletop: {board_lit}");
    let row_slice = |pixels: &[[u8; 4]], x0: usize, x1: usize| -> Vec<u8> {
        (x0..=x1).map(|x| luma(pixels, x, 64)).collect()
    };
    let left_bar_min_comp = *row_slice(&compressed_px, 182, 189).iter().min().unwrap();
    let right_bar_min_comp = *row_slice(&compressed_px, 195, 202).iter().min().unwrap();
    let gap_peak_comp = *row_slice(&compressed_px, 190, 194).iter().max().unwrap();

    assert!(
        left_bar_min_comp < board_lit / 2 && right_bar_min_comp < board_lit / 2,
        "expected both tabletop bars to cast solid shadows at near=20: lit={board_lit}, left={left_bar_min_comp}, right={right_bar_min_comp}"
    );
    assert!(
        u16::from(gap_peak_comp) > u16::from(board_lit) * 3 / 4,
        "expected bright resolved slit between bars at near=20: lit={board_lit}, gap={gap_peak_comp}"
    );

    // Measure bar-gap modulation depth: compressed Cascade 0 must resolve the slit much better
    // than baseline Cascade 2 (or baseline fails to resolve the slit cleanly).
    let left_bar_min_base = *row_slice(&baseline_px, 182, 189).iter().min().unwrap();
    let right_bar_min_base = *row_slice(&baseline_px, 195, 202).iter().min().unwrap();
    let gap_peak_base = *row_slice(&baseline_px, 190, 194).iter().max().unwrap();
    let base_slit_contrast =
        i32::from(gap_peak_base) - i32::from(left_bar_min_base.max(right_bar_min_base));
    let comp_slit_contrast =
        i32::from(gap_peak_comp) - i32::from(left_bar_min_comp.max(right_bar_min_comp));
    assert!(
        comp_slit_contrast > base_slit_contrast + 20,
        "expected measurably sharper tabletop shadow resolution with shadow_near_distance=20: \
         comp_contrast={comp_slit_contrast} (gap={gap_peak_comp}, bars={left_bar_min_comp}/{right_bar_min_comp}) \
         vs base_contrast={base_slit_contrast} (gap={gap_peak_base}, bars={left_bar_min_base}/{right_bar_min_base})"
    );

    renderer.check_errors().unwrap();
}
