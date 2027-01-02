use super::*;
use crate::{FeatureDescriptor, FeatureTextureError, FeatureTextureRead, FeatureTextureWrite};
use nara_core::Mat4;
use nara_ecs::Entity;
use nara_render_core::{RenderTarget, RenderViewId, ViewMapping3d, ViewportRect};

const FIRST: GraphResourceKey = GraphResourceKey::new("test", "first");
const SECOND: GraphResourceKey = GraphResourceKey::new("test", "second");

struct Feature(FeatureDescriptor, Option<PooledTextureDescriptor>);

impl RenderFeature3d for Feature {
    fn descriptor(&self) -> FeatureDescriptor {
        self.0
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        self.1.or_else(|| {
            Some(PooledTextureDescriptor::target(
                view.viewport.extent(),
                wgpu::TextureFormat::Rgba16Float,
            ))
        })
    }
}

fn plan(descriptors: &[FeatureDescriptor]) -> Result<SharedPlan, WgpuRenderError> {
    let mut stages: [Vec<Box<dyn RenderFeature3d>>; 4] = Default::default();
    for &descriptor in descriptors {
        stages[descriptor.stage as usize].push(Box::new(Feature(descriptor, None)));
    }
    SharedPlan::new(stages.each_ref().map(Vec::as_slice), &view(), true)
}

fn view() -> ExtractedView {
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        ViewportRect::new(3, 6, 16, 16).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        None,
    )
}

fn assert_error(descriptors: &[FeatureDescriptor], kind: ErrorKind) -> FeatureTextureError {
    let Err(WgpuRenderError::Pass(error)) = plan(descriptors) else {
        panic!("expected a feature texture error");
    };
    let error = error.downcast_ref::<FeatureTextureError>().unwrap();
    assert_eq!(error.kind, kind);
    *error
}

#[test]
fn feature_writes_cannot_alias_internal_attachments() {
    const WRITES: &[&[FeatureTextureWrite]] = &[
        &[FeatureTextureWrite {
            key: texture::NORMAL,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::VELOCITY,
            hook: FeatureHook::Compute,
        }],
        &[FeatureTextureWrite {
            key: texture::DEPTH,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::OIT_ACCUM,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::OIT_REVEAL,
            hook: FeatureHook::Prepare,
        }],
        &[FeatureTextureWrite {
            key: texture::FEATURE_SCRATCH.indexed(3),
            hook: FeatureHook::Prepare,
        }],
    ];
    for &shared_writes in WRITES {
        let feature = FeatureDescriptor {
            shared_writes,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        };
        let error = assert_error(&[feature], ErrorKind::ReservedAttachment);
        assert_eq!(error.key, shared_writes[0].key);
    }
}

#[test]
fn read_only_features_cannot_read_a_later_color_stage_or_hook() {
    let consumer = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Prepare,
            optional: true,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let mut producer = FeatureDescriptor {
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::Prepare,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::OpaqueComposite)
    };
    let error = assert_error(&[consumer, producer], ErrorKind::PrematureRead);
    assert_eq!(error.key, FIRST);
    assert_eq!(error.consumer.stage, RenderFeature3dStage::AfterOpaque);
    assert_eq!(
        error.producer.unwrap().stage,
        RenderFeature3dStage::OpaqueComposite
    );

    producer.stage = consumer.stage;
    let error = assert_error(&[consumer, producer], ErrorKind::PrematureRead);
    assert_eq!(error.consumer.hook, FeatureHook::Prepare);
    assert_eq!(error.producer.unwrap().index, 1);
    assert!(plan(&[producer, consumer]).is_ok());
}

#[test]
fn required_missing_producers_error_and_optional_inputs_fall_back() {
    let mut consumer = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Draw,
            optional: false,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    };
    let error = assert_error(&[consumer], ErrorKind::MissingProducer);
    assert_eq!(error.consumer.hook, FeatureHook::Draw);
    assert!(error.producer.is_none());
    consumer.shared_reads = &[FeatureTextureRead {
        key: FIRST,
        hook: FeatureHook::Draw,
        optional: true,
    }];
    assert!(plan(&[consumer]).unwrap().reads.is_empty());
}

