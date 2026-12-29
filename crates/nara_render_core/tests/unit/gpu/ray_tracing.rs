use super::*;
use wgpu::{Backend as B, Features as F};

#[test]
fn optional_rt_requires_a_native_query_adapter_and_usable_limits() {
    let limits = wgpu::Limits {
        max_blas_geometry_count: 31,
        max_tlas_instance_count: 1024,
        max_blas_primitive_count: 100,
        max_acceleration_structures_per_shader_stage: 1,
        ..Default::default()
    };
    let query = F::EXPERIMENTAL_RAY_QUERY;
    let pipeline = F::EXPERIMENTAL_RAY_TRACING_PIPELINES;
    let caps = |backend, features| RayTracingCapabilities::from_adapter(backend, features, &limits);
    for backend in [B::BrowserWebGpu, B::Gl, B::Noop] {
        assert_eq!(
            caps(backend, query | pipeline),
            RayTracingCapabilities::default()
        );
    }
    assert_eq!(caps(B::Vulkan, pipeline), RayTracingCapabilities::default());
    assert!(!caps(B::Vulkan, query).ray_tracing_pipeline);
    assert_eq!(
        caps(B::Vulkan, query | pipeline),
        RayTracingCapabilities {
            supported: true,
            ray_query: true,
            ray_tracing_pipeline: true,
            max_blas_geometry_count: 31,
            max_tlas_instance_count: 1024
        }
    );
    assert!(
        !RayTracingCapabilities::from_adapter(B::Metal, query, &wgpu::Limits::default()).supported
    );
    let requirements = super::super::GpuDeviceRequirements::default();
    assert!(!requirements.required_features.intersects(query | pipeline));
    let l = requirements.required_limits;
    assert_eq!(
        (
            l.max_sampled_textures_per_shader_stage,
            l.max_samplers_per_shader_stage,
            l.max_storage_buffers_per_shader_stage
        ),
        (16, 16, 8)
    );
}

#[test]
fn zero_rt_limits_disable_both_capability_flags() {
    let features = F::EXPERIMENTAL_RAY_QUERY | F::EXPERIMENTAL_RAY_TRACING_PIPELINES;
    for (geometries, instances, primitives, bindings) in
        [(0, 1, 1, 1), (1, 0, 1, 1), (1, 1, 0, 1), (1, 1, 1, 0)]
    {
        let limits = wgpu::Limits {
            max_blas_geometry_count: geometries,
            max_tlas_instance_count: instances,
            max_blas_primitive_count: primitives,
            max_acceleration_structures_per_shader_stage: bindings,
            ..Default::default()
        };
        assert_eq!(
            RayTracingCapabilities::from_adapter(B::Vulkan, features, &limits),
            RayTracingCapabilities {
                max_blas_geometry_count: geometries,
                max_tlas_instance_count: instances,
                ..Default::default()
            }
        );
    }
}

#[test]
fn blas_and_tlas_validate_triangle_bounds_transform_mask_and_flags() {
    let geometry = BlasGeometryDesc::new(4, &[0, 1, 2, 1, 3, 2], BlasGeometryDesc::OPAQUE).unwrap();
    assert_eq!(
        (
            geometry.vertex_count(),
            geometry.index_count(),
            geometry.triangle_count(),
            geometry.flags()
        ),
        (4, 6, 2, 1)
    );
    for indices in [&[][..], &[0, 1], &[0, 1, 3], &[1, 0, u32::MAX]] {
        assert!(BlasGeometryDesc::new(3, indices, 0).is_err());
    }
    assert!(BlasGeometryDesc::new(0, &[0, 1, 2], 0).is_err());
    assert!(BlasGeometryDesc::new(3, &[0, 1, 2], 4).is_err());
    let transform = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
    let instance = TlasInstanceDesc::new(transform, 255, TlasInstanceDesc::FLIP_FACING).unwrap();
    assert_eq!(
        (instance.transform(), instance.mask(), instance.flags()),
        (transform, 255, 2)
    );
    for (mask, flags) in [(0, 0), (1, 12), (1, 16)] {
        assert!(TlasInstanceDesc::new(transform, mask, flags).is_err());
    }
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut invalid = transform;
        invalid[2][3] = value;
        assert!(TlasInstanceDesc::new(invalid, 1, 0).is_err());
    }
}

