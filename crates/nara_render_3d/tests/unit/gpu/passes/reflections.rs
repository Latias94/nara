use crate::camera::CameraProjection;
use crate::gpu::ibl::EnvironmentMap;
use bytemuck::Zeroable;
use nara_core::{BoundingSphere, Mat4, Vec3};
use nara_ecs::{Disabled, Entity, Schedule, World};
use nara_render_core::ViewportRect;
use nara_render_data::RenderLayers;
use nara_render_data_3d::{ReflectionCapture3d, ReflectionCaptureMode};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{
        ChildOf, GlobalTransform, OriginExempt, Transform, propagate_spatial, register_spatial,
    },
};

use super::{
    Environments, IblCache, IblRenderer, Probe, ProbeBufferLayout, ProbeCapture, ProbeHeader,
    ProbeImage, ReflectionExtractor, ReflectionProbe3d, ReflectionProbeData,
};

#[test]
fn pbr_probe_buffers_match_host_sizes() {
    let module = nara_shader_build::wgsl::parse_wgsl(nara_pbr_shader::builtin::PBR()).unwrap();
    for (name, bytes) in [
        ("ProbeData", size_of::<ProbeBufferLayout>()),
        ("ProbeHeader", size_of::<ProbeHeader>()),
        ("ReflectionProbeData", size_of::<ReflectionProbeData>()),
    ] {
        let (_, ty) = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some(name))
            .unwrap();
        let naga::TypeInner::Struct { span, .. } = ty.inner else {
            panic!("{name} must be a buffer struct");
        };
        assert_eq!(span as usize, bytes, "{name}");
    }
}

#[test]
fn probe_capture_orders_by_priority_size_and_entity_and_skips_singular_boxes() {
    let mut world = World::new();
    register_spatial(&mut world);
    let environment = EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap();
    for (x, extent, priority, scale) in [
        (-2.0, 1.5, 0, Vec3::ONE),
        (-1.0, 1.0, 0, Vec3::ONE),
        (0.0, 1.0, 0, Vec3::ONE),
        (1.0, 2.0, 1, Vec3::ONE),
        (2.0, 0.5, -1, Vec3::ONE),
        (3.0, 1.0, 2, Vec3::new(0.0, 1.0, 1.0)),
    ] {
        let mut probe = ReflectionProbe3d::new(environment.clone(), Vec3::splat(extent));
        probe.priority = priority;
        let layers = if x == 2.0 {
            RenderLayers::layer(2)
        } else {
            RenderLayers::DEFAULT
        };
        world.spawn((
            probe,
            layers,
            Transform {
                translation: Vec3::X * x,
                scale,
                ..Default::default()
            },
        ));
    }
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);

    let mapping = CameraProjection::default()
        .view_mapping(
            Mat4::from_translation(Vec3::Z * 6.0),
            ViewportRect::new(0, 0, 64, 64).unwrap(),
        )
        .unwrap();
    let frustum = crate::gpu::batch::RelativeViewCull::new(
        crate::gpu::scene::ViewGeometry::new(mapping).unwrap(),
        ViewportRect::new(0, 0, 64, 64).unwrap(),
        None,
        None,
    )
    .unwrap();
    let mut probes = Vec::new();
    ReflectionExtractor::default().capture(
        &world,
        [
            (1, RenderLayers::DEFAULT, frustum),
            (2, RenderLayers::layer(2), frustum),
        ]
        .into_iter(),
        &mut probes,
    );
    assert_eq!(
        probes
            .iter()
            .map(|probe| (probe.bounds().0.x, probe.views()))
            .collect::<Vec<_>>(),
        [(1.0, 1), (-1.0, 1), (0.0, 1), (-2.0, 1), (2.0, 2)],
    );
}

#[test]
fn only_the_first_view_schedules_shared_bakes_and_camera_capacity_is_mandatory() {
    let [first, second] =
        std::array::from_fn(|_| nara_render_core::RenderViewId::try_acquire().unwrap());
    let map = EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap();
    let camera = |_| map.radiance().map(super::IblSource::Hdr);
    let views = [first, second];
    let shared = Environments::admit(&views, &[], camera, 1, None);
    let renderer = IblRenderer::default();
    for ibl in [None, Some(&renderer)] {
        assert!(shared.needs_bake(first, ibl, camera).unwrap());
        assert!(!shared.needs_bake(second, ibl, camera).unwrap());
    }
    assert_eq!(shared.sources(camera).count(), 1);
    let full = Environments::admit(&views, &[], camera, 0, None);
    assert!(matches!(
        full.needs_bake(first, None, camera),
        Err(super::WgpuRenderError::Capacity(_))
    ));
}