#[test]
fn compute_dependencies_reorder_producers_and_report_cycles() {
    let mut first = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: SECOND,
            hook: FeatureHook::Compute,
            optional: false,
        }],
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::Compute,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let second = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Compute,
            optional: false,
        }],
        shared_writes: &[FeatureTextureWrite {
            key: SECOND,
            hook: FeatureHook::Compute,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    };
    let error = assert_error(&[first, second], ErrorKind::Cycle);
    assert_eq!(error.consumer.hook, FeatureHook::Compute);
    assert_eq!(error.producer.unwrap().hook, FeatureHook::Compute);
    first.shared_reads = &[];
    assert_eq!(plan(&[second, first]).unwrap().order, [(0, 0), (3, 0)]);
}

#[test]
fn screen_lighting_outputs_validate_producer_and_descriptor() {
    use wgpu::{TextureDimension, TextureFormat, TextureUsages as Usage, TextureViewDimension};

    let view = view();
    let extent = nara_render_core::Extent2d::new(19, 22).unwrap();
    for (compute, prepare, format, usage) in [
        (
            &[FeatureTextureWrite {
                key: Render3dShared::CONTACT_SHADOWS,
                hook: FeatureHook::Compute,
            }][..],
            &[FeatureTextureWrite {
                key: Render3dShared::CONTACT_SHADOWS,
                hook: FeatureHook::Prepare,
            }][..],
            TextureFormat::R32Float,
            Usage::STORAGE_BINDING,
        ),
        (
            &[FeatureTextureWrite {
                key: Render3dShared::SCREEN_INDIRECT,
                hook: FeatureHook::Compute,
            }][..],
            &[FeatureTextureWrite {
                key: Render3dShared::SCREEN_INDIRECT,
                hook: FeatureHook::Prepare,
            }][..],
            TextureFormat::Rgba16Float,
            Usage::STORAGE_BINDING | Usage::TEXTURE_BINDING,
        ),
    ] {
        let make = |desc, writes| {
            let features: [Box<dyn RenderFeature3d>; 1] = [Box::new(Feature(
                FeatureDescriptor {
                    shared_writes: writes,
                    ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
                },
                Some(desc),
            ))];
            SharedPlan::new([&features, &[], &[], &[]], &view, false)
        };
        let valid = PooledTextureDescriptor {
            usage,
            ..PooledTextureDescriptor::target(extent, format)
        };
        assert!(make(valid, compute).is_ok());
        if compute[0].key == Render3dShared::SCREEN_INDIRECT {
            let srgb = PooledTextureDescriptor {
                format: TextureFormat::Rgba8UnormSrgb,
                ..valid
            };
            let Err(WgpuRenderError::Pass(error)) = make(srgb, compute) else {
                panic!("sRGB output cannot be a storage texture")
            };
            assert_eq!(
                error.downcast_ref::<FeatureTextureError>().unwrap().kind,
                ErrorKind::InvalidUsage
            );
            assert!(
                make(
                    PooledTextureDescriptor {
                        usage: Usage::TEXTURE_BINDING | Usage::RENDER_ATTACHMENT,
                        ..srgb
                    },
                    compute
                )
                .is_ok()
            );
        }
        let mut too_small = valid;
        too_small.size.height -= 1;
        let mut array = valid;
        array.size.depth_or_array_layers = 2;
        for (descriptor, writes, kind) in [
            (valid, prepare, ErrorKind::InvalidWriteHook),
            (
                PooledTextureDescriptor {
                    dimension: TextureDimension::D3,
                    ..valid
                },
                compute,
                ErrorKind::InvalidDimension,
            ),
            (
                PooledTextureDescriptor {
                    view_dimension: Some(TextureViewDimension::D2Array),
                    ..valid
                },
                compute,
                ErrorKind::InvalidDimension,
            ),
            (array, compute, ErrorKind::InvalidDimension),
            (
                PooledTextureDescriptor {
                    sample_count: 4,
                    ..valid
                },
                compute,
                ErrorKind::InvalidSampleCount,
            ),
            (
                PooledTextureDescriptor {
                    mip_level_count: 2,
                    ..valid
                },
                compute,
                ErrorKind::InvalidMipCount,
            ),
            (
                PooledTextureDescriptor {
                    format: TextureFormat::Rgba8Uint,
                    ..valid
                },
                compute,
                ErrorKind::InvalidFormat,
            ),
            (
                PooledTextureDescriptor {
                    usage: Usage::TEXTURE_BINDING,
                    ..valid
                },
                compute,
                ErrorKind::InvalidUsage,
            ),
            (too_small, compute, ErrorKind::InvalidExtent),
        ] {
            let Err(WgpuRenderError::Pass(error)) = make(descriptor, writes) else {
                panic!("expected {kind:?}")
            };
            let error = error.downcast_ref::<FeatureTextureError>().unwrap();
            assert_eq!(error.key, compute[0].key);
            assert_eq!(error.kind, kind);
        }
    }
}

