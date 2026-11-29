use std::{sync::mpsc, time::Duration};

use fret_core::{
    ActionId as FretActionId, ChangeSource, NodeId, NodeKind, NodeStyle, PointerButton, PointerId,
    Ray3, UiAction, UiTree, WorldUiQuad, input::PointerPhase, paint::extract_draw_list,
    ray_plane_to_ui_point, text::TextLayoutCache,
};
use fret_render::{Color as FretColor, DrawList, Rect, UiSurface};
use fret_wgpu::{PassTargetKey, UiPassState, WgpuUiRenderer};
use nara::{
    core::Mat4,
    prelude::*,
    render_core::{
        ExtractedViews, RenderWindowPacket, ViewDimension, ViewportRect,
        build_image_render_frame_packet, graph::PassId,
        runtime_integration::build_window_overlay_frame_packet,
    },
    render_wgpu::{
        GpuContext, RenderInput, RenderPass, RenderPassContext, Renderer, WgpuImageOutput,
        WgpuRenderError, wgpu,
    },
    window::{WindowId, WindowResolution},
};

use crate::{BridgeResult, FretBridge, SharedUi, setup_scene};

const TIMEOUT: Duration = Duration::from_secs(10);
const PANEL_CENTER: Vec3 = Vec3::new(2.1, 0.0, -1.0);

pub(crate) fn verify() -> BridgeResult<()> {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let extent = Extent2d::new(480, 320).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let target = RenderTarget::Image(image.image());
    let mut app = App::new();
    let plugins = DefaultPlugins::headless().build();
    #[cfg(feature = "stock-ui")]
    let plugins = plugins.disable::<nara::ui::UiPlugin>();
    app.add_plugins(plugins)?
        .add_plugin(RenderPlugin::default())?
        .add_plugin(FretBridge {
            source: None,
            target,
        })?;
    let world = app.world_mut()?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.insert_resource(ClearColor(Color::rgb(0.01, 0.015, 0.025)));
    let camera = setup_scene(world, target)?;
    let mut renderer = Renderer::new(gpu.clone());
    renderer.adopt_passes(world)?;
    let mut runtime = RuntimeInstance::start(app)?;

    let mut captures = Vec::with_capacity(2);
    let mut frame_index = 0;
    for menu in [false, true] {
        if menu {
            runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.despawn(camera);
                })
            })?;
        }
        for warm_frame in 0..10 {
            frame_index += 1;
            runtime.drive(Duration::from_millis(16))?;
            let world = runtime.world();
            let views = world.resource::<ExtractedViews>();
            let packet = if menu {
                if !views.as_slice().is_empty() {
                    return Err("menu probe has a world camera".into());
                }
                build_window_overlay_frame_packet(
                    runtime.generation(),
                    frame_index,
                    RenderWindowPacket {
                        id: WindowId::PRIMARY,
                        resolution: WindowResolution::new(extent.width, extent.height),
                        present_mode: Default::default(),
                    },
                    None,
                )
                .ok_or("missing menu frame")?
                .with_image_target(image)?
            } else {
                build_image_render_frame_packet(
                    runtime.generation().into(),
                    frame_index,
                    views,
                    image,
                )?
                .ok_or("missing PBR camera frame")?
            };
            let input = RenderInput::capture(world, packet);
            let (output, report) = renderer.render_to_image(world, &input)?;
            let fret = world.non_send::<SharedUi>().borrow().last_work;
            if fret.draw_calls == 0
                || report.world_instances(input.packet().target()) != usize::from(!menu)
            {
                return Err(
                    format!("unexpected draw counts for menu={menu}, Fret {fret:?}").into(),
                );
            }
            if warm_frame >= 2
                && (!fret.is_steady()
                    || report.work.created_buffer_calls != 0
                    || report.work.created_texture_calls != 0)
            {
                return Err(format!(
                    "warmed menu={menu} allocated resources, Fret {fret:?}, Nara {:?}",
                    report.work
                )
                .into());
            }
            gpu.device().poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission),
                timeout: Some(TIMEOUT),
            })?;
            if warm_frame == 9 {
                let pixels = read_image(&gpu, &output)?;
                drop(output);
                if !menu {
                    frame_index += 1;
                    let packet = build_image_render_frame_packet(
                        runtime.generation().into(),
                        frame_index,
                        views,
                        image,
                    )?
                    .ok_or("missing world panel frame")?;
                    let input = RenderInput::capture(world, packet);
                    verify_world_panel(&gpu, &mut renderer, world, &input, &pixels)?;
                }
                captures.push(pixels);
            }
        }
    }
    let [scene, menu] = captures.as_slice() else {
        return Err("incomplete Fret readback".into());
    };
    let background = menu.last().ok_or("empty Fret menu readback")?;
    let mut overlay_pixels = 0;
    let mut changed_background = 0;
    for (scene, menu) in scene.iter().zip(menu) {
        let distinctive = menu[..3]
            .iter()
            .zip(&background[..3])
            .any(|(a, b)| a.abs_diff(*b) >= 24);
        if distinctive && scene == menu {
            overlay_pixels += 1;
        } else if !distinctive && scene != menu {
            changed_background += 1;
        }
    }
    if overlay_pixels < 256 || changed_background < 256 {
        return Err(format!("expected a retained HUD over both PBR and menu, got {overlay_pixels} matching HUD pixels and {changed_background} changing background pixels").into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: {overlay_pixels} common HUD pixels over PBR and the zero-camera menu, {changed_background} changing background pixels, eight warmed frames per mode without GPU buffer or texture growth",
        gpu.adapter().get_info().backend,
    );
    Ok(())
}