#[test]
fn admitted_probes_keep_their_sources_and_captures_after_extraction_changes() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let capture = ProbeCapture::new(
        &world,
        entity,
        Vec3::X * 2.0,
        Some(&ReflectionCapture3d::new(
            ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 },
        )),
    )
    .unwrap();
    let static_image = |value| {
        let map = EnvironmentMap::try_equirectangular(2, 1, vec![[value; 3]; 2]).unwrap();
        ProbeImage::Hdr(map.radiance().unwrap().clone())
    };
    let probe = |x, image| Probe {
        data: ReflectionProbeData::zeroed(),
        bounds: BoundingSphere::new(Vec3::X * x, 1.0).unwrap(),
        image,
    };
    let mut extracted = vec![
        probe(1.0, static_image(1.0)),
        probe(2.0, ProbeImage::Capture(capture)),
        probe(3.0, static_image(2.0)),
    ];
    let expected_source = extracted[0].key();
    let environments = Environments::admit(&[], &extracted, |_| None, 2, None);
    extracted.swap_remove(0);
    drop(extracted);

    assert_eq!(
        environments
            .probes()
            .map(|probe| probe.bounds().0.x)
            .collect::<Vec<_>>(),
        [1.0, 2.0],
    );
    assert!(
        environments
            .sources(|_| None)
            .map(|source| source.key())
            .eq([expected_source.clone()])
    );
    assert!(environments.captures().eq([capture.request()]));
    let mut planned = IblRenderer::planned_captures(None, environments.probes());
    let (request, origin, faces) = planned.next().unwrap();
    assert!(request == capture.request());
    assert_eq!(origin, Vec3::X * 2.0);
    assert_eq!(faces, 0..1);
    assert!(planned.next().is_none());
    let cache = IblCache::default();
    assert!(
        environments
            .ready_probes(&cache)
            .map(Probe::key)
            .eq([expected_source])
    );
}

fn extracted_probe(extractor: &mut ReflectionExtractor, world: &World, entity: Entity) -> Probe {
    let origin = world.get::<GlobalTransform>(entity).unwrap().translation();
    let mapping = CameraProjection::default()
        .view_mapping(
            Mat4::from_translation(origin + Vec3::Z * 6.0),
            ViewportRect::new(0, 0, 64, 64).unwrap(),
        )
        .unwrap();
    let frustum = crate::gpu::batch::RelativeViewCull::new(
        crate::gpu::scene::ViewGeometry::new(mapping).unwrap(),
        ViewportRect::new(0, 0, 64, 64).unwrap(),
        None,
        None,
    )
    .unwrap();
    let mut probes = Vec::new();
    extractor.capture(
        world,
        [(1, RenderLayers::DEFAULT, frustum)].into_iter(),
        &mut probes,
    );
    probes
        .into_iter()
        .find(|probe| probe.capture_request().is_some_and(|r| r.key().1 == entity))
        .unwrap()
}