#[test]
fn compute_only_rejects_raster_flags_even_without_shadow_cascades() {
    for flag in [
        FeatureFlags::DEPTH_PREPASS,
        FeatureFlags::CAST_SHADOWS,
        FeatureFlags::CAST_LOCAL_SHADOWS,
        FeatureFlags::WRITE_SURFACE_NORMALS,
        FeatureFlags::WRITE_SURFACE_VELOCITY,
        FeatureFlags::WRITE_REACTIVE_MASK,
        FeatureFlags::WRITE_BLOOM_MASK,
        FeatureFlags::SCENE_COLOR,
        FeatureFlags::OPAQUE_DEPTH,
        FeatureFlags::SCENE_LIGHTING,
        FeatureFlags::DIRECTIONAL_COOKIES,
        FeatureFlags::LATE_DRAW,
    ] {
        let descriptor = FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY | flag,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        };
        let features: [Box<dyn RenderFeature3d>; 1] = [Box::new(Feature(descriptor, None))];
        let Err(WgpuRenderError::Pass(error)) =
            SharedPlan::new([&features, &[], &[], &[]], &view(), false)
        else {
            panic!("accepted COMPUTE_ONLY with {flag:?}");
        };
        assert_eq!(
            error
                .downcast_ref::<crate::ComputeOnlyFeatureError>()
                .unwrap()
                .flags,
            flag
        );
    }
}