fn verify_world_panel(
    gpu: &GpuContext,
    renderer: &mut Renderer,
    world: &World,
    input: &RenderInput,
    baseline: &[[u8; 4]],
) -> BridgeResult<()> {
    let mut panel = WorldPanel::new();
    let control = capture_world_panel(
        gpu,
        renderer,
        world,
        input,
        &panel,
        wgpu::CompareFunction::Always,
    )?;
    let occlusion = capture_world_panel(
        gpu,
        renderer,
        world,
        input,
        &panel,
        wgpu::CompareFunction::GreaterEqual,
    )?;
    let extent = input.packet().target().extent();
    let [view] = input.packet().views() else {
        return Err("world panel probe expected one camera".into());
    };
    let camera = world
        .get::<Camera3d>(view.camera_entity)
        .ok_or("missing world panel camera")?;
    let camera_to_world = world
        .get::<GlobalTransform3d>(view.camera_entity)
        .ok_or("missing world panel camera transform")?
        .matrix();
    let viewport = view.viewport;
    let project = |world_point| {
        view.world_to_viewport_3d(world_point)
            .map(|point| point.truncate())
            .filter(|&pixel| viewport_contains(viewport, pixel))
            .ok_or("world panel sample projects outside the viewport")
    };
    for (logical, occluded) in [
        (Vec2::new(20.0, 40.0), true),
        (Vec2::new(200.0, 22.0), false),
    ] {
        let pixel = project(panel.world_point(logical))?;
        let index = (pixel.y as u32 * extent.width + pixel.x as u32) as usize;
        let before = baseline[index];
        let panel_pixel = control[index];
        let after = occlusion[index];
        let panel_green = panel_pixel[1].saturating_sub(panel_pixel[0].max(panel_pixel[2])) >= 64;
        let expected = if occluded { before } else { panel_pixel };
        if !panel_green || panel_pixel == before || after != expected {
            return Err(format!(
                "reverse-Z panel sample at {pixel:?} with occluded={occluded}: baseline {before:?}, control {panel_pixel:?}, actual {after:?}"
            )
            .into());
        }
        if !occluded {
            let hit = panel
                .click(camera, camera_to_world, viewport, pixel)
                .ok_or("ray missed the visible world panel")?;
            if !hit.abs_diff_eq(logical, 0.01) {
                return Err(format!("world panel ray hit {hit:?}, expected {logical:?}").into());
            }
        }
    }

    let outside = project(panel.world_point(Vec2::new(WorldPanel::SIZE.x + 10.0, 40.0)))?;
    if panel
        .click(camera, camera_to_world, viewport, outside)
        .is_some()
    {
        return Err("ray outside the world panel was accepted".into());
    }
    let back_camera = panel.model
        * Mat4::from_rotation_translation(
            Quat::from_rotation_y(std::f32::consts::PI),
            Vec3::NEG_Z * 3.0,
        );
    let center_pixel = Vec2::new(
        viewport.physical_x as f32 + viewport.physical_width as f32 * 0.5,
        viewport.physical_y as f32 + viewport.physical_height as f32 * 0.5,
    );
    if panel
        .click(camera, back_camera, viewport, center_pixel)
        .is_some()
    {
        return Err("world panel accepted a ray from the back face".into());
    }
    if !panel.tree.drain_actions().eq([UiAction::Trigger {
        source: panel.node,
        action: WorldPanel::ACTION,
        source_kind: ChangeSource::Ray3D,
    }]) {
        return Err("expected one Ray3D action from the visible world panel".into());
    }
    println!(
        "Reverse-Z Fret panel passed visible and mesh-occluded pixel readback and front-face ray picking"
    );
    Ok(())
}

