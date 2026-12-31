use std::{cell::Cell, rc::Rc, time::Duration};

use nara_app::profiling::RuntimeBudgetSnapshot;
use nara_core::{Color, Mat3};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewMapping2d,
    ViewPipelineId, ViewportRect,
    gpu::{
        GraphResourceKey, PooledTextureDescriptor, RenderPassContext, RenderReport, RenderViewPass,
        Renderer, SubmissionGraph, SubmissionPassContext, ViewGraph, ViewPassResources, ViewStepId,
        WgpuRenderError, begin_color_pass, wgpu,
    },
    graph::{FrameGraphError, GraphError, PassId, RenderGraph},
};

use super::gpu::{instance_descriptor, request_shared_gpu, wait_for_submission};

const FIELD: GraphResourceKey = GraphResourceKey::new("test.world", "persistent_texture");
const UPDATE: PassId = PassId("test.persistent_update");
const PREFIX_READ: PassId = PassId("test.persistent_prefix_read");

#[test]
fn persistent_field_imports_reject_writes_through_any_version() {
    for next in [false, true] {
        let mut graph = RenderGraph::<(), ()>::new();
        let import = graph.import_read_only("persistent_field");
        let output = if next {
            graph.next_version(import)
        } else {
            import
        };
        graph.add_pass(UPDATE, (), &[], &[output], &[]);
        assert!(
            matches!(graph.compile(), Err(FrameGraphError::ReadOnlyWrite { pass: UPDATE, resource }) if resource == output)
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Update,
    ResizeAndReject,
    Read,
    OmitPublication,
    MissingProducer,
}

struct FieldPass {
    action: Rc<Cell<Action>>,
    seen_in_prefix: Option<u64>,
    buffer: wgpu::Buffer,
    defer: RenderFrameTarget,
}

impl RenderViewPass for FieldPass {
    fn plan_submission(&self, graph: &mut SubmissionGraph<'_>) -> Result<(), WgpuRenderError> {
        // Deliberately declare the reader first and let the graph order the resource edge.
        graph.add_pass(PREFIX_READ, 0, |pass| {
            pass.read(FIELD);
            Ok(())
        })?;
        let action = self.action.get();
        if action == Action::MissingProducer {
            return Ok(());
        }
        graph.add_pass(UPDATE, 1, |pass| {
            if action == Action::Read {
                pass.publish_committed(FIELD)
            } else {
                let width = if action == Action::ResizeAndReject {
                    2
                } else {
                    1
                };
                pass.write_texture(
                    FIELD,
                    PooledTextureDescriptor::target(
                        Extent2d::new(width, 1).unwrap(),
                        wgpu::TextureFormat::Rgba8Unorm,
                    ),
                )
            }
        })
    }

    fn record_submission(
        &mut self,
        context: &mut SubmissionPassContext<'_>,
        step: usize,
    ) -> Result<(), WgpuRenderError> {
        if step == 0 {
            let field = context.read(FIELD)?;
            self.seen_in_prefix = Some(field.generation);
        } else if self.action.get() != Action::Read {
            let previous = context.previous(FIELD)?;
            if self.action.get() == Action::ResizeAndReject {
                let previous = previous.unwrap();
                assert_eq!(previous.generation, 1);
                assert_eq!(previous.texture.target.extent.width, 1);
                assert_eq!(previous.dirty_tiles, &[11]);
            }
            let view = context.write(FIELD)?.target.view.clone();
            let (color, tile) = if self.action.get() == Action::Update {
                (wgpu::Color::RED, 11)
            } else {
                (wgpu::Color::GREEN, 22)
            };
            begin_color_pass(
                context.encoder,
                &view,
                "world field update",
                wgpu::LoadOp::Clear(color),
            );
            if self.action.get() != Action::OmitPublication {
                context.publish_write(FIELD, &[tile])?;
            }
        }
        Ok(())
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        let field = graph
            .submission_texture(FIELD)
            .expect("compiled prefix exports the field");
        let scene = graph.next_version(graph.scene_color());
        graph.add_pass(
            PassId("test.read_field"),
            ViewStepId::new("test"),
            &[field],
            &[scene],
        );
        graph.set_scene_color(scene);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        _: &ExtractedView,
        _: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let field = pass.submission_field(FIELD).unwrap();
        assert_eq!(Some(field.generation), self.seen_in_prefix);
        assert_eq!(pass.read(FIELD)?.allocation_id, field.texture.allocation_id);
        if self.action.get() == Action::Update && context.frame.target() == self.defer {
            return Err(WgpuRenderError::TargetsBusy);
        }
        if self.action.get() == Action::ResizeAndReject {
            assert_eq!((field.generation, field.dirty_tiles), (2, &[22][..]));
            assert_eq!(field.texture.target.extent.width, 2);
            return Err(WgpuRenderError::Device("rejected resized field".into()));
        }
        assert_eq!((field.generation, field.dirty_tiles), (1, &[11][..]));
        context.encoder.copy_texture_to_buffer(
            field.texture.texture.unwrap().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: Default::default(),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        context.clear(Color::BLACK);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn persistent_field_vulkan_validates_publication_order_and_rolls_back_a_resize() {
    // A device without BC uses separate target encoders so uploads can defer one destination.
    let gpu = request_shared_gpu(
        instance_descriptor(Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        })),
        Some(wgpu::Features::empty()),
    )
    .unwrap()
    .context();
    let info = gpu.adapter().get_info();
    assert_eq!(
        info.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    println!("Persistent field Vulkan adapter: {}", info.name);

    let mut renderer = Renderer::new(gpu.clone());
    let action = Rc::new(Cell::new(Action::MissingProducer));
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("persistent field readback"),
        size: 4,
        mapped_at_creation: false,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
    });
    let world = World::new();
    let extent = Extent2d::new(8, 8).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    let images = std::array::from_fn::<_, 2, _>(|_| {
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            Entity::PLACEHOLDER,
            Default::default(),
            RenderTarget::Image(image.image()),
            viewport,
            ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport).unwrap(),
            0,
            Some(Color::BLACK),
        ));
        image
    });
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
    );
    for image in images {
        builder.add_image(image);
    }
    let frame = builder.build().unwrap();
    let defer = frame.packets()[0].target();
    renderer
        .passes_mut()
        .register_view_pass(
            ViewPipelineId::RENDER_2D,
            FieldPass {
                action: action.clone(),
                seen_in_prefix: None,
                buffer: buffer.clone(),
                defer,
            },
        )
        .unwrap();
    assert!(matches!(
        renderer.render_frame(&world, &frame, &[]),
        Err(WgpuRenderError::Graph(GraphError::Frame(
            FrameGraphError::MissingProducer {
                pass: PREFIX_READ,
                ..
            }
        )))
    ));

    action.set(Action::OmitPublication);
    assert!(
        matches!(renderer.render_frame(&world, &frame, &[]), Err(WgpuRenderError::Validation(message)) if message.contains("has no published version"))
    );

    let verify = |renderer: &mut Renderer, report: &RenderReport| {
        assert_eq!(report.submission_passes(), &[UPDATE, PREFIX_READ]);
        let (send, recv) = std::sync::mpsc::channel();
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
        wait_for_submission(&gpu, &report.ticket, Duration::from_secs(10));
        renderer.check_errors().unwrap();
        recv.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(&*slice.get_mapped_range().unwrap(), &[255, 0, 0, 255]);
        buffer.unmap();
    };
    let active_leases = |renderer: &Renderer, report: &RenderReport| {
        let mut budget = RuntimeBudgetSnapshot::default();
        renderer.populate_gpu_budget(&mut budget, report);
        budget.gpu_active_textures
    };

    action.set(Action::Update);
    let first = renderer.render_frame(&world, &frame, &[]).unwrap();
    assert!(!first.report.includes_target(defer));
    assert!(first.report.includes_target(frame.packets()[1].target()));
    drop(first.images);
    verify(&mut renderer, &first.report);
    assert_eq!(active_leases(&renderer, &first.report), 2);

    action.set(Action::ResizeAndReject);
    assert!(matches!(renderer.render_frame(&world, &frame, &[]),
        Err(WgpuRenderError::Device(message)) if message == "rejected resized field"));
    assert!(!gpu.is_lost());
    assert_eq!(active_leases(&renderer, &first.report), 2);

    action.set(Action::Read);
    let last = renderer.render_frame(&world, &frame, &[]).unwrap();
    drop(last.images);
    verify(&mut renderer, &last.report);
    assert_eq!(
        last.report.ticket.ticket().serial,
        first.report.ticket.ticket().serial + 1
    );
    assert!(renderer.retire_submission_field(FIELD));
    assert_eq!(active_leases(&renderer, &last.report), 0);
}
