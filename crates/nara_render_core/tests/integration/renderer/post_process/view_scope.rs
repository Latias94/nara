use std::{cell::RefCell, rc::Rc};

use nara_ecs::Resource;
use nara_render_core::gpu::{
    PostProcessPass, PostProcessStage, PostProcessViewScope, begin_color_pass,
};

use super::{chain::test_pipeline, *};

const MASK: &str = "test.split_screen_mask";
const TINT: PassId = PassId("test.scoped_tint");

#[derive(Resource)]
struct SelectedViews {
    target: RenderTarget,
    ids: Vec<RenderViewId>,
}

fn selected_views(world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
    let ids = world
        .get_resource::<SelectedViews>()
        .filter(|selection| selection.target == frame.logical_target())
        .map(|selection| selection.ids.clone())
        .unwrap_or_default();
    PostProcessViewScope::Views(ids)
}

#[derive(Default)]
struct SplitScreenViews(Option<wgpu::RenderPipeline>);

impl RenderViewPass for SplitScreenViews {
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        if matches!(view.load, ViewLoadOp::Clear(_)) {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.split_screen_clear"),
                nara_render_core::gpu::ViewStepId::new("main"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
        }
        if graph.has_shared_transient_consumer(MASK) {
            let descriptor =
                PooledTextureDescriptor::target(graph.extent(), wgpu::TextureFormat::R8Unorm);
            let (mask, first) = graph.shared_transient(
                MASK,
                nara_render_core::gpu::GraphResourceKey::new("test", MASK),
                descriptor,
            )?;
            let mask = if first {
                mask
            } else {
                graph.next_version(mask)
            };
            graph.add_pass(
                PassId("test.split_screen_mask"),
                nara_render_core::gpu::ViewStepId::new("resolve"),
                &[],
                &[mask],
            );
        }
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: nara_render_core::gpu::ViewStepId,
        bindings: nara_render_core::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        if step == nara_render_core::gpu::ViewStepId::new("main") {
            let ViewLoadOp::Clear(color) = view.load else {
                unreachable!();
            };
            let pipeline = self.0.get_or_insert_with(|| {
                test_pipeline(
                    context.device,
                    context.target.format,
                    r"
                    @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
                        let alpha = 0.34 + p.y * 0.065;
                        let rgb = vec3f(0.108 + p.x * 0.117, 0.23 + p.y * 0.113,
                            0.62 + 0.03 * (p.x + p.y));
                        return vec4f(rgb * alpha, alpha);
                    }",
                )
            });
            let mut pass = context.begin_color_pass(
                "test split-screen gradient",
                wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            );
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
        } else {
            let mask = bindings
                .write(nara_render_core::gpu::GraphResourceKey::new("test", MASK))?
                .target
                .view;
            let red = if view.order == 0 { 0.25 } else { 0.6 };
            begin_color_pass(
                context.encoder,
                mask,
                "test publish split-screen mask",
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: red,
                    ..wgpu::Color::BLACK
                }),
            );
        }
        Ok(())
    }
}

struct RawClear(Rc<RefCell<Vec<RenderViewId>>>);

impl PostProcessPass for RawClear {
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        selected_views(world, frame)
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        bindings: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let id = context.active_view_id().unwrap();
        let view = context
            .frame
            .views()
            .iter()
            .find(|view| view.id == id)
            .unwrap();
        assert_eq!(context.active_viewport(), Some(view.viewport));
        let extent = context
            .frame
            .world_canvas()
            .map_or_else(|| context.frame.target().extent(), |canvas| canvas.extent());
        let source = bindings.read(0)?.target;
        let target = bindings.write(0)?.target;
        assert_eq!(source.extent, extent);
        assert_eq!(target.extent, extent);
        assert_eq!(target.view, context.target.view);
        assert_ne!(source.view.texture(), target.view.texture());
        self.0.borrow_mut().push(id);

        // An attachment clear covers the whole isolated raster, even with a scissor.
        context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("test raw attachment clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 1.0,
                            ..wgpu::Color::BLACK
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        Ok(())
    }
}

#[derive(Default)]
struct TintFromMask(Option<wgpu::RenderPipeline>);

