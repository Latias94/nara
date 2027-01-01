#![cfg(not(target_family = "wasm"))]

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
};

use nara_app::profiling::RuntimeBudgetSnapshot;
use nara_core::{Aabb3d, Color, Mat4, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    Camera, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureFlags, FeatureHook,
    FeatureTextureRead, Gpu3dPass, MsaaSamples, PointLight, RenderFeature3d,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dStage, ShadowConfig3d,
    SpotLight, ViewBlackboard,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrame, RenderFrameBuilder,
    RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderViewId, ViewportRect,
    gpu::{
        GpuAllocationId, GpuContext, GraphResourceKey, PooledTextureDescriptor, RasterPipeline,
        RenderFrameOutput, RenderReport, Renderer, SubmissionPassContext, SubmissionPassPlan,
        WgpuRenderError, bind_group, binding, depth_state, texture_binding,
    },
    graph::PassId,
};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use super::common::{ImageReadback, capture_pixels, wait_for_submission};

const FIELD: GraphResourceKey = GraphResourceKey::new("test.world", "previsibility_field");
const PRE_VISIBILITY: PassId = PassId("3d.pre_visibility");
const A: u32 = 1;
const B: u32 = 3;
const KEEP: u32 = 0;
type TileEvent = (RenderViewId, usize, ViewportRect, bool);

const SHADER: &str = r"
    @group(0) @binding(0) var dst: texture_storage_2d<r32uint, write>;
    @group(0) @binding(1) var<uniform> pattern: u32;
    @compute @workgroup_size(1) fn update() {
        textureStore(dst, vec2i(0), vec4u(pattern, 0u, 0u, 0u));
    }

    @group(0) @binding(0) var field: texture_2d<u32>;
    @group(0) @binding(1) var shadow: texture_depth_2d_array;
    fn position(i: u32) -> vec2f {
        return array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0))[i];
    }
    @vertex fn shadow_vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
        let depth = f32(textureLoad(field, vec2i(0), 0).x) * 0.25;
        return vec4f(position(i), depth, 1.0);
    }
    @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
        return vec4f(position(i), 1.0, 1.0);
    }
    @fragment fn opaque_fragment() -> @location(0) vec4f {
        let value = textureLoad(field, vec2i(0), 0).x;
        let depth = textureLoad(shadow, vec2i(0), 0, 0);
        return vec4f(f32(value == 1u), f32(depth == f32(value) * 0.25), f32(value == 3u), 1.0);
    }
";

#[derive(Default)]
struct Controls {
    pattern: AtomicU32,
    reject: AtomicBool,
    trace: Mutex<Vec<Event>>,
    atlas: Mutex<Vec<TileEvent>>,
}

#[derive(Debug)]
enum Event {
    Producer {
        previous: Option<u64>,
        staged: Option<GpuAllocationId>,
    },
    View {
        hook: FeatureHook,
        view: RenderViewId,
        allocation: GpuAllocationId,
        generation: u64,
        tile: u32,
    },
}

struct FieldProducer {
    controls: Arc<Controls>,
    pipeline: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    groups: HashMap<GpuAllocationId, wgpu::BindGroup>,
}

impl RenderFeature3d for FieldProducer {
    fn name(&self) -> &'static str {
        PRE_VISIBILITY.0
    }
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
    }

    fn plan_pre_visibility(
        &self,
        pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self.controls.pattern.load(Relaxed) == KEEP {
            pass.publish_committed(FIELD)
        } else {
            pass.write_texture(
                FIELD,
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    ..PooledTextureDescriptor::target(
                        Extent2d::new(1, 1).unwrap(),
                        wgpu::TextureFormat::R32Uint,
                    )
                },
            )
        }
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let pattern = self.controls.pattern.load(Relaxed);
        let event = if pattern == KEEP {
            Event::Producer {
                previous: None,
                staged: None,
            }
        } else {
            let previous = gpu.previous(FIELD)?.map(|field| field.generation);
            let dst = gpu.write(FIELD)?;
            let allocation = dst.allocation_id.unwrap();
            let group = self.groups.entry(allocation).or_insert_with(|| {
                bind_group(
                    gpu.device(),
                    "update world field",
                    &self.pipeline.get_bind_group_layout(0),
                    &[
                        texture_binding(0, dst.target.view),
                        binding(1, self.params.as_entire_binding()),
                    ],
                )
            });
            {
                let mut compute = gpu.encoder.begin_compute_pass(&Default::default());
                compute.set_pipeline(&self.pipeline);
                compute.set_bind_group(0, &*group, &[]);
                compute.dispatch_workgroups(1, 1, 1);
            }
            gpu.publish_write(FIELD, &[pattern])?;
            Event::Producer {
                previous,
                staged: Some(allocation),
            }
        };
        self.controls.trace.lock().unwrap().push(event);
        Ok(())
    }
}