fn capture_world_panel(
    gpu: &GpuContext,
    renderer: &mut Renderer,
    world: &World,
    input: &RenderInput,
    panel: &WorldPanel,
    compare: wgpu::CompareFunction,
) -> BridgeResult<Vec<[u8; 4]>> {
    let id = PassId("fret.world-panel-probe");
    renderer.passes_mut().register_view_overlay(
        ViewDimension::ThreeD,
        id,
        WorldPanelPass::new(gpu.device(), panel, compare),
    )?;
    let result = renderer.render_to_image(world, input);
    renderer.passes_mut().remove_view_overlay(id);
    let (output, _) = result?;
    read_image(gpu, &output)
}

struct WorldPanel {
    model: Mat4,
    tree: UiTree,
    node: NodeId,
    draw_list: DrawList,
}

impl WorldPanel {
    const SIZE: Vec2 = Vec2::new(220.0, 80.0);
    const PIXELS_PER_UNIT: f32 = 100.0;
    const ACTION: FretActionId = FretActionId(1);

    fn new() -> Self {
        let mut tree = UiTree::new();
        let node = tree.spawn(
            NodeKind::Box,
            NodeStyle {
                background: FretColor::from_linear(0.0, 1.0, 0.0, 1.0),
                ..Default::default()
            },
        );
        tree.set_bounds(node, Rect::new(0.0, 0.0, Self::SIZE.x, Self::SIZE.y));
        tree.set_click_action(node, Self::ACTION);
        let mut draw_list = DrawList::new();
        extract_draw_list(
            &tree,
            node,
            &mut TextLayoutCache::new(),
            1.0,
            &mut draw_list,
        );
        Self {
            model: Mat4::from_translation(PANEL_CENTER),
            tree,
            node,
            draw_list,
        }
    }

    fn surface(&self) -> UiSurface {
        UiSurface::WorldSpace3D {
            width: Self::SIZE.x,
            height: Self::SIZE.y,
            pixels_per_unit: Self::PIXELS_PER_UNIT,
            model_matrix: self.model.to_cols_array_2d(),
        }
    }

    fn world_point(&self, logical: Vec2) -> Vec3 {
        let centered = logical - Self::SIZE * 0.5;
        let local = Vec2::new(centered.x, -centered.y) / Self::PIXELS_PER_UNIT;
        self.model.transform_point3(local.extend(0.0))
    }

