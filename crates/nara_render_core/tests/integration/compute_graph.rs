use std::{
    fmt::Write,
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use nara_ecs::{Entity, World};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePingPongBuffer,
        ComputePipelineSpec, GpuComputeGraph, GpuContext, GpuWorkStatus, PooledTextureDescriptor,
        RenderInput, Renderer, TextureCache, WgpuImageOutput, WgpuRenderError, poll_gpu,
        readback_compute_buffer, readback_compute_buffer_async, wgpu,
    },
};

const GPU_TIMEOUT: Duration = Duration::from_secs(10);

const DOUBLE: &str = r"
    @group(0) @binding(0) var<storage, read_write> values: array<u32>;
    @group(1) @binding(3) var<uniform> multiplier: u32;
    @compute @workgroup_size(4) fn main(@builtin(global_invocation_id) id: vec3u) {
        if id.x < arrayLength(&values) { values[id.x] *= multiplier; }
    }
";
const STENCIL: &str = r"
    @group(0) @binding(0) var<storage, read> src: array<u32>;
    @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
    @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
        let n = arrayLength(&src);
        dst[id.x] = src[id.x] + src[(id.x + n - 1u) % n];
    }
";

#[test]
fn validates_compute_entry_point_and_workgroup_limits_without_a_device() {
    let limits = wgpu::Limits::default();
    assert_eq!(pipeline(DOUBLE).validate(&limits).unwrap(), [4, 1, 1]);
    let error = ComputePipelineSpec {
        entry_point: "other",
        ..pipeline(DOUBLE)
    }
    .validate(&limits)
    .unwrap_err();
    assert!(
        matches!(error, WgpuRenderError::Validation(message) if message.contains("entry point"))
    );
    for size in ["0", "257", "32, 9", "1, 1, 65"] {
        assert!(matches!(
            pipeline(&format!("@compute @workgroup_size({size}) fn main() {{}}")).validate(&limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    assert_eq!(
        pipeline("const size = 8u; @compute @workgroup_size(size) fn main() {}")
            .validate(&limits)
            .unwrap(),
        [8, 1, 1]
    );
}

#[test]
fn validates_webgpu_binding_counts_and_indices_without_a_device() {
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 12,
        max_samplers_per_shader_stage: 24,
        max_sampled_textures_per_shader_stage: 24,
        ..Default::default()
    };
    for (declaration, count, limit) in [
        ("var<storage, read> RESOURCE: u32;", 9, 8),
        ("var RESOURCE: texture_2d<f32>;", 17, 16),
        ("var RESOURCE: sampler;", 17, 16),
    ] {
        let make_shader = |count| {
            let mut declarations = String::new();
            let mut body = String::new();
            for index in 0..count {
                let resource = format!("resource_{index}");
                writeln!(
                    declarations,
                    "@group({}) @binding({index}) {}",
                    index % 4,
                    declaration.replace("RESOURCE", &resource)
                )
                .unwrap();
                writeln!(body, "_ = {resource};").unwrap();
            }
            format!("{declarations}\n@compute @workgroup_size(1) fn main() {{ {body} }}")
        };
        assert!(pipeline(&make_shader(limit)).validate(&limits).is_ok());
        assert!(matches!(
            pipeline(&make_shader(count)).validate(&limits),
            Err(WgpuRenderError::Capacity(_))
        ));
    }
    let group_four = DOUBLE.replace("@group(1)", "@group(4)");
    assert!(matches!(
        pipeline(&group_four).validate(&limits),
        Err(WgpuRenderError::Capacity(_))
    ));
    let bad_binding = DOUBLE.replace("@binding(3)", "@binding(1000)");
    assert!(matches!(
        pipeline(&bad_binding).validate(&limits),
        Err(WgpuRenderError::Capacity(_))
    ));
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 0,
        ..limits
    };
    assert!(matches!(
        pipeline(DOUBLE).validate(&limits),
        Err(WgpuRenderError::Capacity(_))
    ));
}

#[test]
fn validates_upload_buffer_and_dispatch_limits_without_a_device() {
    let limits = wgpu::Limits::default();
    for bytes in [0, 2, 6] {
        assert!(matches!(
            ComputeBuffer::validate(bytes, wgpu::BufferUsages::STORAGE, &limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    assert!(ComputeBuffer::validate(4, wgpu::BufferUsages::STORAGE, &limits).is_ok());
    assert!(ComputeBuffer::validate(4, wgpu::BufferUsages::COPY_DST, &limits).is_err());
    assert!(
        ComputeBuffer::validate(
            4,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::MAP_READ,
            &limits
        )
        .is_err()
    );
    assert!(
        ComputeBuffer::validate(
            limits.max_buffer_size + 4,
            wgpu::BufferUsages::STORAGE,
            &limits
        )
        .is_err()
    );
    let max = limits.max_compute_workgroups_per_dimension;
    assert!(ComputePassSpec::validate_dispatch([1, max, 1], &limits).is_ok());
    let extended = wgpu::Limits {
        max_compute_workgroups_per_dimension: max + 1,
        ..limits.clone()
    };
    assert!(ComputePassSpec::validate_dispatch([max + 1, 1, 1], &extended).is_err());
    for workgroups in [
        [0, 1, 1],
        [1, 0, 1],
        [1, 1, 0],
        [max + 1, 1, 1],
        [1, 1, max + 1],
    ] {
        assert!(matches!(
            ComputePassSpec::validate_dispatch(workgroups, &limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
}

#[test]
fn rejects_reflected_buffers_that_cannot_fit_a_binding() {
    let limits = wgpu::Limits {
        max_uniform_buffer_binding_size: 32,
        max_storage_buffer_binding_size: 32,
        ..Default::default()
    };
    for space in ["uniform", "storage, read"] {
        let source = format!(
            "@group(0) @binding(0) var<{space}> data: mat2x4<f32>;\n\
             @compute @workgroup_size(1) fn main() {{ _ = data; }}"
        );
        for limits in [
            limits.clone(),
            wgpu::Limits {
                max_buffer_size: 32,
                ..Default::default()
            },
        ] {
            assert_eq!(pipeline(&source).validate(&limits).unwrap(), [1; 3]);
            assert!(matches!(
                pipeline(&source.replace("mat2x4", "mat3x4")).validate(&limits),
                Err(WgpuRenderError::Capacity(_))
            ));
        }
    }
}

const FIVE_GROUPS: &str = r"
    @group(0) @binding(0) var<storage, read> a: u32;
    @group(1) @binding(0) var<storage, read> b: u32;
    @group(2) @binding(0) var<storage, read> c: u32;
    @group(3) @binding(0) var<storage, read> d: u32;
    @group(4) @binding(0) var<storage, read_write> total: u32;
    @compute @workgroup_size(1) fn main() { total = a + b + c + d + total; }
";
const HALF: &str = r"
    enable f16;
    @group(0) @binding(0) var<storage, read_write> value: u32;
    @compute @workgroup_size(1) fn main() {
        let x = f16(value);
        value = u32(x * 1.5h + 0.5h);
    }
";

fn cooked_half() -> nara_render_core::shader::ComputeShaderAsset {
    use nara_render_core::shader::ComputeShaderAsset;
    let bytes = ComputeShaderAsset::cook_wgsl(HALF).unwrap();
    ComputeShaderAsset::from_cooked(&bytes).unwrap()
}

#[cfg(feature = "shader-wesl")]
#[test]
fn authored_half_survives_wesl_lowering_and_cook() {
    use nara_render_core::shader::{ComputeShaderAsset, WeslSource};
    let bytes = ComputeShaderAsset::cook_wesl(WeslSource::new("half.compute.wesl", HALF)).unwrap();
    let asset = ComputeShaderAsset::from_cooked(&bytes).unwrap();
    assert_eq!(asset.entries(), cooked_half().entries());
    assert!(
        nara_render_core::gpu::PipelineRequirements::default()
            .with_wgsl(asset.wgsl())
            .requires_shader_f16
    );
}

#[test]
fn module_group_limit_includes_other_entries_and_unused_globals() {
    use nara_render_core::{
        ComputeEntryReflection, gpu::compute::TypedComputeEntry, shader::ComputeShaderAsset,
    };
    let limits = wgpu::Limits {
        max_bind_groups: 5,
        ..Default::default()
    };
    for other in ["", "@compute @workgroup_size(1) fn other() { _ = extra; }"] {
        let source =
            format!("{FIVE_GROUPS}\n@group(7) @binding(0) var<storage,read> extra: u32;\n{other}");
        let spec = pipeline(&source);
        let asset =
            ComputeShaderAsset::from_cooked(&ComputeShaderAsset::cook_wgsl(&source).unwrap())
                .unwrap();
        let main = asset.entry("main").unwrap();
        assert_eq!(main.bindings.len(), 5);
        assert_eq!(main.module_bind_groups, 8);
        const fn binding(group: u32) -> nara_render_core::ComputeBindingReflection {
            nara_render_core::ComputeBindingReflection {
                group,
                binding: 0,
                kind: nara_render_core::ComputeBindingKind::StorageBuffer {
                    read_only: group != 4,
                    min_size: 4,
                },
            }
        }
        const ENTRY: ComputeEntryReflection = ComputeEntryReflection {
            entry_point: "main",
            workgroup_size: [1; 3],
            workgroup_storage_bytes: 0,
            bindings: &[binding(0), binding(1), binding(2), binding(3), binding(4)],
        };
        let typed = TypedComputeEntry::new(ENTRY, &[], main.module_bind_groups);
        for result in [
            spec.reflect(&limits),
            spec.check_asset_entry(&limits, main),
            spec.check_static(&limits, &typed),
            spec.check_static(&limits, &ENTRY),
        ] {
            assert!(
                matches!(
                    result,
                    Err(WgpuRenderError::Capacity("compute module bind groups"))
                ),
                "{result:?}"
            );
        }
        let wider = wgpu::Limits {
            max_bind_groups: 8,
            ..limits.clone()
        };
        assert_eq!(spec.reflect(&wider).unwrap().groups.len(), 5);
        assert_eq!(
            spec.check_asset_entry(&wider, main).unwrap().groups.len(),
            5
        );
    }
}

#[test]
fn compute_reflection_counts_sparse_slots_and_checks_enabled_f16_before_creation() {
    use nara_render_core::gpu::{PipelineRequirementViolation, PipelineTarget};
    let wide = wgpu::Limits {
        max_bind_groups: 8,
        ..Default::default()
    };
    let sparse = FIVE_GROUPS.replace("@group(4)", "@group(7)");
    for source in [FIVE_GROUPS, &sparse] {
        assert!(pipeline(source).validate(&wgpu::Limits::default()).is_err());
        assert_eq!(pipeline(source).validate(&wide).unwrap(), [1; 3]);
    }
    assert!(
        pipeline(&sparse)
            .validate(&wgpu::Limits {
                max_bind_groups_plus_vertex_buffers: 7,
                ..wide
            })
            .is_err()
    );
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    assert!(!gpu.device().features().contains(wgpu::Features::SHADER_F16));
    for error in [
        PipelineTarget::Compute
            .admit_wgsl(&gpu, "half", &[], HALF)
            .unwrap_err(),
        pipeline(HALF).compile(&gpu).unwrap_err(),
        pollster::block_on(nara_render_core::gpu::ComputeShader::from_asset_async(
            &gpu,
            &cooked_half(),
            None,
        ))
        .unwrap_err(),
    ] {
        assert!(
            matches!(
                error,
                WgpuRenderError::PipelineRequirements {
                    violation: PipelineRequirementViolation::ShaderF16,
                    ..
                }
            ),
            "{error:?}"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn native_five_bind_groups_and_f16_shader_gpu() {
    use nara_render_core::gpu::{GpuDeviceRequirements, GpuShaderContract};
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(crate::gpu::instance_descriptor(Some(
            wgpu::Backends::VULKAN,
        ))),
        None,
        GpuDeviceRequirements {
            contract: GpuShaderContract::Native,
            optional_features: wgpu::Features::SHADER_F16,
            ..Default::default()
        },
    )
    .unwrap();
    let adapter = gpu.adapter();
    let info = adapter.get_info();
    assert_eq!(info.backend, wgpu::Backend::Vulkan);
    let groups = gpu.device().limits().max_bind_groups;
    let half = gpu.device().features().contains(wgpu::Features::SHADER_F16);
    assert_eq!(groups, adapter.limits().max_bind_groups.min(8));
    assert_eq!(
        half,
        adapter.features().contains(wgpu::Features::SHADER_F16)
    );
    eprintln!(
        "{} Vulkan, max_bind_groups={groups}, SHADER_F16={half}",
        info.name
    );

    let dispatch = |shader: nara_render_core::gpu::ComputeShader, inputs: &[u32], expected: u32| {
        let buffers: Vec<_> = inputs
            .iter()
            .map(|&word| {
                let buffer = storage(&gpu, 4);
                buffer.write_pod(&gpu, 0, &[word]).unwrap();
                buffer
            })
            .collect();
        let bindings: Vec<_> = buffers
            .iter()
            .enumerate()
            .map(|(i, buffer)| [storage_binding(0, buffer, i + 1 < inputs.len())])
            .collect();
        let bind_groups: Vec<_> = bindings
            .iter()
            .enumerate()
            .map(|(group, bindings)| ComputeBindGroup {
                group: group as u32,
                bindings,
            })
            .collect();
        let mut graph = GpuComputeGraph::new();
        graph
            .add_pass(
                &gpu,
                ComputePassSpec {
                    label: "native shader qualification",
                    pipeline: &shader,
                    bind_groups: &bind_groups,
                    workgroups: [1; 3],
                },
            )
            .unwrap();
        graph.submit(&gpu).unwrap();
        assert_words(&gpu, buffers.last().unwrap(), &[expected]);
        eprintln!("Verified {inputs:?} -> {expected}");
    };
    assert!(
        groups >= 5,
        "wide-layout qualification requires at least five groups"
    );
    for count in 5..=groups {
        let mut source = String::new();
        let mut terms = Vec::new();
        let mut inputs = Vec::new();
        for group in 0..count {
            let access = if group + 1 == count {
                "read_write"
            } else {
                "read"
            };
            writeln!(
                source,
                "@group({group}) @binding(0) var<storage, {access}> v{group}: u32;"
            )
            .unwrap();
            terms.push(format!("v{group}"));
            inputs.push(1u32 << group);
        }
        writeln!(
            source,
            "@compute @workgroup_size(1) fn main() {{ v{} = {}; }}",
            count - 1,
            terms.join(" + ")
        )
        .unwrap();
        dispatch(
            pipeline(&source).compile(&gpu).unwrap(),
            &inputs,
            (1 << count) - 1,
        );
    }
    assert!(half, "half-precision qualification requires SHADER_F16");
    dispatch(pipeline(HALF).compile(&gpu).unwrap(), &[7], 11);
    let cooked = pollster::block_on(nara_render_core::gpu::ComputeShader::from_asset_async(
        &gpu,
        &cooked_half(),
        None,
    ))
    .unwrap();
    dispatch(cooked, &[9], 14);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_doubles_storage_in_a_standalone_submission() {
    let gpu = vulkan_gpu();
    let shader = pipeline(DOUBLE).compile(&gpu).unwrap();
    let data = storage(&gpu, 20);
    data.write_pod(&gpu, 0, &[1_u32, 2, 4, 8, 9]).unwrap();
    let multiplier = ComputeBuffer::new(
        &gpu,
        "multiplier",
        4,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    )
    .unwrap();
    multiplier.write_pod(&gpu, 0, &[2_u32]).unwrap();
    let mut graph = GpuComputeGraph::new();
    graph
        .add_pass(
            &gpu,
            ComputePassSpec {
                label: "double",
                pipeline: &shader,
                workgroups: [2, 1, 1],
                bind_groups: &[
                    ComputeBindGroup {
                        group: 0,
                        bindings: &[storage_binding(0, &data, false)],
                    },
                    ComputeBindGroup {
                        group: 1,
                        bindings: &[ComputeBinding::UniformBuffer {
                            binding: 3,
                            buffer: &multiplier,
                        }],
                    },
                ],
            },
        )
        .unwrap();
    let ticket = graph.submit(&gpu).unwrap();
    drop((graph, shader, multiplier));
    let mut readback = pin!(readback_compute_buffer_async(&gpu, &data));
    #[derive(Default)]
    struct Signal(AtomicBool);
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    let signal = Arc::new(Signal::default());
    let waker = Waker::from(Arc::clone(&signal));
    let mut context = Context::from_waker(&waker);
    // Native callbacks require a poll. The first future poll submits and yields to its caller.
    assert!(readback.as_mut().poll(&mut context).is_pending());
    poll_gpu(&gpu, None, GPU_TIMEOUT).unwrap();
    assert!(signal.0.load(Ordering::Acquire));
    let Poll::Ready(Ok(bytes)) = readback.as_mut().poll(&mut context) else {
        panic!("readback must resolve after its completion callback");
    };
    assert_eq!(bytes, bytemuck::cast_slice::<u32, u8>(&[2, 4, 8, 16, 18]));
    assert_eq!(ticket.status(), GpuWorkStatus::Complete);
    assert!(!gpu.callbacks().has_pending_work());
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_compute_retains_an_image_until_verified_consumer_completion() {
    let gpu = vulkan_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(4, 4).unwrap(),
    )
    .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let world = World::new();
    let render = |renderer: &mut Renderer, frame, clear| {
        let mut views = ExtractedViews::default();
        let viewport = ViewportRect::from_extent(target.extent()).unwrap();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(target.image()),
            order: 0,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(clear),
        });
        let packet = build_image_render_frame_packet(source, frame, &views, target)
            .unwrap()
            .unwrap();
        renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap()
    };
    let (image, producer) = render(&mut renderer, 1, Color::rgb(1.0, 0.0, 0.0));
    crate::gpu::wait_for_submission(&gpu, &producer.ticket, GPU_TIMEOUT);
    assert_eq!(image.producer().unwrap().status(), GpuWorkStatus::Complete);
    let original = image.native_texture().unwrap().clone();

    let code = r"
        @group(0) @binding(0) var image: texture_2d<f32>;
        @group(0) @binding(1) var<storage, read_write> sampled: vec4<f32>;
        @compute @workgroup_size(1) fn main() {
            sampled = textureLoad(image, vec2i(0), 0);
        }
    ";
    let shader = pipeline(code).compile(&gpu).unwrap();
    let sampled = storage(&gpu, 16);
    let mut graph = GpuComputeGraph::new();
    let mut append = |image| {
        graph.add_pass(
            &gpu,
            ComputePassSpec {
                label: "sample rendered image",
                pipeline: &shader,
                workgroups: [1; 3],
                bind_groups: &[ComputeBindGroup {
                    group: 0,
                    bindings: &[
                        ComputeBinding::ImageOutput { binding: 0, image },
                        storage_binding(1, &sampled, false),
                    ],
                }],
            },
        )
    };
    let unproduced = WgpuImageOutput::new(
        TextureCache::default()
            .acquire(
                &gpu,
                PooledTextureDescriptor::target(target.extent(), WgpuImageOutput::FORMAT),
                &mut Default::default(),
            )
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        append(&unproduced),
        Err(WgpuRenderError::StaleSubmission)
    ));
    let foreign = crate::gpu::isolated_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        Default::default(),
    );
    let mut foreign_renderer = Renderer::new(foreign.clone());
    let (foreign_image, _) = render(&mut foreign_renderer, 1, Color::WHITE);
    assert!(matches!(
        append(&foreign_image),
        Err(WgpuRenderError::StaleSubmission)
    ));
    append(&image).unwrap();
    drop(image);
    assert_eq!(renderer.texture_cache_stats().idle, 0);

    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    assert!(matches!(
        graph.record_into(&gpu, &mut encoder),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        graph.submit(&foreign),
        Err(WgpuRenderError::StaleSubmission)
    ));
    let first_consumer = graph.submit(&gpu).unwrap();
    crate::gpu::wait_for_submission(&gpu, &first_consumer, GPU_TIMEOUT);
    assert_eq!(first_consumer.status(), GpuWorkStatus::Complete);
    let (intervening, _) = render(&mut renderer, 2, Color::BLACK);
    assert_ne!(intervening.native_texture(), Some(&original));
    sampled.write_pod(&gpu, 0, &[0.0_f32; 4]).unwrap();

    let consumer = graph.submit(&gpu).unwrap();
    drop((graph, shader));
    assert_eq!(consumer.status(), GpuWorkStatus::Pending);
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    assert_eq!(
        readback_compute_buffer(&gpu, &sampled, GPU_TIMEOUT).unwrap(),
        bytemuck::cast_slice::<f32, u8>(&[1.0, 0.0, 0.0, 1.0]),
    );
    assert_eq!(consumer.status(), GpuWorkStatus::Complete);
    assert_eq!(renderer.texture_cache_stats().idle, 1);
    let (reused, _) = render(&mut renderer, 3, Color::BLACK);
    assert_eq!(reused.native_texture(), Some(&original));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
#[cfg(feature = "gpu-resource-stats")]
fn recreated_compute_particle_buffers_are_reported_once_on_the_owning_device() {
    use nara_app::profiling::RuntimeBudgetSnapshot;
    use nara_render_core::RenderFrameBuilder;

    let gpu = vulkan_gpu();
    let other_gpu = crate::gpu::isolated_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        Default::default(),
    );
    let world = World::new();
    let mut renderer = Renderer::new(gpu.clone());
    let mut other_renderer = Renderer::new(other_gpu.clone());
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(4, 4).unwrap(),
    )
    .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    let render = |renderer: &mut Renderer, frame| {
        let mut builder = RenderFrameBuilder::new(source, frame, &views);
        builder.add_image(target);
        let frame = builder.build().unwrap();
        let output = renderer.render_frame(&world, &frame, &[]).unwrap();
        poll_gpu(
            renderer.context(),
            output.report.submission.clone(),
            GPU_TIMEOUT,
        )
        .unwrap();
        output.report
    };
    let warmup = render(&mut renderer, 1);
    let other_warmup = render(&mut other_renderer, 1);
    assert_eq!(warmup.work.created_buffer_calls, 0);
    assert_eq!(other_warmup.work.created_buffer_calls, 0);
    let foreign_buffer = storage(&other_gpu, 16);
    let mut particle_buffers = None;
    for (index, replace) in [true, false, true, false].into_iter().enumerate() {
        if replace {
            use wgpu::BufferUsages as Usage;
            particle_buffers = Some(
                [
                    ("particle state", Usage::STORAGE),
                    ("live indices", Usage::STORAGE),
                    ("indirect args", Usage::STORAGE | Usage::INDIRECT),
                    ("particle ranks", Usage::STORAGE),
                    ("emitter uniform", Usage::UNIFORM),
                ]
                .map(|(label, usage)| {
                    pollster::block_on(ComputeBuffer::new_async(&gpu, label, 16, usage)).unwrap()
                }),
            );
        }
        assert!(ComputeBuffer::new(&gpu, "invalid", 0, storage_usage()).is_err());
        let frame = index as u64 + 2;
        let report = render(&mut renderer, frame);
        let expected = if replace { 5 } else { 0 };
        assert_eq!(report.work.created_buffer_calls, expected);
        let mut budget = RuntimeBudgetSnapshot::from_world(&world, frame, 0.0);
        renderer.populate_gpu_budget(&mut budget, &report);
        assert_eq!(budget.gpu_created_buffers, expected);
    }
    assert!(particle_buffers.is_some());
    assert_eq!(render(&mut other_renderer, 2).work.created_buffer_calls, 1);
    assert_eq!(render(&mut other_renderer, 3).work.created_buffer_calls, 0);
    drop(foreign_buffer);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_compute_checks_texture_aliases_per_subresource() {
    let gpu = vulkan_gpu();
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("compute texture aliases"),
        size: wgpu::Extent3d {
            width: 2,
            height: 2,
            depth_or_array_layers: 2,
        },
        mip_level_count: 2,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let source = r"
        @group(0) @binding(0) var src: texture_2d<f32>;
        @group(1) @binding(0) var dst: texture_storage_2d<rgba8unorm, write>;
        @compute @workgroup_size(1) fn main() {
            textureStore(dst, vec2i(0), textureLoad(src, vec2i(0), 0));
        }
    ";
    let write = pipeline(source).compile(&gpu).unwrap();
    let read = pipeline(
        r"
        @group(0) @binding(0) var sampled: texture_2d<f32>;
        @group(1) @binding(0) var stored: texture_storage_2d<rgba8unorm, read>;
        @compute @workgroup_size(1) fn main() {
            _ = textureLoad(sampled, vec2i(0), 0) + textureLoad(stored, vec2i(0));
        }
    ",
    )
    .compile(&gpu)
    .unwrap();
    let first = wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2),
        mip_level_count: Some(1),
        ..Default::default()
    };
    let mut graph = GpuComputeGraph::new();
    let mut append = |shader: &_, src, dst| {
        graph.add_pass(
            &gpu,
            ComputePassSpec {
                label: "texture aliases",
                pipeline: shader,
                workgroups: [1; 3],
                bind_groups: &[
                    ComputeBindGroup {
                        group: 0,
                        bindings: &[src],
                    },
                    ComputeBindGroup {
                        group: 1,
                        bindings: &[dst],
                    },
                ],
            },
        )
    };
    let described = |view| ComputeBinding::Texture {
        binding: 0,
        texture: &texture,
        view,
    };
    let mip_one = wgpu::TextureViewDescriptor {
        base_mip_level: 1,
        ..first.clone()
    };
    let layer_one = wgpu::TextureViewDescriptor {
        base_array_layer: 1,
        ..first.clone()
    };
    let all_mips = wgpu::TextureViewDescriptor {
        mip_level_count: None,
        ..first.clone()
    };
    let bad_layer = wgpu::TextureViewDescriptor {
        base_array_layer: 2,
        ..first.clone()
    };
    assert!(matches!(
        append(&write, described(&first), described(&bad_layer)),
        Err(WgpuRenderError::Validation(message)) if message.contains("range is out of bounds")
    ));
    let bad_aspect = wgpu::TextureViewDescriptor {
        aspect: wgpu::TextureAspect::DepthOnly,
        ..first.clone()
    };
    assert!(matches!(
        append(&write, described(&first), described(&bad_aspect)),
        Err(WgpuRenderError::Validation(message)) if message.contains("aspect is invalid")
    ));
    for (src, dst) in [(&first, &first), (&all_mips, &mip_one)] {
        assert!(matches!(
            append(&write, described(src), described(dst)),
            Err(WgpuRenderError::Validation(message)) if message.contains("aliases a writable texture")
        ));
    }
    let raw = texture.create_view(&first);
    assert!(matches!(
        append(&write, ComputeBinding::TextureView { binding: 0, view: &raw, storage: false },
            ComputeBinding::TextureView { binding: 0, view: &raw, storage: true }),
        Err(WgpuRenderError::Validation(message)) if message.contains("aliases a writable texture")
    ));
    append(&write, described(&first), described(&mip_one)).unwrap();
    append(&write, described(&first), described(&layer_one)).unwrap();
    append(&read, described(&first), described(&first)).unwrap();
    let ticket = graph.submit(&gpu).unwrap();
    crate::gpu::wait_for_submission(&gpu, &ticket, GPU_TIMEOUT);
    assert_eq!(ticket.status(), GpuWorkStatus::Complete);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_ping_pong_passes_observe_previous_writes_in_an_existing_encoder() {
    let gpu = vulkan_gpu();
    let shader = pipeline(STENCIL).compile(&gpu).unwrap();
    let mut pair = ComputePingPongBuffer::new(&gpu, "stencil", 16, storage_usage()).unwrap();
    pair.current()
        .write_pod(&gpu, 0, &[1_u32, 2, 3, 4])
        .unwrap();
    let mut graph = GpuComputeGraph::new();
    for _ in 0..3 {
        graph
            .add_pass(
                &gpu,
                ComputePassSpec {
                    label: "stencil",
                    pipeline: &shader,
                    workgroups: [4, 1, 1],
                    bind_groups: &[ComputeBindGroup {
                        group: 0,
                        bindings: &[
                            storage_binding(0, pair.current(), true),
                            storage_binding(1, pair.next(), false),
                        ],
                    }],
                },
            )
            .unwrap();
        pair.swap();
    }
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    graph.record_into(&gpu, &mut encoder).unwrap();
    drop((graph, shader));
    let ticket = gpu.submit([encoder.finish()], &[]).unwrap();
    assert_words(&gpu, pair.current(), &[24, 20, 16, 20]);
    assert_words(&gpu, pair.next(), &[12, 8, 8, 12]);
    assert_eq!(ticket.status(), GpuWorkStatus::Complete);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_rejects_invalid_bindings_writes_and_stale_epochs() {
    let gpu = vulkan_gpu();
    let other_gpu = crate::gpu::isolated_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        Default::default(),
    );
    let data = storage(&gpu, 16);
    for (offset, bytes) in [(2, &[0; 4][..]), (0, &[0; 2][..]), (16, &[0; 4][..])] {
        assert!(matches!(
            data.write_bytes(&gpu, offset, bytes),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    assert!(matches!(
        data.write_pod(&other_gpu, 0, &[0_u32; 4]),
        Err(WgpuRenderError::StaleSubmission)
    ));
    let storage_only =
        ComputeBuffer::new(&gpu, "storage only", 16, wgpu::BufferUsages::STORAGE).unwrap();
    assert!(storage_only.write_pod(&gpu, 0, &[0_u32]).is_err());
    assert!(readback_compute_buffer(&gpu, &storage_only, Duration::from_secs(1)).is_err());
    let shader = pipeline(STENCIL).compile(&gpu).unwrap();
    let other = storage(&other_gpu, 16);
    let next = storage(&gpu, 16);
    let mut graph = GpuComputeGraph::new();
    let mut append = |bindings: &[ComputeBinding<'_>]| {
        graph.add_pass(
            &gpu,
            ComputePassSpec {
                label: "validation",
                pipeline: &shader,
                workgroups: [1; 3],
                bind_groups: &[ComputeBindGroup { group: 0, bindings }],
            },
        )
    };
    assert!(matches!(
        append(&[storage_binding(0, &data, true)]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &data, true),
            storage_binding(0, &next, true)
        ]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &data, false),
            storage_binding(1, &next, false)
        ]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &data, true),
            storage_binding(1, &data, false)
        ]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &other, true),
            storage_binding(1, &next, false)
        ]),
        Err(WgpuRenderError::StaleSubmission)
    ));
    append(&[
        storage_binding(0, &data, true),
        storage_binding(1, &next, false),
    ])
    .unwrap();
    assert!(matches!(
        graph.submit(&other_gpu),
        Err(WgpuRenderError::StaleSubmission)
    ));
    gpu.retire().unwrap();
    assert!(matches!(
        graph.submit(&gpu),
        Err(WgpuRenderError::DeviceUnavailable)
    ));
}

fn pipeline(source: &str) -> ComputePipelineSpec<'_> {
    ComputePipelineSpec {
        label: "compute test",
        source,
        entry_point: "main",
    }
}

fn storage_usage() -> wgpu::BufferUsages {
    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC
}

fn storage(gpu: &GpuContext, size: u64) -> ComputeBuffer {
    ComputeBuffer::new(gpu, "test storage", size, storage_usage()).unwrap()
}

fn storage_binding(binding: u32, buffer: &ComputeBuffer, read_only: bool) -> ComputeBinding<'_> {
    ComputeBinding::StorageBuffer {
        binding,
        buffer,
        read_only,
    }
}

fn vulkan_gpu() -> GpuContext {
    let gpu = crate::gpu::shared_gpu(Some(if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }));
    let info = gpu.adapter().get_info();
    assert_eq!(
        info.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    eprintln!("Compute adapter: {} ({:?})", info.name, info.device_type);
    gpu
}

fn assert_words(gpu: &GpuContext, buffer: &ComputeBuffer, expected: &[u32]) {
    let bytes = readback_compute_buffer(gpu, buffer, Duration::from_secs(10)).unwrap();
    assert_eq!(bytes, bytemuck::cast_slice::<u32, u8>(expected));
}

#[test]
fn compute_job_ceil_div_handles_partial_groups_and_large_extents() {
    use nara_render_core::gpu::compute::ComputeJob;
    assert_eq!(
        ComputeJob::workgroups_for_extent([65, 16, 7], [64, 8, 3]),
        [2, 2, 3]
    );
    assert_eq!(
        ComputeJob::workgroups_for_extent([u32::MAX, 0, 1], [2, 8, 4]),
        [1 << 31, 0, 1]
    );
}

#[test]
fn deformation_pool_isolates_hosts_and_retires_after_last_motion_reader() {
    use nara_render_core::gpu::{
        DeviceLifecycle, SubmissionTicket,
        compute::deformed_pool::{DeformationKey, DeformedVertexPool},
        mesh_asset::MeshKey,
    };
    let epoch = DeviceLifecycle::default().begin_request().unwrap();
    let ticket = |serial| SubmissionTicket { epoch, serial };
    let mesh = nara_asset::model::MeshAsset::new(
        vec![
            nara_core::Vec3::ZERO,
            nara_core::Vec3::X,
            nara_core::Vec3::Y,
        ],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap();
    let a = DeformationKey {
        mesh: MeshKey(Arc::new(mesh)),
        lod: 0,
        palette_owner: 17,
        palette_generation: 1,
        palette_slot: 0,
        morph_signature: 0,
        output_layout: 0,
        winding: 0,
    };
    let b = DeformationKey {
        palette_owner: 18,
        ..a.clone()
    };
    let mut pool = DeformedVertexPool::new(epoch, 768, &wgpu::Limits::default()).unwrap();
    let initial = pool.allocate(a.clone(), 3).unwrap();
    let other = pool.allocate(b.clone(), 3).unwrap();
    assert_ne!(initial.current, other.current);
    assert_eq!((pool.active_entries(), pool.active_bytes()), (2, 288));
    pool.commit(ticket(4)).unwrap();
    let next = pool.allocate(a.clone(), 3).unwrap();
    assert_eq!(next.previous.as_ref(), Some(&initial.current));
    assert!(pool.release(&a).is_err());
    assert!(pool.commit(ticket(4)).is_err());
    pool.commit(ticket(6)).unwrap();
    pool.retire_completed(5);
    assert_eq!(pool.retired_bytes(), 144);
    assert!(pool.allocate(a.clone(), 3).is_err());
    pool.retire_completed(6);
    assert_eq!(pool.retired_bytes(), 0);
    let reuse = pool.allocate(a.clone(), 3).unwrap();
    assert_eq!(reuse.current, initial.current);
    assert_eq!(reuse.previous, Some(next.current));
    pool.discard();
    pool.release(&a).unwrap();
    pool.release(&b).unwrap();
    pool.retire_completed(6);
    assert_eq!(
        (
            pool.active_entries(),
            pool.active_bytes(),
            pool.retired_bytes()
        ),
        (0, 0, 0)
    );
    assert_eq!(pool.allocate(a, 16).unwrap().current, 0..768);
}

#[test]
#[ignore = "requires native GPU"]
fn vulkan_compute_shader_asset_job_and_buffer_slice() {
    let gpu = vulkan_gpu();
    let (values, expected) = record_asset_job(&gpu);
    assert_words(&gpu, &values, &expected);
}

#[test]
fn noop_compute_asset_job_validates_slice_and_indirect_arguments() {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    gpu.device()
        .on_uncaptured_error(Arc::new(|error: wgpu::Error| panic!("{error}")));
    record_asset_job(&gpu);
}

fn record_asset_job(gpu: &GpuContext) -> (ComputeBuffer, [u32; 70]) {
    use nara_render_core::{
        gpu::{ComputeShader, compute::ComputeJob},
        shader::ComputeShaderAsset,
    };
    let cooked = ComputeShaderAsset::cook_wgsl(DOUBLE).unwrap();
    let asset = ComputeShaderAsset::from_cooked(&cooked).unwrap();
    assert!(ComputeShader::from_asset(gpu, &asset, Some("absent")).is_err());
    let pipeline = ComputeShader::from_asset(gpu, &asset, None).unwrap();
    drop(asset);
    let values = storage(gpu, 280);
    let mut expected = [9u32; 70];
    expected[64..69].copy_from_slice(&[1, 2, 3, 4, 5]);
    values.write_pod(gpu, 0, &expected).unwrap();
    let uniform = ComputeBuffer::new(
        gpu,
        "multiplier slice",
        260,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    )
    .unwrap();
    uniform.write_pod(gpu, 256, &[2u32]).unwrap();
    let mut graph = GpuComputeGraph::new();
    let indirect = ComputeBuffer::new(
        gpu,
        "indirect arguments",
        16,
        storage_usage() | wgpu::BufferUsages::INDIRECT,
    )
    .unwrap();
    indirect.write_pod(gpu, 0, &[0u32, 2, 1, 1]).unwrap();
    let mut record = |offset, size, indirect_offset: Option<u64>| {
        let values_group = [ComputeBinding::StorageBufferSlice {
            binding: 0,
            buffer: &values,
            offset,
            size: Some(size),
            read_only: false,
        }];
        let uniform_group = [ComputeBinding::UniformBufferSlice {
            binding: 3,
            buffer: &uniform,
            offset: 256,
            size: None,
        }];
        let job = ComputeJob::new(&pipeline, "double.compute.wesl")
            .bind_group(0, &values_group)
            .bind_group(1, &uniform_group);
        match indirect_offset {
            Some(offset) => job.dispatch_indirect(&indirect, offset),
            None => job.dispatch_for_count_1d(5),
        }
        .record(gpu, &mut graph)
    };
    for (offset, size) in [(1, 20), (256, 0), (256, 28), (u64::MAX, 4)] {
        assert!(record(offset, size, None).is_err());
    }
    for offset in [1, 8, u64::MAX] {
        assert!(record(256, 20, Some(offset)).is_err());
    }
    record(256, 20, None).unwrap();
    record(256, 20, Some(4)).unwrap();
    graph.submit(gpu).unwrap();
    expected[64..69].copy_from_slice(&[4, 8, 12, 16, 20]);
    (values, expected)
}

#[test]
fn noop_compute_rejects_incompatible_sampler_on_all_three_paths() {
    use nara_render_core::{
        ComputeBindingKind as Kind, ComputeBindingReflection, ComputeEntryReflection,
        gpu::{ComputeShader, compute::TypedComputeEntry},
        shader::{ComputeShaderAsset, ComputeShaderBinding, ComputeShaderBindingKind},
    };
    const SOURCE: &str = "@group(0) @binding(0) var s: sampler_comparison; @compute @workgroup_size(1) fn main(){ _=s; }";
    const ENTRY: TypedComputeEntry = TypedComputeEntry::new(
        ComputeEntryReflection {
            entry_point: "main",
            workgroup_size: [1; 3],
            workgroup_storage_bytes: 0,
            bindings: &[ComputeBindingReflection {
                group: 0,
                binding: 0,
                kind: Kind::Sampler,
            }],
        },
        &[ComputeShaderBinding {
            group: 0,
            binding: 0,
            kind: ComputeShaderBindingKind::Sampler { comparison: true },
        }],
        1,
    );
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let spec = pipeline(SOURCE);
    let asset =
        ComputeShaderAsset::from_cooked(&ComputeShaderAsset::cook_wgsl(SOURCE).unwrap()).unwrap();
    let ordinary = gpu.device().create_sampler(&Default::default());
    let comparison = gpu.device().create_sampler(&wgpu::SamplerDescriptor {
        compare: Some(wgpu::CompareFunction::Less),
        ..Default::default()
    });
    for shader in [
        spec.compile_prereflected(&gpu, &ENTRY).unwrap(),
        spec.compile(&gpu).unwrap(),
        ComputeShader::from_asset(&gpu, &asset, None).unwrap(),
    ] {
        let bind = |sampler: &wgpu::Sampler| {
            GpuComputeGraph::new().add_pass(
                &gpu,
                ComputePassSpec {
                    label: "comparison",
                    pipeline: &shader,
                    workgroups: [1; 3],
                    bind_groups: &[ComputeBindGroup {
                        group: 0,
                        bindings: &[ComputeBinding::Sampler {
                            binding: 0,
                            sampler,
                        }],
                    }],
                },
            )
        };
        assert!(matches!(
            bind(&ordinary),
            Err(WgpuRenderError::Validation(_))
        ));
        bind(&comparison).unwrap();
    }
}