#[test]
fn wgpu_instance_conversion_rejects_every_unrepresentable_flag() {
    let identity = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
    for flags in 0..=u8::MAX {
        let result = TlasInstanceDesc::new(identity, 1, flags)
            .and_then(TlasInstanceDesc::validate_wgpu_flags);
        if flags == 0 {
            result.unwrap();
        } else {
            assert_eq!(
                result,
                Err(RayTracingDescriptorError::InvalidFlags),
                "flags={flags:#x}"
            );
        }
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn optional_device_negotiation_is_bounded_and_requires_explicit_consent() {
    let available = wgpu::Limits {
        max_blas_geometry_count: 31,
        max_blas_primitive_count: 2_000_000,
        max_tlas_instance_count: 100_000,
        max_acceleration_structures_per_shader_stage: 29,
        max_buffers_and_acceleration_structures_per_shader_stage: 29,
        ..Default::default()
    };
    let mut req = GpuDeviceRequirements::default();
    assert!(!req.experimental_ray_query);
    assert!(RayTracingCapabilities::experimental_features_disabled(&req));
    assert!(
        !req.negotiate_ray_query(B::Metal, QUERY, &available)
            .is_enabled()
    );
    assert!(!req.required_features.contains(QUERY));
    let mut req = req.with_experimental_ray_query(true);
    assert!(!RayTracingCapabilities::experimental_features_disabled(
        &req
    ));
    for (backend, features, limits) in [
        (B::Gl, QUERY, &available),
        (B::Metal, F::empty(), &available),
        (B::Metal, QUERY, &wgpu::Limits::default()),
    ] {
        assert!(
            !req.negotiate_ray_query(backend, features, limits)
                .is_enabled()
        );
        assert!(!req.required_features.contains(QUERY));
        assert_eq!(req.required_limits, wgpu::Limits::default());
    }
    req.max_feature_tier = Some(GpuFeatureTier::DownlevelNoCompute);
    assert!(
        !req.negotiate_ray_query(B::Metal, QUERY, &available)
            .is_enabled()
    );
    assert!(!req.required_features.contains(QUERY));
    req.max_feature_tier = None;
    req.required_features = F::EXPERIMENTAL_RAY_TRACING_PIPELINES;
    assert!(
        !req.negotiate_ray_query(B::Metal, QUERY, &available)
            .is_enabled()
    );
    req.required_features = F::empty();
    assert!(
        req.negotiate_ray_query(B::Metal, QUERY, &available)
            .is_enabled()
    );
    assert_eq!(req.required_features, QUERY);
    let limits = req.required_limits;
    assert_eq!(limits.max_blas_geometry_count, 31);
    assert_eq!(limits.max_blas_primitive_count, 1_048_576);
    assert_eq!(limits.max_tlas_instance_count, 65_536);
    assert_eq!(limits.max_acceleration_structures_per_shader_stage, 16);
    assert_eq!(
        limits.max_buffers_and_acceleration_structures_per_shader_stage,
        29
    );
    assert!(limits.check_limits(&available));
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn adapter_potential_device_feature_and_effective_query_are_independent() {
    use GpuFeatureTier::{DownlevelNoCompute, FullCompute};
    use RayTracingFallbackReason as Reason;
    let adapter = wgpu::Limits::default().using_minimum_supported_acceleration_structure_values();
    let limits = wgpu::Limits {
        max_blas_geometry_count: 7,
        ..adapter.clone()
    };
    let caps = |backend, features, device_features, limits: &wgpu::Limits, tier| {
        RayTracingDeviceCapabilities::from_parts(
            backend,
            features,
            &adapter,
            device_features,
            limits,
            tier,
        )
    };
    let active = caps(B::Metal, QUERY, QUERY, &limits, FullCompute);
    assert!(
        active.adapter_potential.supported
            && active.device_enabled
            && active.inline_ray_query_active
    );
    assert_eq!(active.fallback_reason, None);
    assert_eq!(active.max_blas_geometry_count, 7);
    assert_ne!(active.adapter_potential.max_blas_geometry_count, 7);
    let off = caps(
        B::Metal,
        QUERY,
        F::empty(),
        &wgpu::Limits::default(),
        FullCompute,
    );
    assert!(off.adapter_potential.ray_query && !off.device_enabled);
    let capped = caps(B::Vulkan, QUERY, QUERY, &limits, DownlevelNoCompute);
    assert!(capped.device_enabled);
    for (device, reason) in [
        (off, Reason::NotRequestedOnDevice),
        (capped, Reason::DisabledByDownlevelCap),
        (
            caps(B::Gl, QUERY, QUERY, &limits, FullCompute),
            Reason::UnsupportedBackend,
        ),
        (
            caps(B::Dx12, F::empty(), F::empty(), &limits, FullCompute),
            Reason::UnsupportedAdapterFeature,
        ),
        (
            caps(
                B::Metal,
                QUERY,
                QUERY,
                &wgpu::Limits::default(),
                FullCompute,
            ),
            Reason::ZeroAccelerationStructureLimits,
        ),
    ] {
        assert!(!device.inline_ray_query_active);
        assert_eq!(device.fallback_reason, Some(reason));
    }
}

const META_SHADER: &str = r"
enable wgpu_ray_query;
struct Surface {
    albedo_roughness: vec4f,
    emissive_metallic: vec4f,
    normal_flags: vec4f,
    geometry_refs: vec4u,
}
@group(0) @binding(0) var scene: acceleration_structure;
@group(0) @binding(1) var<storage, read> surfaces: array<Surface>;
@group(0) @binding(2) var<storage, read_write> result: array<Surface, 2>;
@compute @workgroup_size(2)
fn trace(@builtin(local_invocation_index) i: u32) {
    var rq: ray_query;
    let origin = vec3f(3.0 * f32(i), 0.0, 1.0);
    rayQueryInitialize(&rq, scene, RayDesc(1u, 255u, 0.01, 10.0, origin, vec3f(0.0, 0.0, -1.0)));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == 1u {
        result[i] = surfaces[hit.instance_custom_data];
    }
}
";

const PROBE_SHADER: &str = r"
enable wgpu_ray_query;

struct Hit {
    kind: u32,
    distance: f32,
    custom_data: u32,
    primitive: u32,
    barycentrics: vec2f,
    front: u32,
    written: u32,
}

@group(0) @binding(0) var acc: acceleration_structure;
@group(0) @binding(1) var<storage, read_write> hits: array<Hit, 4>;

@compute @workgroup_size(4)
fn trace(@builtin(local_invocation_index) i: u32) {
    let side = select(1.0, -1.0, i == 1u);
    let origin = vec3f(select(0.0, 3.0, i == 2u), 0.0, side);
    let dir = vec3f(0.0, 0.0, -side);
    let mask = select(1u, 2u, i == 3u);
    var rq: ray_query;
    rayQueryInitialize(&rq, acc, RayDesc(0u, mask, 0.001, 10.0, origin, dir));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    hits[i].kind = hit.kind;
    hits[i].written = i + 1u;
    if hit.kind == 1u {
        hits[i].distance = hit.t;
        hits[i].custom_data = hit.instance_custom_data;
        hits[i].primitive = hit.primitive_index;
        hits[i].barycentrics = hit.barycentrics;
        hits[i].front = select(0u, 1u, hit.front_face);
    }
}
";

#[test]
fn ray_query_probe_shader_validates_without_a_device() {
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    let metadata = naga::front::wgsl::parse_str(META_SHADER).unwrap();
    Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&metadata)
    .unwrap();
    let module = naga::front::wgsl::parse_str(PROBE_SHADER)
        .unwrap_or_else(|err| panic!("{}", err.emit_to_string(PROBE_SHADER)));
    Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&module)
    .unwrap();
    assert_eq!(module.entry_points[0].workgroup_size, [4, 1, 1]);
    let (_, output) = module
        .global_variables
        .iter()
        .find(|(_, v)| v.name.as_deref() == Some("hits"))
        .unwrap();
    assert!(matches!(
        module.types[output.ty].inner,
        naga::TypeInner::Array { stride: 32, .. }
    ));
}

#[cfg(not(target_family = "wasm"))]
mod native_probe {
    use std::{sync::mpsc, time::Duration};

    use super::*;
    use wgpu::util::DeviceExt;

    const CUSTOM_DATA: u32 = 0x123456;
    const TIMEOUT: Duration = Duration::from_secs(20);

    // Matches the 32-byte Hit layout in PROBE_SHADER.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
    struct Hit {
        kind: u32,
        distance: f32,
        custom_data: u32,
        primitive: u32,
        barycentrics: [f32; 2],
        front: u32,
        written: u32,
    }
    type Rays = [Hit; 4];
    const FRAME_BYTES: u64 = size_of::<Rays>() as u64;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AccelerationStructureBarrierStrategy {
        SameEncoder,
        SeparateEncoders,
        SeparateSubmissions,
        WaitForBuild,
    }

    fn open() -> Option<GpuContext> {
        let ctx = GpuContext::request_with_requirements(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
            GpuDeviceRequirements::default().with_experimental_ray_query(true),
        )
        .expect("opening the optional ray query device");
        let info = ctx.adapter().get_info();
        eprintln!(
            "{} {:?} {:?}",
            info.name,
            info.backend,
            ctx.ray_tracing_device_capabilities()
        );
        if !ctx.supports_inline_ray_query() {
            eprintln!("Skipping ray query probe on this device");
            return None;
        }
        Some(ctx)
    }

    fn pooled_scene(
        ctx: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        pool: &mut BlasPool,
    ) -> [RtSceneInstance; 2] {
        use crate::{
            Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
            RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping3d, ViewportRect,
            build_image_render_frame_packet,
            gpu::{
                GpuFrameResources, RenderPassContext, RenderTargetView, WgpuNativeWorkStats,
                mesh_asset::{MeshKey, MeshPool, PageCapacity},
                pass::create_sampled_texture,
            },
        };
        use nara_asset::model::MeshAsset;
        use nara_core::{Color, Mat4, Vec3};
        use std::sync::Arc;
        let extent = Extent2d::new(4, 4).unwrap();
        let image = RenderImage2d::allocate_handle().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            target: RenderTarget::Image(image),
            order: 0,
            viewport: ViewportRect::from_extent(extent).unwrap(),
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            RenderImagePacket::new(image, extent).unwrap(),
        )
        .unwrap()
        .unwrap();
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let target = create_sampled_texture(
            ctx.device(),
            "nara_rt_probe_target",
            wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            format,
        );
        let view = target.create_view(&wgpu::TextureViewDescriptor {
            label: Some("nara_rt_probe_view"),
            ..Default::default()
        });
        let mut work = WgpuNativeWorkStats::default();
        let mut resources = GpuFrameResources::new(ctx);
        resources.begin_frame(ctx.epoch());
        let mut pass = RenderPassContext::new(
            ctx,
            encoder,
            RenderTargetView {
                view: &view,
                extent,
                format,
            },
            &packet,
            &mut work,
            &mut resources,
        );
        let mut meshes = MeshPool::default();
        let capacity = PageCapacity::new(&ctx.device().limits());
        std::array::from_fn(|i| {
            let x = i as f32 * 3.;
            let key = MeshKey(Arc::new(
                MeshAsset::new(
                    vec![
                        Vec3::new(x - 1., -1., 0.),
                        Vec3::new(x + 1., -1., 0.),
                        Vec3::new(x, 1., 0.),
                    ],
                    vec![0, 1, 2],
                    Default::default(),
                )
                .unwrap(),
            ));
            assert!(meshes.admit(&key, capacity, 1).unwrap());
            assert!(meshes.pooled_mesh_rt_geometry(&key).is_none());
            meshes
                .ensure_uploaded(&mut pass, &key, &mut Vec::new())
                .unwrap();
            let geometry = meshes.pooled_mesh_rt_geometry(&key).unwrap();
            assert_eq!(
                (geometry.base_vertex, geometry.first_index),
                (3 * i as u32, 3 * i as u32)
            );
            let blas_id = pool.insert_pooled(ctx, geometry).unwrap();
            pool.insert_pooled(ctx, meshes.pooled_mesh_rt_geometry(&key).unwrap())
                .unwrap();
            RtSceneInstance {
                blas_id,
                transform: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
                mask: 255,
                flags: 0,
                meta: RtGeometryMeta {
                    albedo_roughness: [1. - i as f32, i as f32, 0., 0.5],
                    emissive_metallic: [x, 0., 4. - x, 0.],
                    ..Default::default()
                },
            }
        })
    }

    #[test]
    #[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
    fn ray_query_blas_pool_and_tlas_meta_table() {
        let Some(ctx) = open() else { return };
        let device = ctx.device();
        let mut pool = BlasPool::default();
        let mut builder = TlasBuilder::default();
        let encoder = || {
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nara_rt_meta_probe"),
            })
        };
        let mut commands = encoder();
        let instances = pooled_scene(&ctx, &mut commands, &mut pool);
        assert_eq!(
            (pool.resident_blas_count(), pool.dirty_blas_count()),
            (2, 2)
        );
        let scene = builder
            .build(&ctx, &mut commands, &mut pool, &instances)
            .unwrap();
        assert_eq!(pool.dirty_blas_count(), 0);
        assert_eq!((scene.instance_count, scene.blas_count), (2, 2));
        assert_eq!(scene.meta_buffer.size(), 128);
        let buffer = |usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_rt_probe_results"),
                size: 128,
                usage,
                mapped_at_creation: false,
            })
        };
        let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        let staging = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_rt_meta_shader"),
            source: wgpu::ShaderSource::Wgsl(META_SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("nara_rt_meta_pipeline"),
            layout: None,
            module: &shader,
            entry_point: Some("trace"),
            compilation_options: Default::default(),
            cache: None,
        });
        let group = crate::gpu::bind_group(
            device,
            "nara_rt_meta_group",
            &pipeline.get_bind_group_layout(0),
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: scene.tlas.as_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: scene.meta_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: output.as_entire_binding(),
                },
            ],
        );
        crate::gpu::dispatch_compute(
            &mut commands,
            Some("nara_rt_meta_trace"),
            &pipeline,
            &group,
            [1; 3],
        );
        commands.copy_buffer_to_buffer(&output, 0, &staging, 0, 128);
        ctx.queue().submit([commands.finish()]);
        let (tx, rx) = mpsc::channel();
        staging
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        wait(device).unwrap();
        rx.recv_timeout(TIMEOUT).unwrap().unwrap();
        let expected = instances.each_ref().map(|i| i.meta);
        assert_eq!(
            &*staging.slice(..).get_mapped_range().unwrap(),
            bytemuck::bytes_of(&expected)
        );
        staging.unmap();
        let old = scene.meta_buffer.clone();
        let mut commands = encoder();
        let next = builder
            .build(&ctx, &mut commands, &mut pool, &instances[..1])
            .unwrap();
        assert_ne!(next.meta_buffer, old);
        drop(scene);
        let reused = builder
            .build(&ctx, &mut commands, &mut pool, &instances[..1])
            .unwrap();
        assert_eq!(reused.meta_buffer, old);
        assert!(reused.tlas[1].is_none());
        pool.retain(|_| false);
        assert_eq!(pool.estimated_vram_bytes(), 0);
        ctx.queue().submit([commands.finish()]);
        wait(device).unwrap();
        ctx.check_signal(&mut 0).unwrap();
    }

    fn wait(device: &wgpu::Device) -> Result<(), String> {
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(TIMEOUT),
            })
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    fn trace_frames(
        ctx: &GpuContext,
        strategy: AccelerationStructureBarrierStrategy,
        heights: &[f32],
    ) -> Result<Vec<Rays>, String> {
        use AccelerationStructureBarrierStrategy::*;
        let device = ctx.device();
        let queue = ctx.queue();
        let vertices = [[-1.0f32, -1., 0.], [1., -1., 0.], [0., 1., 0.]];
        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ray probe vertices"),
            contents: bytemuck::cast_slice(&vertices),
            usage: wgpu::BufferUsages::BLAS_INPUT,
        });
        let size = wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count: 3,
            index_format: None,
            index_count: None,
            flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
        };
        let blas = device.create_blas(
            &wgpu::CreateBlasDescriptor {
                label: Some("ray probe triangle"),
                flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
            },
            wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: vec![size.clone()],
            },
        );
        let entry = wgpu::BlasBuildEntry {
            blas: &blas,
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &size,
                vertex_buffer: &vertex_buffer,
                first_vertex: 0,
                vertex_stride: 12,
                index_buffer: None,
                first_index: None,
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        };
        let mut tlas = device.create_tlas(&wgpu::CreateTlasDescriptor {
            label: Some("ray probe instance"),
            max_instances: 1,
            flags: wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD,
            update_mode: wgpu::AccelerationStructureUpdateMode::Build,
        });
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ray probe hits"),
            size: FRAME_BYTES,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ray probe readback"),
            size: FRAME_BYTES * heights.len() as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ray probe shader"),
            source: wgpu::ShaderSource::Wgsl(PROBE_SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("ray probe pipeline"),
            layout: None,
            module: &shader,
            entry_point: Some("trace"),
            compilation_options: Default::default(),
            cache: None,
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ray probe bindings"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: tlas.as_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: output.as_entire_binding(),
                },
            ],
        });
        let encoder = |name| {
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(name) })
        };
        for (frame, &z) in heights.iter().enumerate() {
            let transform = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., z]];
            tlas[0] = Some(
                TlasInstanceDesc::new(transform, 0x05, 0)
                    .unwrap()
                    .to_wgpu_instance(&blas, CUSTOM_DATA)
                    .unwrap(),
            );
            let mut build = encoder("ray probe build");
            build.clear_buffer(&output, 0, None);
            // Reuse the static BLAS across frames, rebuilding the TLAS every time.
            build.build_acceleration_structures((frame == 0).then_some(&entry), [&tlas]);
            let query = |mut commands: wgpu::CommandEncoder| {
                {
                    let mut pass = commands.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("ray probe trace"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&pipeline);
                    pass.set_bind_group(0, &group, &[]);
                    pass.dispatch_workgroups(1, 1, 1);
                }
                commands.copy_buffer_to_buffer(
                    &output,
                    0,
                    &staging,
                    FRAME_BYTES * frame as u64,
                    FRAME_BYTES,
                );
                commands.finish()
            };
            match strategy {
                SameEncoder => queue.submit([query(build)]),
                SeparateEncoders => {
                    queue.submit([build.finish(), query(encoder("ray probe query"))])
                }
                SeparateSubmissions | WaitForBuild => {
                    queue.submit([build.finish()]);
                    if strategy == WaitForBuild {
                        wait(device)?;
                    }
                    queue.submit([query(encoder("ray probe query"))])
                }
            };
        }
        // Only wait after the last frame so that residency can span in-flight submissions.
        let (tx, rx) = mpsc::channel();
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        wait(device)?;
        rx.recv_timeout(TIMEOUT)
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        let frames =
            bytemuck::cast_slice(&slice.get_mapped_range().map_err(|err| err.to_string())?)
                .to_vec();
        staging.unmap();
        Ok(frames)
    }

    fn verify(rays: &Rays, z: f32) -> bool {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        rays.iter().enumerate().all(|(i, hit)| {
            if hit.written != i as u32 + 1 {
                return false;
            }
            if i >= 2 {
                return hit.kind == naga::RayQueryIntersection::None as u32;
            }
            hit.kind == naga::RayQueryIntersection::Triangle as u32
                && close(hit.distance, if i == 0 { 1. - z } else { 1. + z })
                && hit.custom_data == CUSTOM_DATA
                && hit.primitive == 0
                && close(hit.barycentrics[0], 0.25)
                && close(hit.barycentrics[1], 0.5)
                && hit.front <= 1
        }) && rays[0].front != rays[1].front
    }

    fn run(
        ctx: &GpuContext,
        strategy: AccelerationStructureBarrierStrategy,
        heights: &[f32],
    ) -> Result<(), String> {
        let (frames, errors) = crate::gpu::device::capture_gpu_errors(ctx.device(), || {
            trace_frames(ctx, strategy, heights)
        });
        for error in errors {
            if let Some(error) = pollster::block_on(error) {
                return Err(error.to_string());
            }
        }
        ctx.check_signal(&mut 0).map_err(|err| err.to_string())?;
        let frames = frames?;
        assert_eq!(frames.len(), heights.len());
        for (frame, (rays, &z)) in frames.iter().zip(heights).enumerate() {
            eprintln!(
                "{strategy:?} frame={frame} z={z} front_face=[{}, {}] rays={rays:?}",
                rays[0].front, rays[1].front
            );
            if !verify(rays, z) {
                return Err(format!(
                    "{strategy:?} invalid intersections at frame {frame}, z={z}: {rays:?}"
                ));
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
    fn ray_query_metal_probe_barriers_and_hit_accuracy() {
        use AccelerationStructureBarrierStrategy::*;
        let Some(ctx) = open() else { return };
        let mut failures = Vec::new();
        for (id, strategy) in [
            ('A', SameEncoder),
            ('B', SeparateEncoders),
            ('C', SeparateSubmissions),
            ('D', WaitForBuild),
        ] {
            eprintln!("Ordering {id} {strategy:?} starting");
            let result = run(&ctx, strategy, &[0.]);
            eprintln!("Ordering {id} {strategy:?} {result:?}");
            if let Err(error) = result {
                failures.push((id, error));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    #[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
    fn ray_query_metal_probe_30_frame_residency_soak() {
        let Some(ctx) = open() else { return };
        let heights: [f32; 30] = std::array::from_fn(|frame| (frame as f32 - 15.) / 32.);
        run(
            &ctx,
            AccelerationStructureBarrierStrategy::SeparateSubmissions,
            &heights,
        )
        .unwrap();
    }
}

#[test]
fn rt_geometry_meta_matches_wgsl_storage_array() {
    assert_eq!(size_of::<RtGeometryMeta>(), 64);
    assert_eq!(align_of::<RtGeometryMeta>(), 16);
    assert_eq!(std::mem::offset_of!(RtGeometryMeta, emissive_metallic), 16);
    assert_eq!(std::mem::offset_of!(RtGeometryMeta, normal_flags), 32);
    assert_eq!(std::mem::offset_of!(RtGeometryMeta, geometry_refs), 48);
}

#[test]
fn blas_pool_deduplicates_and_invalidates_static_geometry() {
    let mut cache = blas_pool::Residency::default();
    let mut allocations = 0;
    let mut create = || {
        allocations += 1;
    };
    let key = BlasMeshKey::Standalone(7);
    let a = BlasGeometryDesc::new(3, &[0, 1, 2], BlasGeometryDesc::OPAQUE).unwrap();
    let b = BlasGeometryDesc::new(4, &[0, 1, 2, 2, 3, 0], BlasGeometryDesc::OPAQUE).unwrap();
    cache.ensure(&key, a, &mut create);
    cache.ensure(&key, a, || panic!("identical mesh allocated twice"));
    cache.ensure(&key, b, &mut create);
    assert!(cache.invalidate(&key));
    assert!(!cache.invalidate(&key));
    cache.ensure(&key, b, &mut create);
    assert_eq!(allocations, 3);
}

#[test]
fn tlas_builder_checks_capacity_metadata_and_instance_flags() {
    let mut limits = wgpu::Limits {
        max_tlas_instance_count: 3,
        ..Default::default()
    };
    assert_eq!(
        TlasBuilder::capacity(&limits, 0),
        Err(RtSceneError::Capacity)
    );
    assert_eq!(
        TlasBuilder::capacity(&limits, 4),
        Err(RtSceneError::Capacity)
    );
    assert_eq!(TlasBuilder::capacity(&limits, 3), Ok(3));
    limits.max_storage_buffer_binding_size = 127;
    assert_eq!(
        TlasBuilder::capacity(&limits, 2),
        Err(RtSceneError::Capacity)
    );
    limits.max_tlas_instance_count = u32::MAX;
    limits.max_storage_buffer_binding_size = 1 << 31;
    limits.max_buffer_size = 1 << 31;
    assert_eq!(TlasBuilder::capacity(&limits, 1 << 24), Ok(1 << 24));
    assert_eq!(
        TlasBuilder::capacity(&limits, (1 << 24) + 1),
        Err(RtSceneError::Capacity)
    );
    let mut instance = RtSceneInstance {
        blas_id: BlasMeshKey::Standalone(1),
        transform: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
        mask: 255,
        flags: 0,
        meta: Default::default(),
    };
    assert!(TlasBuilder::descriptor(&instance).is_ok());
    for flag in [1, 2, 4, 8, 12, 128] {
        instance.flags = flag;
        assert_eq!(
            TlasBuilder::descriptor(&instance),
            Err(RayTracingDescriptorError::InvalidFlags.into())
        );
    }
}

#[test]
fn active_rt_scene_rejects_empty_or_stale_epochs() {
    let a = crate::gpu::GpuEpoch::next().unwrap();
    let b = crate::gpu::GpuEpoch::next().unwrap();
    assert!(ActiveRtScene::usable(a, 1, a));
    assert!(!ActiveRtScene::usable(a, 0, a));
    assert!(!ActiveRtScene::usable(a, 1, b));
}