#[test]
fn shadow_prepare_can_read_but_cannot_produce_transient_textures() {
    let mut descriptor = FeatureDescriptor {
        flags: FeatureFlags::CAST_SHADOWS,
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::ShadowPrepare,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let error = assert_error(&[descriptor], ErrorKind::InvalidWriteHook);
    assert_eq!(error.key, FIRST);
    assert_eq!(error.consumer.hook, FeatureHook::ShadowPrepare);
    descriptor.shared_writes = &[];
    descriptor.shared_reads = &[FeatureTextureRead {
        key: FIRST,
        hook: FeatureHook::ShadowPrepare,
        optional: true,
    }];
    assert!(plan(&[descriptor]).is_ok());
}

#[test]
fn transparent_hook_reads_and_stock_transparent_steps_resolve_consistently() {
    let producer = FeatureDescriptor {
        shared_writes: &[FeatureTextureWrite {
            key: FIRST,
            hook: FeatureHook::Compute,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    };
    let consumer = FeatureDescriptor {
        shared_reads: &[FeatureTextureRead {
            key: FIRST,
            hook: FeatureHook::Transparent,
            optional: false,
        }],
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    };
    let shared_plan = plan(&[producer, consumer]).expect("transparent shared read plans cleanly");
    assert!(shared_plan.reads.contains(&(TRANSPARENT, FIRST)));
    assert!(shared_plan.stock_reads(TRANSPARENT_Z_WRITE, crate::AtmosphereLut::TEXTURE));
    assert!(shared_plan.stock_reads(TRANSPARENT_PRE_OIT, crate::AtmosphereLut::TEXTURE));
    assert!(shared_plan.stock_reads(TRANSPARENT, crate::AtmosphereLut::TEXTURE));
}

#[cfg(not(target_family = "wasm"))]
mod compiled {
    use super::*;
    use crate::{AtmosphereLut, Camera, CameraProjection, Mesh3d, ViewMetadata, geometry};
    use nara_core::{Color, Vec3};
    use nara_ecs::{Schedule, World};
    use nara_render_core::{
        ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderLayerMask, ViewPipelineId, build_image_render_frame_packet,
        gpu::{
            GraphPass, PostProcessPass, PostProcessStage, PostProcessViewScope,
            RenderGraphInspection, RenderInput, RenderMemoryBudget, RenderPassContext, Renderer,
        },
    };
    use nara_render_data::{CameraPipeline, Pbr3dCameraConfig};
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    struct Fog;
    impl RenderFeature3d for Fog {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                shared_writes: &[FeatureTextureWrite {
                    key: AtmosphereLut::TEXTURE,
                    hook: FeatureHook::Prepare,
                }],
                ..FeatureDescriptor::new(RenderFeature3dStage::OpaqueComposite)
            }
        }
        fn publish_view_metadata(&self, _: &ExtractedView, metadata: &mut ViewMetadata) {
            metadata.insert(AtmosphereLut {
                range: [1., 16., 1., 16f32.ln()],
                ..Default::default()
            });
        }
        fn texture_descriptor(
            &self,
            _: &ExtractedView,
            _: GraphResourceKey,
        ) -> Option<PooledTextureDescriptor> {
            Some(PooledTextureDescriptor {
                size: wgpu::Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 4,
                },
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                dimension: wgpu::TextureDimension::D3,
                view_dimension: Some(wgpu::TextureViewDimension::D3),
                ..PooledTextureDescriptor::target(
                    Extent2d::new(4, 4).unwrap(),
                    wgpu::TextureFormat::Rgba16Float,
                )
            })
        }
    }

    struct TemporalProbe;
    impl PostProcessPass for TemporalProbe {
        fn required_view_transients(&self) -> &[&'static str] {
            &[
                Render3dShared::VELOCITY_LABEL,
                Render3dShared::REACTIVE_MASK_LABEL,
            ]
        }
        fn record(&mut self, _: &mut RenderPassContext<'_>, pass: GraphPass<'_>) -> GpuResult {
            assert_eq!(
                pass.read(1)?.target.format,
                nara_render_core::gpu::TEMPORAL_VELOCITY_FORMAT
            );
            assert_eq!(
                pass.read(2)?.target.format,
                nara_render_core::gpu::REACTIVE_MASK_FORMAT
            );
            Ok(())
        }
    }
    struct Normals;
    impl PostProcessPass for Normals {
        fn view_scope(&self, _: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
            PostProcessViewScope::Views(vec![frame.views()[0].id])
        }
        fn required_view_transients(&self) -> &[&'static str] {
            &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
        }
        fn record(&mut self, _: &mut RenderPassContext<'_>, pass: GraphPass<'_>) -> GpuResult {
            pass.read(1)?;
            pass.read(2)?;
            Ok(())
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Scene {
        Foundry,
        ZeroMask,
        OpaqueOnly,
        Both,
        Snapshots,
    }

    // Run extraction, ViewGraph planning, physical slot compilation and recording together.
    fn inspect(scene: Scene, msaa: MsaaSamples, check: impl FnOnce(&RenderGraphInspection)) {
        let gpu = crate::gpu::gpu_driven::noop_gpu(Some(wgpu::Features::empty()));
        let mut world = World::new();
        world.insert_resource(RenderMemoryBudget::desktop());
        let extent = Extent2d::new(32, 32).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let projection = CameraProjection::Perspective {
            fov_y: 1.,
            near: 0.1,
            far: None,
        };
        let camera = world
            .spawn((
                Camera {
                    target,
                    projection,
                    pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                        msaa,
                        ..Default::default()
                    }),
                    ..Camera::pbr_3d()
                },
                Transform::default(),
            ))
            .id();
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
            Transform::from_translation(Vec3::new(0., 0., -3.)),
        ));
        if matches!(scene, Scene::Foundry | Scene::ZeroMask) {
            world
                .entity_mut(camera)
                .insert(crate::MotionVectors3d { enabled: true });
        }
        if scene == Scene::Foundry {
            world.insert_resource(crate::GpuDrivenConfig::new(crate::GpuDrivenMode::Indirect));
            let glass = crate::Material3dAsset::new(crate::Material3dDescriptor {
                transmission_factor: 0.8,
                thickness_factor: 0.1,
                ..Default::default()
            })
            .unwrap();
            world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
                Transform::from_translation(Vec3::new(0., 0., -3.)),
                crate::StandardMaterial::from_asset(std::sync::Arc::new(glass)),
            ));
        }
        if scene == Scene::Both {
            use nara_asset::{
                BlendMode,
                model::{AlphaMode, MToonDescriptor, ShadingModel3d},
            };
            let material = crate::Material3dAsset::new(crate::Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                alpha_mode: AlphaMode::Blend(BlendMode::Straight),
                mtoon: Some(Box::new(MToonDescriptor {
                    transparent_with_z_write: true,
                    ..Default::default()
                })),
                ..Default::default()
            })
            .unwrap();
            world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.5)).unwrap()),
                Transform::from_translation(Vec3::new(0., 0., -2.)),
                crate::StandardMaterial::from_asset(std::sync::Arc::new(material)),
            ));
        }
        register_spatial(&mut world);
        let mut spatial = Schedule::default();
        spatial.add_systems(propagate_spatial);
        spatial.run(&mut world);
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            RenderLayerMask::DEFAULT,
            target,
            viewport,
            projection.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            0,
            Some(Color::BLACK),
        ));
        let packet = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        pass.register_feature(Fog);
        if scene == Scene::Foundry {
            pass.driven.enable_noop_culling(&gpu);
        }
        if scene == Scene::Snapshots {
            for stage in [
                RenderFeature3dStage::BeforeTransparent,
                RenderFeature3dStage::AfterTransparent,
            ] {
                pass.register_feature(Feature(
                    FeatureDescriptor {
                        flags: FeatureFlags::OPAQUE_DEPTH,
                        ..FeatureDescriptor::new(stage)
                    },
                    None,
                ));
            }
        }
        let registry = renderer.passes_mut();
        let pipeline = ViewPipelineId::RENDER_3D;
        registry.register_view_pass(pipeline, pass).unwrap();
        if scene == Scene::Foundry {
            world
                .entity_mut(camera)
                .insert(crate::SsrSettings::default());
            registry
                .register_pipeline_post_process(
                    pipeline,
                    PassId("nara.3d.ssr"),
                    PostProcessStage::BeforeTransparent,
                    nara_post_process_3d::SsrPass::new([
                        Render3dShared::SSR_DEPTH_LABEL,
                        Render3dShared::SSR_SURFACE_LABEL,
                        Render3dShared::SSR_F0_LABEL,
                        Render3dShared::SSR_ENVIRONMENT_LABEL,
                    ]),
                )
                .unwrap();
        }
        if matches!(scene, Scene::Foundry | Scene::ZeroMask) {
            registry
                .register_pipeline_post_process(
                    pipeline,
                    PassId("test.temporal"),
                    PostProcessStage::AfterView,
                    TemporalProbe,
                )
                .unwrap();
        }
        if matches!(scene, Scene::OpaqueOnly | Scene::Both) {
            registry
                .register_pipeline_post_process(
                    pipeline,
                    PassId("test.opaque"),
                    PostProcessStage::BeforeTransparent,
                    Normals,
                )
                .unwrap();
        }
        if scene != Scene::OpaqueOnly {
            registry
                .register_pipeline_post_process(
                    pipeline,
                    PassId("test.final"),
                    PostProcessStage::AfterView,
                    Normals,
                )
                .unwrap();
        }
        let input = RenderInput::capture(&world, packet.clone());
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        let graph = report.graph_inspection(packet.target()).unwrap();
        check(graph);
    }

    fn index(graph: &RenderGraphInspection, name: &str) -> usize {
        graph
            .passes
            .iter()
            .position(|pass| pass.name == name)
            .unwrap_or_else(|| panic!("missing {name}\n{}", graph.to_summary_text()))
    }

    #[track_caller]
    fn edge(graph: &RenderGraphInspection, from: usize, to: usize, name: &str) {
        assert!(
            from < to
                && graph.edges.iter().any(|e| e.from == from
                    && e.to == to
                    && graph.resources[e.resource].name == name),
            "missing {from} -> {to} via {name}\n{}",
            graph.to_summary_text()
        );
    }

    #[test]
    fn e14_empty_mask_is_zero_and_does_not_alias_scene_color() {
        inspect(Scene::ZeroMask, MsaaSamples::Off, |graph| {
            let clear = index(graph, "nara.reactive.zero");
            edge(
                graph,
                clear,
                index(graph, "3d.export_reactive"),
                nara_render_core::gpu::REACTIVE_MASK.name,
            );
            assert_eq!(
                graph
                    .passes
                    .iter()
                    .filter(|p| p.name == "nara.reactive.zero")
                    .count(),
                1
            );
        });
    }

    #[test]
    fn e15_foundry_x4_indirect_glass_final_normals_follow_ssr_and_fog() {
        inspect(Scene::Foundry, MsaaSamples::X4, |graph| {
            let reflectance = index(graph, "3d.reflectance");
            let ssr = index(graph, "nara.3d.ssr");
            for label in Render3dShared::SSR_COLORS
                .into_iter()
                .chain([Render3dShared::DEPTH_LABEL])
            {
                edge(graph, reflectance, ssr, label);
            }
            let delta = index(graph, "3d.ssr_msaa_delta");
            edge(graph, ssr, delta, "post.color");
            let fog = index(graph, "3d.opaque_composite");
            edge(graph, delta, fog, texture::COLOR.name);
            assert!(index(graph, "3d.cull_main") < reflectance);
            let glass = index(graph, "3d.scene_color_mips");
            assert!(fog < glass && glass < index(graph, "3d.material_reactive"));
            assert!(
                glass
                    < graph
                        .passes
                        .iter()
                        .rposition(|p| p.name == "3d.velocity_samples")
                        .unwrap()
            );
            assert!(graph.passes.iter().all(|p| p.name != "nara.reactive.zero"));
            check_normals(graph, false, true, MsaaSamples::X4);
        });
    }

    #[test]
    fn opaque_normals_precede_fog_at_one_and_four_samples() {
        for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
            inspect(Scene::OpaqueOnly, msaa, |graph| {
                check_normals(graph, true, false, msaa)
            });
        }
    }

    #[test]
    fn transparent_depth_writes_split_opaque_and_final_normals() {
        inspect(Scene::Both, MsaaSamples::X4, |graph| {
            check_normals(graph, true, true, MsaaSamples::X4);
            let transparent = index(graph, "3d.transparent_z_write");
            edge(
                graph,
                index(graph, "3d.opaque_composite"),
                transparent,
                AtmosphereLut::TEXTURE.name,
            );
            let last = graph
                .passes
                .iter()
                .rposition(|p| p.name == "3d.shading_normals")
                .unwrap();
            edge(graph, transparent, last, texture::DEPTH.name);
        });
    }

    fn check_normals(
        graph: &RenderGraphInspection,
        opaque: bool,
        final_consumer: bool,
        msaa: MsaaSamples,
    ) {
        let fog = index(graph, "3d.opaque_composite");
        let lut = AtmosphereLut::TEXTURE.name;
        assert!(graph.passes[fog].writes.contains(&lut));
        let passes = |name: &str| {
            graph
                .passes
                .iter()
                .enumerate()
                .filter_map(|(i, p)| (p.name == name).then_some(i))
                .collect::<Vec<_>>()
        };
        let replay = passes("3d.shading_normals");
        let resolve = passes("3d.shading_normals_resolve");
        let expected = if msaa == MsaaSamples::Off {
            0
        } else {
            usize::from(opaque) + usize::from(final_consumer)
        };
        assert_eq!(replay.len(), expected);
        assert_eq!(resolve.len(), expected);
        for (&start, &end) in replay.iter().zip(&resolve) {
            edge(graph, start, end, texture::NORMAL.name);
        }
        if opaque {
            let consumer = index(graph, "test.opaque");
            assert!(consumer < fog);
            let producer = if msaa == MsaaSamples::Off {
                index(graph, "3d.opaque_sky")
            } else {
                assert!(!graph.passes[replay[0]].reads.contains(&lut));
                resolve[0]
            };
            edge(graph, producer, consumer, Render3dShared::NORMAL_LABEL);
        }
        if final_consumer {
            edge(graph, fog, *replay.last().unwrap(), lut);
            edge(
                graph,
                *resolve.last().unwrap(),
                index(graph, "test.final"),
                Render3dShared::NORMAL_LABEL,
            );
        }
    }

    #[test]
    fn depth_snapshots_share_one_slot_after_each_surface_update() {
        inspect(Scene::Snapshots, MsaaSamples::Off, |graph| {
            let snapshots = graph
                .resources
                .iter()
                .filter(|r| r.name == texture::DEPTH_SNAPSHOT.name)
                .collect::<Vec<_>>();
            let [before, after] = snapshots.as_slice() else {
                panic!("{}", graph.to_summary_text())
            };
            assert!(before.alias_group.is_some());
            assert_eq!(before.alias_group, after.alias_group);
            assert!(before.last_pass < after.first_pass);
            for (snapshot, copy, draw) in [
                (
                    before,
                    "3d.before_transparent_depth_copy",
                    "3d.before_transparent",
                ),
                (after, "3d.feature_depth_copy", "3d.after_transparent"),
            ] {
                assert_eq!(snapshot.first_pass, index(graph, copy));
                assert_eq!(
                    graph.passes[snapshot.last_pass].name,
                    "3d.feature_depth_surfaces"
                );
                edge(
                    graph,
                    snapshot.first_pass,
                    index(graph, draw),
                    snapshot.name,
                );
                edge(
                    graph,
                    snapshot.first_pass,
                    snapshot.last_pass,
                    snapshot.name,
                );
                edge(
                    graph,
                    index(graph, draw),
                    snapshot.last_pass,
                    texture::DEPTH.name,
                );
            }
            edge(
                graph,
                after.last_pass,
                index(graph, "test.final"),
                Render3dShared::NORMAL_LABEL,
            );
        });
    }

    #[test]
    fn msaa_feature_bloom_mask_runs_at_4x_before_resolve() {
        struct BloomMaskConsumer;
        impl PostProcessPass for BloomMaskConsumer {
            fn view_scope(&self, _: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
                PostProcessViewScope::Views(vec![frame.views()[0].id])
            }
            fn required_view_transients(&self) -> &[&'static str] {
                &[Render3dShared::BLOOM_MASK_LABEL]
            }
            fn record(&mut self, _: &mut RenderPassContext<'_>, pass: GraphPass<'_>) -> GpuResult {
                pass.read(1)?;
                Ok(())
            }
        }

        for with_exempt_mesh in [false, true] {
            let gpu = crate::gpu::gpu_driven::noop_gpu(Some(wgpu::Features::empty()));
            let mut world = World::new();
            world.insert_resource(RenderMemoryBudget::desktop());
            let extent = Extent2d::new(32, 32).unwrap();
            let image =
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
            let target = RenderTarget::Image(image.image());
            let viewport = ViewportRect::from_extent(extent).unwrap();
            let projection = CameraProjection::Perspective {
                fov_y: 1.,
                near: 0.1,
                far: None,
            };
            let camera = world
                .spawn((
                    Camera {
                        target,
                        projection,
                        pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                            msaa: MsaaSamples::X4,
                            ..Default::default()
                        }),
                        ..Camera::pbr_3d()
                    },
                    Transform::default(),
                ))
                .id();
            let material = crate::StandardMaterial::default()
                .bloom_contribution(if with_exempt_mesh { 0.0 } else { 1.0 });
            world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
                Transform::from_translation(Vec3::new(0., 0., -3.)),
                material,
            ));
            register_spatial(&mut world);
            let mut spatial = Schedule::default();
            spatial.add_systems(propagate_spatial);
            spatial.run(&mut world);
            let mut views = ExtractedViews::default();
            views.push(ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                RenderLayerMask::DEFAULT,
                target,
                viewport,
                projection.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
                0,
                Some(Color::BLACK),
            ));
            let packet = build_image_render_frame_packet(
                RenderFrameSourceGeneration::try_acquire().unwrap(),
                1,
                &views,
                image,
            )
            .unwrap()
            .unwrap();
            let mut renderer = Renderer::new(gpu);
            let mut pass = Gpu3dPass::default();
            pass.register_feature(Feature(
                FeatureDescriptor {
                    flags: FeatureFlags::WRITE_BLOOM_MASK,
                    ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
                },
                None,
            ));
            let registry = renderer.passes_mut();
            let pipeline = ViewPipelineId::RENDER_3D;
            registry.register_view_pass(pipeline, pass).unwrap();
            registry
                .register_pipeline_post_process(
                    pipeline,
                    PassId("test.bloom"),
                    PostProcessStage::AfterView,
                    BloomMaskConsumer,
                )
                .unwrap();
            let input = RenderInput::capture(&world, packet.clone());
            let (_, report) = renderer.render_to_image(&world, &input).unwrap();
            renderer.poll_gpu().unwrap();
            renderer.check_errors().unwrap();
            let graph = report.graph_inspection(packet.target()).unwrap();

            let feature_msaa = index(graph, "3d.feature_bloom_mask_samples");
            let resolve = index(graph, "3d.bloom_mask_resolve");
            let consumer = index(graph, "test.bloom");
            assert!(
                feature_msaa < resolve,
                "4x feature bloom mask must execute before resolve:\n{}",
                graph.to_summary_text()
            );
            assert!(
                graph
                    .passes
                    .iter()
                    .all(|p| p.name != "3d.feature_bloom_mask"),
                "1x feature bloom mask must not run under 4x MSAA:\n{}",
                graph.to_summary_text()
            );
            assert!(
                graph.edges.iter().all(|e| {
                    !(e.to == feature_msaa
                        && graph.resources[e.resource].name == texture::DEPTH.name
                        && graph.passes[e.from].name == "3d.depth_resolve")
                }),
                "4x feature bloom mask must read 4x raster depth, not resolved depth:\n{}",
                graph.to_summary_text()
            );
            edge(graph, feature_msaa, resolve, texture::BLOOM_MASK.name);
            edge(graph, resolve, consumer, Render3dShared::BLOOM_MASK_LABEL);
            if with_exempt_mesh {
                let mesh = index(graph, Render3dShared::BLOOM_MASK_LABEL);
                assert!(mesh < feature_msaa);
                edge(graph, mesh, feature_msaa, texture::BLOOM_MASK.name);
            } else {
                assert!(
                    graph
                        .passes
                        .iter()
                        .all(|p| p.name != Render3dShared::BLOOM_MASK_LABEL),
                    "feature-only MSAA bloom mask must not schedule mesh bloom mask pass:\n{}",
                    graph.to_summary_text()
                );
            }
        }
    }
}