struct FieldReader {
    controls: Arc<Controls>,
    shadow: wgpu::RenderPipeline,
    opaque: wgpu::RenderPipeline,
    shadow_groups: HashMap<GpuAllocationId, wgpu::BindGroup>,
    opaque_groups: HashMap<(GpuAllocationId, GpuAllocationId), wgpu::BindGroup>,
    active_opaque: Option<wgpu::BindGroup>,
}

impl FieldReader {
    fn observe(
        &self,
        board: &ViewBlackboard<'_, '_>,
        hook: FeatureHook,
    ) -> Result<(), WgpuRenderError> {
        let field = board.submission_field(FIELD)?.unwrap();
        self.controls.trace.lock().unwrap().push(Event::View {
            hook,
            view: board.attachments().view.id,
            allocation: field.texture.allocation_id.unwrap(),
            generation: field.generation,
            tile: field.dirty_tiles[0],
        });
        Ok(())
    }
}

impl RenderFeature3d for FieldReader {
    fn descriptor(&self) -> FeatureDescriptor {
        const READS: &[FeatureTextureRead] = &[
            FeatureTextureRead {
                key: FIELD,
                hook: FeatureHook::ShadowPrepare,
                optional: false,
            },
            FeatureTextureRead {
                key: FIELD,
                hook: FeatureHook::ShadowDraw,
                optional: false,
            },
            FeatureTextureRead {
                key: FIELD,
                hook: FeatureHook::DepthDraw,
                optional: false,
            },
            FeatureTextureRead {
                key: FIELD,
                hook: FeatureHook::Prepare,
                optional: true,
            },
            FeatureTextureRead {
                key: FIELD,
                hook: FeatureHook::Draw,
                optional: false,
            },
            FeatureTextureRead {
                key: FIELD,
                hook: FeatureHook::LocalShadow,
                optional: false,
            },
        ];
        FeatureDescriptor {
            flags: FeatureFlags::CAST_SHADOWS
                | FeatureFlags::SHADOW_CASCADES
                | FeatureFlags::CAST_LOCAL_SHADOWS
                | FeatureFlags::SCENE_LIGHTING
                | FeatureFlags::DEPTH_PREPASS,
            shared_reads: READS,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn shadow_caster_bounds(&self, _: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        visit(Aabb3d::new(Vec3::new(-1.0, -1.0, -4.0), Vec3::new(1.0, 1.0, -2.0)).unwrap());
    }

    fn prepare_shadow_cascade(
        &mut self,
        _: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let (view, allocation) = board.read(FIELD)?;
        self.shadow_groups.entry(allocation).or_insert_with(|| {
            bind_group(
                gpu.device(),
                "field in shadow vertex",
                &self.shadow.get_bind_group_layout(0),
                &[texture_binding(0, view)],
            )
        });
        Ok(())
    }

    fn shadow_cascade(
        &mut self,
        _: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.observe(board, FeatureHook::ShadowDraw)?;
        let (_, allocation) = board.read(FIELD)?;
        pass.set_pipeline(&self.shadow);
        pass.set_bind_group(0, &self.shadow_groups[&allocation], &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn depth_prepass(
        &mut self,
        _: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.observe(board, FeatureHook::DepthDraw)
    }

    fn prepare_local_shadow(
        &mut self,
        tile: &RenderFeature3dShadowCasterView<'_, true>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.controls.atlas.lock().unwrap().push((
            tile.camera.view.id,
            tile.tile_index(),
            tile.tile_viewport(),
            true,
        ));
        let (view, allocation) = board.read(FIELD)?;
        self.shadow_groups.entry(allocation).or_insert_with(|| {
            bind_group(
                gpu.device(),
                "field in local shadow vertex",
                &self.shadow.get_bind_group_layout(0),
                &[texture_binding(0, view)],
            )
        });
        Ok(())
    }

    fn local_shadow(
        &mut self,
        tile: &RenderFeature3dShadowCasterView<'_, true>,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.controls.atlas.lock().unwrap().push((
            tile.camera.view.id,
            tile.tile_index(),
            tile.tile_viewport(),
            false,
        ));
        let (_, allocation) = board.read(FIELD)?;
        pass.set_pipeline(&self.shadow);
        pass.set_bind_group(0, &self.shadow_groups[&allocation], &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let (view, allocation) = board.optional_read(FIELD)?.unwrap();
        let attachments = board.attachments();
        assert!(gpu.scene_lighting_layout().is_some());
        assert!(attachments.scene_lighting_group.is_some());
        let cascades = attachments.shadow_cascades.unwrap().shadow_map;
        let key = (allocation, attachments.shadow_cascades_residency.unwrap());
        self.active_opaque = Some(
            self.opaque_groups
                .entry(key)
                .or_insert_with(|| {
                    bind_group(
                        gpu.device(),
                        "field and cascades in opaque fragment",
                        &self.opaque.get_bind_group_layout(0),
                        &[texture_binding(0, view), texture_binding(1, cascades)],
                    )
                })
                .clone(),
        );
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.observe(board, FeatureHook::Draw)?;
        if self.controls.reject.load(Relaxed) {
            return Err(WgpuRenderError::InvalidTarget(
                "intentional rejection after PreVisibility",
            ));
        }
        pass.set_pipeline(&self.opaque);
        pass.set_bind_group(0, self.active_opaque.as_ref().unwrap(), &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn feature_only_casters_record_every_point_face_and_spot_tile_per_view() {
    let mut fixture = Fixture::new();
    {
        let config = &mut *fixture.world.resource_mut::<ShadowConfig3d>();
        config.local_shadow_budget = 7;
        config.local_shadow_resolution = 64;
    }
    fixture.world.spawn((
        PointLight {
            shadows_enabled: true,
            range: 18.0,
            ..Default::default()
        },
        Transform::from_xyz(0.0, 2.0, -3.0),
    ));
    fixture.world.spawn((
        SpotLight {
            shadows_enabled: true,
            range: 18.0,
            ..Default::default()
        },
        Transform::from_xyz(0.0, 2.0, -3.0),
    ));
    let mut schedule = nara_ecs::Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut fixture.world);
    let output = fixture.record(A, false).unwrap();
    let report = fixture.verify_pixels(output, A);
    let atlas = fixture.controls.atlas.lock().unwrap();
    assert_eq!(atlas.len(), 28);
    for packet in fixture.frame.packets() {
        assert!(
            report
                .pass_ids(packet.target())
                .contains(&PassId("3d.shadow_atlas"))
        );
        let view = packet.views()[0].id;
        let events = atlas
            .iter()
            .filter(|event| event.0 == view)
            .collect::<Vec<_>>();
        for (index, (prepare, draw)) in events[..7].iter().zip(&events[7..]).enumerate() {
            let viewport =
                ViewportRect::new((index % 3 * 64) as u32, (index / 3 * 64) as u32, 64, 64)
                    .unwrap();
            assert_eq!(**prepare, (view, index, viewport, true));
            assert_eq!(**draw, (view, index, viewport, false));
        }
    }
}

struct Fixture {
    gpu: GpuContext,
    renderer: Renderer,
    world: World,
    frame: RenderFrame,
    params: wgpu::Buffer,
    readback: ImageReadback,
    controls: Arc<Controls>,
}

impl Fixture {
    fn new() -> Self {
        let mut instance = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        instance.backends = if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        };
        let gpu = GpuContext::request(wgpu::Instance::new(instance), None).unwrap();
        let info = gpu.adapter().get_info();
        assert_eq!(
            info.backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        println!("PreVisibility Vulkan adapter: {}", info.name);
        let device = gpu.device();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("PreVisibility test"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("field pattern"),
            size: 4,
            mapped_at_creation: false,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let depth = |write| {
            Some(depth_state(
                wgpu::TextureFormat::Depth32Float,
                write,
                wgpu::CompareFunction::Always,
            ))
        };
        let controls = Arc::<Controls>::default();
        let mut pass = Gpu3dPass::default();
        pass.register_feature(FieldReader {
            controls: controls.clone(),
            shadow: RasterPipeline {
                vertex: (&shader, "shadow_vertex"),
                fragment: None,
                depth: depth(true),
                ..RasterPipeline::fullscreen("shadow field", &shader, "opaque_fragment", &[])
            }
            .create(device),
            opaque: RasterPipeline {
                depth: depth(false),
                ..RasterPipeline::fullscreen(
                    "opaque field",
                    &shader,
                    "opaque_fragment",
                    &[Some(wgpu::TextureFormat::Rgba16Float.into())],
                )
            }
            .create(device),
            shadow_groups: HashMap::new(),
            opaque_groups: HashMap::new(),
            active_opaque: None,
        });
        pass.register_feature(FieldProducer {
            controls: controls.clone(),
            pipeline: device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("field compute"),
                layout: None,
                module: &shader,
                entry_point: Some("update"),
                compilation_options: Default::default(),
                cache: None,
            }),
            params: params.clone(),
            groups: HashMap::new(),
        });
        let mut renderer = Renderer::new(gpu.clone());
        pass.register(renderer.passes_mut()).unwrap();

        let extent = Extent2d::new(16, 16).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let readback = ImageReadback::new(&gpu, extent);
        let mut world = World::new();
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 64,
            ..Default::default()
        });
        world.spawn((
            DirectionalLight {
                shadows_enabled: true,
                ..Default::default()
            },
            Transform::default(),
        ));
        let mut views = ExtractedViews::default();
        let images = [0.0, 0.25].map(|x| {
            let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
                .unwrap()
                .with_post_process_mode(PostProcessMode::Disabled);
            let camera = world.spawn(Camera::pbr_3d()).id();
            let projection = CameraProjection::Orthographic {
                zoom: 1.0,
                height: 4.0,
                near: 0.1,
                far: 12.0,
            };
            let mapping = projection
                .view_mapping(Mat4::from_translation(Vec3::X * x), viewport)
                .unwrap();
            views.push(ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                nara_render_core::RenderLayerMask::DEFAULT,
                RenderTarget::Image(image.image()),
                viewport,
                mapping,
                0,
                Some(Color::BLACK),
            ));
            image
        });
        register_spatial(&mut world);
        let mut schedule = nara_ecs::Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(&mut world);
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        for image in images {
            builder.add_image(image);
        }
        Self {
            gpu,
            renderer,
            world,
            frame: builder.build().unwrap(),
            params,
            readback,
            controls,
        }
    }

    fn record(&mut self, pattern: u32, reject: bool) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.controls.trace.lock().unwrap().clear();
        self.controls.pattern.store(pattern, Relaxed);
        self.controls.reject.store(reject, Relaxed);
        if pattern != KEEP {
            self.gpu
                .queue()
                .write_buffer(&self.params, 0, &pattern.to_le_bytes());
        }
        self.renderer.render_frame(&self.world, &self.frame, &[])
    }

    fn verify_pixels(&mut self, output: RenderFrameOutput, value: u32) -> RenderReport {
        assert_eq!(output.images.len(), 2);
        for (index, (packet, image)) in output.images.into_iter().enumerate() {
            let pixels = self.readback.read(&self.gpu, &image);
            let expected = if value == A {
                [255, 255, 0, 255]
            } else {
                [0, 255, 255, 255]
            };
            assert_eq!(pixels[8 * 16 + 8], expected);
            let publication = if self.controls.pattern.load(Relaxed) == KEEP {
                "committed"
            } else {
                "update"
            };
            capture_pixels(
                &format!("previsibility-{publication}-{value}-view-{index}"),
                MsaaSamples::Off,
                packet.extent(),
                &pixels,
            );
        }
        wait_for_submission(&self.gpu, output.report.submission.clone());
        self.renderer.check_errors().unwrap();
        output.report
    }

    fn active_leases(&self, report: &RenderReport) -> u64 {
        let mut budget = RuntimeBudgetSnapshot::default();
        self.renderer.populate_gpu_budget(&mut budget, report);
        budget.gpu_active_textures
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn previsibility_runs_once_and_shadows_and_opaque_sample_the_same_gpu_update() {
    let mut fixture = Fixture::new();
    let mut halves = Vec::new();
    for index in 0..6 {
        let pattern = if index % 2 == 0 { A } else { B };
        let output = fixture.record(pattern, false).unwrap();
        let report = fixture.verify_pixels(output, pattern);
        assert_eq!(report.submission_passes(), &[PRE_VISIBILITY]);
        let trace = fixture.controls.trace.lock().unwrap();
        let Event::Producer {
            previous,
            staged: Some(staged),
        } = trace[0]
        else {
            panic!("{trace:?}")
        };
        assert_eq!(previous, (index != 0).then_some(index));
        assert_eq!(trace.len(), 11);
        for packet in fixture.frame.packets() {
            let target = packet.target();
            assert!(matches!(target, RenderFrameTarget::Image(_)));
            let passes = report.pass_ids(target);
            let at = |label| passes.iter().position(|&p| p == PassId(label)).unwrap();
            assert!(at("3d.csm") < at("3d.depth_prepass"));
            assert!(at("3d.depth_prepass") < at("3d.opaque_sky"));
            let hooks: Vec<_> = trace[1..]
                .iter()
                .filter_map(|event| match *event {
                    Event::View {
                        hook,
                        view,
                        allocation,
                        generation,
                        tile,
                    } if view == packet.views()[0].id => {
                        assert_eq!((allocation, generation, tile), (staged, index + 1, pattern));
                        Some(hook)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                hooks,
                [
                    FeatureHook::ShadowDraw,
                    FeatureHook::ShadowDraw,
                    FeatureHook::ShadowDraw,
                    FeatureHook::DepthDraw,
                    FeatureHook::Draw
                ]
            );
        }
        if index < 2 {
            assert!(!halves.contains(&staged));
            halves.push(staged);
        } else {
            assert_eq!(staged, halves[index as usize % 2]);
            assert_eq!(report.work.created_buffer_calls, 0);
            assert_eq!(report.work.created_texture_calls, 0);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn previsibility_failed_submission_keeps_the_committed_field_and_dirty_tiles() {
    let mut fixture = Fixture::new();
    let first = fixture.record(A, false).unwrap();
    let first = fixture.verify_pixels(first, A);
    let leases = fixture.active_leases(&first);
    let Event::Producer {
        staged: Some(committed),
        ..
    } = fixture.controls.trace.lock().unwrap()[0]
    else {
        panic!("missing initial field")
    };

    assert!(matches!(
        fixture.record(B, true),
        Err(WgpuRenderError::InvalidTarget(
            "intentional rejection after PreVisibility"
        ))
    ));
    let Event::Producer {
        previous: Some(1),
        staged: Some(rejected),
    } = fixture.controls.trace.lock().unwrap()[0]
    else {
        panic!("missing rejected write")
    };
    assert_ne!(committed, rejected);
    assert_eq!(fixture.active_leases(&first), leases);

    let third = fixture.record(KEEP, false).unwrap();
    let third = fixture.verify_pixels(third, A);
    for event in fixture.controls.trace.lock().unwrap().iter().skip(1) {
        let Event::View {
            generation,
            tile,
            allocation,
            ..
        } = *event
        else {
            panic!("{event:?}")
        };
        assert_eq!((generation, tile, allocation), (1, A, committed));
    }
    assert_eq!(fixture.active_leases(&third), leases);

    let retry = fixture.record(B, false).unwrap();
    let retry = fixture.verify_pixels(retry, B);
    assert!(
        matches!(fixture.controls.trace.lock().unwrap()[0], Event::Producer { previous: Some(1), staged: Some(id) } if id == rejected)
    );
    assert_eq!(fixture.active_leases(&retry), leases);
    assert!(fixture.renderer.retire_submission_field(FIELD));
    assert_eq!(fixture.active_leases(&retry), leases - 2);
}