#[test]
fn dynamic_probe_positions_and_parallax_follow_their_origin_domain() {
    let mut world = World::new();
    register_spatial(&mut world);
    let relay = world.spawn((OriginExempt, Disabled)).id();
    let origin = Vec3::new(5.25, -2.0, 1.5);
    let settings =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 });
    let probes = [false, true].map(|exempt| {
        let mut probe = world.spawn((
            ReflectionProbe3d::dynamic(Vec3::ONE, settings),
            Transform::from_translation(origin),
        ));
        if exempt {
            probe.insert(ChildOf(relay));
        }
        probe.id()
    });
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let mut extractor = ReflectionExtractor::default();
    let captured = probes.map(|entity| {
        extracted_probe(&mut extractor, &world, entity)
            .capture_request()
            .unwrap()
            .absolute_origin()
    });
    assert_eq!(captured, [origin.as_dvec3().to_array(); 2]);

    let movement = Vec3::new(0.5, -0.25, 0.125);
    for (index, offset) in [Vec3::new(64.0, -32.0, 16.0), Vec3::new(-16.0, 32.0, 64.0)]
        .into_iter()
        .enumerate()
    {
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: offset.as_dvec3().to_array(),
            generation: index as u64 + 1,
            ..Default::default()
        });
        let locked_local = [origin - offset, origin];
        let movement = movement * index as f32;
        for (entity, local) in probes.into_iter().zip(locked_local) {
            world.get_mut::<Transform>(entity).unwrap().translation = local + movement;
        }
        spatial.run(&mut world);

        for ((entity, captured), local) in probes.into_iter().zip(captured).zip(locked_local) {
            let probe = extracted_probe(&mut extractor, &world, entity);
            let capture = probe.dynamic_capture().unwrap();
            assert_eq!(probe.bounds().0, local + movement);
            assert_eq!(capture.local_origin(captured), local);
            assert_eq!(
                capture.request().absolute_origin(),
                (origin + movement).as_dvec3().to_array(),
            );
            let data = probe.captured_data(3, capture, captured);
            assert_eq!(data.array_layer[0], 3);
            assert_eq!(
                data.world_to_box.map(|column| column[3]),
                (-movement).to_array()
            );
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn capture_cache_restarts_both_modes_on_a_domain_change_and_retries() {
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, build_image_render_frame_packet,
        gpu::{
            GpuContext, GpuFrameResources, RenderPassContext, RenderTargetView, WgpuNativeWorkStats,
        },
    };

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let target = RenderTarget::Image(image);
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target,
        order: 0,
        viewport,
        mapping: CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(nara_core::Color::BLACK),
    });
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        RenderImagePacket::new(image, extent).unwrap(),
    )
    .unwrap()
    .unwrap();
    let descriptor = crate::gpu::ibl::radiance_descriptor();
    let radiance = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("reflection cache test radiance"),
        size: descriptor.size,
        mip_level_count: descriptor.mip_level_count,
        sample_count: descriptor.sample_count,
        dimension: descriptor.dimension,
        format: descriptor.format,
        usage: descriptor.usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let mut resources = GpuFrameResources::new(&gpu);
    resources.begin_frame(gpu.epoch());
    let mut work = WgpuNativeWorkStats::default();
    let output_view = output.create_view(&Default::default());
    let mut context = RenderPassContext::new(
        &gpu,
        &mut encoder,
        RenderTargetView {
            view: &output_view,
            extent,
            format,
        },
        &frame,
        &mut work,
        &mut resources,
    );

    let mut world = World::new();
    let relay = world.spawn((OriginExempt, Disabled)).id();
    let origin = Vec3::new(2.0, 3.0, 4.0);
    let [realtime, on_demand] = [
        ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 },
        ReflectionCaptureMode::OnDemand,
    ]
    .map(|mode| {
        let mut settings = ReflectionCapture3d::new(mode);
        settings.resolution = 16;
        world
            .spawn((
                ReflectionProbe3d::dynamic(Vec3::ONE, settings),
                ChildOf(relay),
            ))
            .id()
    });
    let request = |world: &World, entity| {
        ProbeCapture::new(
            world,
            entity,
            origin,
            world.get::<ReflectionCapture3d>(entity),
        )
        .unwrap()
    };
    let mut extractor = ReflectionExtractor::default();
    let mut cache = IblCache::default();
    extractor.capture_domains.sync(&world, Some(&mut cache));
    cache.begin_frame();
    let realtime_key = request(&world, realtime).request().key();
    let pending = cache
        .prepare_capture(&mut context, request(&world, realtime).request())
        .unwrap();
    assert_eq!(pending.faces, 0..1);
    drop(pending);
    let completed = cache
        .prepare_capture(&mut context, request(&world, on_demand).request())
        .unwrap();
    let on_demand_key = completed.request.key();
    assert_eq!(completed.faces, 0..6);
    cache
        .finish_capture(&mut context, &completed, &radiance)
        .unwrap();
    cache
        .restore_capture(&mut context, on_demand_key, &Default::default())
        .unwrap();
    cache.submitted(&frame);

    let basis = WorldOriginOffset3d {
        accumulated_offset: [64.0, -32.0, 16.0],
        generation: 1,
        ..Default::default()
    };
    world.insert_resource(basis);
    extractor.capture_domains.sync(&world, Some(&mut cache));
    cache.begin_frame();
    let capture = request(&world, realtime);
    let (locked, faces) = IblCache::plan_capture(Some(&cache), capture.request()).unwrap();
    assert_eq!(faces, 1..2);
    assert_eq!(capture.local_origin(locked.absolute_origin()), origin);
    let capture = request(&world, on_demand);
    assert!(IblCache::plan_capture(Some(&cache), capture.request()).is_none());
    let (_, completed_origin) = cache.capture_slot(on_demand_key).unwrap();
    assert_eq!(capture.local_origin(completed_origin), origin);

    for entity in [realtime, on_demand] {
        world.entity_mut(entity).insert(Disabled);
    }
    world.entity_mut(relay).remove::<OriginExempt>();
    extractor.capture_domains.sync(&world, Some(&mut cache));
    assert!(!cache.has_pending_capture(realtime_key));
    assert!(cache.capture_slot(on_demand_key).is_none());
    assert!(!cache.has_capture(on_demand_key));
    for (entity, expected_faces) in [(realtime, 0..1), (on_demand, 0..6)] {
        let capture = request(&world, entity);
        let (planned, faces) = IblCache::plan_capture(Some(&cache), capture.request()).unwrap();
        assert_eq!(faces, expected_faces);
        assert_eq!(planned.absolute_origin(), basis.local_to_world_f64(origin));
        let retry = cache
            .prepare_capture(&mut context, capture.request())
            .unwrap();
        assert_eq!(retry.faces, expected_faces);
    }
    cache.discard(target, None);
    extractor.capture_domains.sync(&world, Some(&mut cache));
    cache.begin_frame();
    let retry = cache
        .prepare_capture(&mut context, request(&world, on_demand).request())
        .unwrap();
    assert_eq!(retry.faces, 0..6);
    cache
        .finish_capture(&mut context, &retry, &radiance)
        .unwrap();
    cache.submitted(&frame);
    assert!(cache.has_capture(on_demand_key));
    assert!(IblCache::plan_capture(Some(&cache), retry.request).is_none());

    let normal_completed_origin = retry.request.absolute_origin();
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [80.0, -48.0, 8.0],
        generation: 2,
        ..Default::default()
    });
    extractor.capture_domains.sync(&world, Some(&mut cache));
    let shifted_origin = origin - Vec3::new(16.0, -16.0, -8.0);
    let capture = ProbeCapture::new(
        &world,
        on_demand,
        shifted_origin,
        world.get::<ReflectionCapture3d>(on_demand),
    )
    .unwrap();
    assert_eq!(capture.request().absolute_origin(), normal_completed_origin);
    assert_eq!(
        capture.local_origin(normal_completed_origin),
        shifted_origin
    );
    assert!(IblCache::plan_capture(Some(&cache), capture.request()).is_none());

    world.entity_mut(relay).insert(OriginExempt);
    extractor.capture_domains.sync(&world, Some(&mut cache));
    assert!(!cache.has_capture(on_demand_key));
    let capture = request(&world, on_demand);
    let (planned, faces) = IblCache::plan_capture(Some(&cache), capture.request()).unwrap();
    assert_eq!(faces, 0..6);
    assert_eq!(planned.absolute_origin(), origin.as_dvec3().to_array());

    gpu.queue().submit([encoder.finish()]);
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
}