    fn pick(
        &self,
        camera: &Camera3d,
        camera_to_world: Mat4,
        viewport: ViewportRect,
        pixel: Vec2,
    ) -> Option<Vec2> {
        if !viewport_contains(viewport, pixel) {
            return None;
        }
        let ray = camera.viewport_to_ray(camera_to_world, viewport, pixel)?;
        let hit = ray_plane_to_ui_point(
            Ray3 {
                origin: ray.origin().to_array(),
                dir: ray.direction().to_array(),
            },
            WorldUiQuad {
                origin: self.model.transform_point3(Vec3::ZERO).to_array(),
                right: self.model.transform_vector3(Vec3::X).to_array(),
                down: self.model.transform_vector3(Vec3::NEG_Y).to_array(),
                width_px: Self::SIZE.x,
                height_px: Self::SIZE.y,
                pixels_per_unit: Self::PIXELS_PER_UNIT,
            },
        )?;
        hit.front_facing.then_some(Vec2::new(hit.x, hit.y))
    }

    fn click(
        &mut self,
        camera: &Camera3d,
        camera_to_world: Mat4,
        viewport: ViewportRect,
        pixel: Vec2,
    ) -> Option<Vec2> {
        let hit = self.pick(camera, camera_to_world, viewport, pixel)?;
        for phase in [
            PointerPhase::Down(PointerButton::Primary),
            PointerPhase::Up(PointerButton::Primary),
        ] {
            self.tree
                .dispatch_input(self.node, phase.at(PointerId::Ray(0), hit.to_array()));
        }
        Some(hit)
    }
}

fn viewport_contains(viewport: ViewportRect, pixel: Vec2) -> bool {
    let local = pixel - Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
    (0.0..viewport.physical_width as f32).contains(&local.x)
        && (0.0..viewport.physical_height as f32).contains(&local.y)
}

struct WorldPanelPass {
    renderer: WgpuUiRenderer,
    state: UiPassState,
    draw_list: DrawList,
    surface: UiSurface,
    compare: wgpu::CompareFunction,
}

impl WorldPanelPass {
    fn new(device: &wgpu::Device, panel: &WorldPanel, compare: wgpu::CompareFunction) -> Self {
        let renderer = WgpuUiRenderer::new(device);
        let state = renderer.create_pass_state();
        Self {
            renderer,
            state,
            draw_list: panel.draw_list.clone(),
            surface: panel.surface(),
            compare,
        }
    }
}

impl RenderPass for WorldPanelPass {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let view = context
            .active_view()
            .and_then(|view| view.mapping_3d())
            .ok_or(WgpuRenderError::InvalidTarget("missing world panel camera"))?;
        let depth = context
            .view_depth()
            .ok_or(WgpuRenderError::InvalidTarget("missing reverse-Z depth"))?;
        let target = PassTargetKey::new(context.target.format, Some(depth.format), 1)
            .with_depth_compare(self.compare);
        self.renderer
            .prepare(
                &mut self.state,
                context.queue,
                &self.draw_list,
                target,
                self.surface,
            )
            .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
        let mut pass = context
            .begin_color_pass_with_view_depth("fret.world-panel-probe", wgpu::LoadOp::Load)
            .ok_or(WgpuRenderError::InvalidTarget("missing world panel pass"))?;
        self.renderer.render(
            &self.state,
            &mut pass,
            view.world_to_clip_matrix().to_cols_array_2d(),
        );
        Ok(())
    }
}

fn read_image(gpu: &GpuContext, output: &WgpuImageOutput) -> BridgeResult<Vec<[u8; 4]>> {
    let texture = output
        .native_texture()
        .ok_or("Fret readback output was lost")?;
    let extent = output.extent();
    let row = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("fret bridge readback"),
        size: u64::from(row) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (send, receive) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = send.send(result);
        });
    gpu.device().poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(TIMEOUT),
    })?;
    receive.recv_timeout(TIMEOUT)??;
    let bytes = buffer.slice(..).get_mapped_range()?;
    Ok(bytes
        .chunks_exact(row as usize)
        .flat_map(|row| row[..extent.width as usize * 4].chunks_exact(4))
        .map(|pixel| pixel.try_into().unwrap())
        .collect())
}