impl PostProcessPass for TintFromMask {
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        selected_views(world, frame)
    }

    fn required_view_transients(&self) -> &[&'static str] {
        &[MASK]
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        bindings: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = bindings.read(0)?.target;
        let mask = bindings.read(1)?.target;
        assert_eq!(mask.extent, context.target.extent);
        assert_eq!(mask.format, wgpu::TextureFormat::R8Unorm);
        let pipeline = self.0.get_or_insert_with(|| {
            test_pipeline(
                context.device,
                context.target.format,
                r"
                @group(0) @binding(0) var source: texture_2d<f32>;
                @group(0) @binding(1) var mask: texture_2d<f32>;
                @fragment fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
                    let pixel = vec2i(position.xy);
                    if pixel.x % 2 == 0 { discard; }
                    let current = textureLoad(source, pixel, 0);
                    let previous = textureLoad(source, pixel - vec2i(1, 0), 0);
                    return vec4f(current.r, textureLoad(mask, pixel, 0).r, previous.g, current.a);
                }",
            )
        });
        let inputs = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(source.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(mask.view),
                    },
                ],
            });
        let mut pass = context.begin_color_pass("test tint split screen", wgpu::LoadOp::Load);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &inputs, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn scoped_post_process_isolates_raw_clears_on_split_screen_and_canvas() {
    let raster = Extent2d::new(13, 7).unwrap();
    let canvas = WorldCanvas::new(raster.width, raster.height)
        .unwrap()
        .with_bar_color(Color::rgb(0.0, 0.0, 1.0))
        .unwrap();
    let mut renderer = vulkan_renderer();
    let invocations = Rc::new(RefCell::new(Vec::new()));
    let passes = renderer.passes_mut();
    passes
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_2D,
            SplitScreenViews::default(),
        )
        .unwrap();
    passes
        .register_post_process(
            PassId("test.raw_scoped_clear"),
            PostProcessStage::AfterToneMapping,
            RawClear(Rc::clone(&invocations)),
        )
        .unwrap();

    let mut world = World::new();
    world.insert_resource(HdrSettings {
        tone_mapping: ToneMapping::Aces,
    });
    let missing = RenderViewId::try_acquire().unwrap();
    for (extent, canvas, scale, [offset_x, offset_y]) in [
        (raster, None, 1, [0, 0]),
        (Extent2d::new(30, 20).unwrap(), Some(canvas), 2, [2, 3]),
    ] {
        let packet = viewport_packet(
            extent,
            canvas,
            [
                (
                    ViewportRect::new(1, 1, 5, 4).unwrap(),
                    ViewLoadOp::Clear(Color::BLACK),
                ),
                (ViewportRect::new(7, 2, 5, 4).unwrap(), ViewLoadOp::Load),
            ],
        );
        let input = RenderInput::capture(&world, packet);
        let [left, right] = input.packet().views() else {
            panic!("expected two split-screen views");
        };
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let baseline = target.draw(&mut renderer, &input).0;
        let physical_viewport = |view: &ExtractedView| {
            let rect = view.viewport;
            ViewportRect::new(
                offset_x + rect.physical_x * scale,
                offset_y + rect.physical_y * scale,
                rect.physical_width * scale,
                rect.physical_height * scale,
            )
            .unwrap()
        };

        world.insert_resource(SelectedViews {
            target: input.packet().logical_target(),
            ids: vec![right.id, missing, right.id],
        });
        let raw = target.draw_with_world(&mut renderer, &world, &input).0;
        assert_eq!(invocations.take(), [right.id]);
        let region = physical_viewport(right);
        let outside = max_lsb_outside(extent, region, &baseline, &raw);
        println!(
            "Split-screen {}x{} max difference outside the selected viewport: {outside} LSB",
            extent.width, extent.height
        );
        assert_eq!(outside, 0);
        for y in region.physical_y..region.physical_y + region.physical_height {
            for x in region.physical_x..region.physical_x + region.physical_width {
                assert_eq!(raw[(y * extent.width + x) as usize], [255, 0, 0, 255]);
            }
        }
        if canvas.is_some() {
            write_readback_proof("post-process-split-screen.png", extent, &[&baseline, &raw]);
        }

        renderer
            .passes_mut()
            .register_post_process(
                TINT,
                PostProcessStage::AfterToneMapping,
                TintFromMask::default(),
            )
            .unwrap();
        for (requested, selected) in [
            (vec![missing], vec![]),
            (vec![left.id], vec![left]),
            (vec![right.id, left.id], vec![left, right]),
        ] {
            world.insert_resource(SelectedViews {
                target: input.packet().logical_target(),
                ids: requested,
            });
            let (pixels, _) = target.draw_with_world(&mut renderer, &world, &input);
            assert_eq!(
                invocations.take(),
                selected.iter().map(|view| view.id).collect::<Vec<_>>()
            );

            let green = if selected.contains(&right) { 153 } else { 64 };
            let mut expected = baseline.clone();
            for view in selected {
                let rect = view.viewport;
                for y in rect.physical_y..rect.physical_y + rect.physical_height {
                    for x in rect.physical_x..rect.physical_x + rect.physical_width {
                        let physical_x = offset_x + x * scale;
                        let physical_y = offset_y + y * scale;
                        let pixel = if x % 2 == 0 {
                            [255, 0, 0, 255]
                        } else {
                            let blue = if x == rect.physical_x {
                                baseline[(physical_y * extent.width + physical_x - scale) as usize]
                                    [1]
                            } else {
                                0
                            };
                            [255, green, blue, 255]
                        };
                        for row in physical_y..physical_y + scale {
                            let start = (row * extent.width + physical_x) as usize;
                            expected[start..start + scale as usize].fill(pixel);
                        }
                    }
                }
            }
            assert_eq!(pixels, expected, "{extent:?}");
        }
        assert!(renderer.passes_mut().remove_post_process(TINT).is_some());
    }
    renderer.check_errors().unwrap();
}