#[test]
fn exempt_ambient_grid_keeps_local_bounds_and_reuses_unchanged_words() {
    use crate::AmbientCubeGrid3d;
    let mut world = World::new();
    let id = world
        .spawn((OriginExempt, AmbientCubeGrid3d::default()))
        .id();
    let offset = WorldOriginOffset3d {
        accumulated_offset: [1000.; 3],
        ..Default::default()
    };
    let views = [Some((
        RenderLayers::default(),
        crate::gpu::batch::RelativeViewCull::new(
            crate::gpu::scene::ViewGeometry::new(
                nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            )
            .unwrap(),
            ViewportRect::new(0, 0, 64, 64).unwrap(),
            None,
            None,
        )
        .unwrap(),
    ))];
    let mut extractor = super::ambient::AmbientExtractor::default();
    let mut grids = Vec::new();
    extractor.capture(&world, offset, &views, &mut grids);
    let original = grids[0].words.clone();
    extractor.capture(&world, offset, &views, &mut grids);
    assert!(std::sync::Arc::ptr_eq(&original, &grids[0].words));
    world.get_mut::<AmbientCubeGrid3d>(id).unwrap().irradiance.0[0] ^= 1;
    extractor.capture(&world, offset, &views, &mut grids);
    assert_ne!(original, grids[0].words);
    world.entity_mut(id).remove::<OriginExempt>();
    extractor.capture(&world, offset, &views, &mut grids);
    assert!(grids.is_empty());
}