#[test]
fn reactive_only_skips_feature_normals_and_velocity() {
    let plan = plan(&[FeatureDescriptor {
        flags: FeatureFlags::WRITE_REACTIVE_MASK,
        ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }])
    .unwrap();
    let passes: Vec<_> = super::super::surface_passes(plan.surface_writes, [true; 4])
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        passes,
        [nara_render_core::graph::PassId(
            crate::Render3dShared::REACTIVE_MASK_LABEL
        )]
    );
}

#[test]
fn bloom_mask_feature_honors_per_view_opt_in_and_consumer_presence() {
    struct DynamicBloomFeature(bool);
    impl RenderFeature3d for DynamicBloomFeature {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                flags: FeatureFlags::WRITE_BLOOM_MASK,
                ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }
        fn writes_bloom_mask_for_view(&self, _view: &ExtractedView) -> bool {
            self.0
        }
    }

    let inactive: [Box<dyn RenderFeature3d>; 1] = [Box::new(DynamicBloomFeature(false))];
    let inactive_plan = SharedPlan::new([&inactive, &[], &[], &[]], &view(), false).unwrap();
    assert!(
        super::super::surface_passes(inactive_plan.surface_writes, [true; 4])
            .next()
            .is_none(),
        "dynamic feature returning false must not schedule 3d.bloom_mask"
    );

    let active: [Box<dyn RenderFeature3d>; 1] = [Box::new(DynamicBloomFeature(true))];
    let active_plan = SharedPlan::new([&active, &[], &[], &[]], &view(), false).unwrap();
    // Without a bloom consumer (4th bool = false), no pass is scheduled.
    assert!(
        super::super::surface_passes(active_plan.surface_writes, [true, true, true, false])
            .next()
            .is_none()
    );
    let passes: Vec<_> = super::super::surface_passes(active_plan.surface_writes, [true; 4])
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        passes,
        [nara_render_core::graph::PassId("3d.feature_bloom_mask")]
    );
}
