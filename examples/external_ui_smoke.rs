//! Verify an external UI plugin with a native Winit window and the public render contracts.

fn main() {
    #[cfg(all(
        feature = "desktop-winit",
        feature = "presentation-ui",
        feature = "render-wgpu",
        not(target_family = "wasm")
    ))]
    native::verify();
}

#[cfg(all(
    feature = "desktop-winit",
    feature = "presentation-ui",
    feature = "render-wgpu",
    not(target_family = "wasm")
))]
mod native {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use nara::{
        ecs::{With, bevy_ecs::message::MessageWriter, schedule::IntoScheduleConfigs},
        input::{
            ButtonTransitionPhase, INPUT_PLUGIN_ID, InputEdge, InputEdgeKind, InputFrame,
            InputPointerId, InputSeatId, InputSet, InputWindowEvent, InputWindowId,
        },
        prelude::*,
        render_core::{RENDER_PLUGIN_ID, RenderFramePacket, RenderFrameTarget, graph::PassId},
        render_wgpu::{
            PostProcess2d, RenderPass, RenderPassContext, RenderPassRegistry,
            RenderPresentationHook, ScreenFade2d, WgpuRenderError, desktop::DesktopPresentation,
            wgpu,
        },
        ui::{UI_PLUGIN_ID, UiPlugin},
        window::{
            CursorIcon, CursorOptions, PrimaryWindow, WINDOW_PLUGIN_ID, WindowCursorHint, WindowId,
            WindowImeRect, WindowImeState,
        },
    };

    const PANEL_START: u32 = 8;
    const PANEL_SIZE: u32 = 8;
    const SEAT: InputSeatId = InputSeatId::new(1);
    const GAME_CURSOR: CursorOptions = CursorOptions {
        icon: CursorIcon::Grab,
        visible: true,
        grab_mode: nara::window::CursorGrabMode::None,
    };
    const PANEL_CURSOR: WindowCursorHint = WindowCursorHint::Override(CursorIcon::Crosshair);
    const REJECTED_FRAME: &str = "external UI smoke deliberately rejected its first frame";

    #[derive(Default, Resource)]
    struct UiState {
        presented: Option<(u64, WindowImeRect)>,
        routed_presses: usize,
    }

    #[derive(Resource)]
    struct Verification {
        deadline: Instant,
        saw_rejected_frame: bool,
        completed: mpsc::Sender<()>,
    }

    struct ExternalUiPlugin;

    const PLUGIN_ID: PluginId = PluginId::new("fixture.external-ui");
    const DECLARATION: PluginDeclaration =
        PluginDeclaration::new(PLUGIN_ID, PluginCategory::Runtime).requires_plugins(&[
            INPUT_PLUGIN_ID,
            WINDOW_PLUGIN_ID,
            RENDER_PLUGIN_ID,
        ]);

    impl Plugin for ExternalUiPlugin {
        fn declaration() -> &'static PluginDeclaration {
            &DECLARATION
        }

        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.init_resource::<UiState>()?
                .add_systems(First, route_input.in_set(InputSet::RouteUi))?;

            // The swapchain is render-only. A companion image supports same-submission readback.
            let image = RenderImage2d::allocate_handle().map_err(setup_error)?;
            let image_packet = RenderImagePacket::new(
                image,
                Extent2d {
                    width: 16,
                    height: 16,
                },
            )
            .map_err(setup_error)?;
            let world = app.world_mut()?;
            let mut targets = world.resource_mut::<RenderImageTargets>();
            targets.insert(image_packet);
            targets.add_dependency(RenderTargetDependency {
                producer: image,
                consumer: RenderTarget::PrimaryWindow,
            });
            world.init_non_send::<RenderPassRegistry>();
            world
                .non_send_mut::<RenderPassRegistry>()
                .register_overlay(
                    PassId("fixture.external-ui.panel"),
                    PanelPass {
                        image,
                        recorded: None,
                        attempted_window: false,
                    },
                )
                .map_err(setup_error)?;
            Ok(())
        }
    }

    fn setup_error(error: impl std::fmt::Display) -> PluginError {
        PluginError::SetupFailed {
            plugin: PLUGIN_ID,
            message: error.to_string(),
        }
    }

    pub(super) fn verify() {
        let mut app = App::new();
        app.add_plugins(
            DefaultPlugins::new("External UI smoke")
                .with_window_size(240, 160)
                .without_gamepad()
                .build()
                .disable::<UiPlugin>()
                .add(ExternalUiPlugin),
        )
        .unwrap();
        assert!(!app.has_plugin(UI_PLUGIN_ID));
        let world = app.world_mut().unwrap();
        *world
            .query_filtered::<&mut CursorOptions, With<PrimaryWindow>>()
            .single_mut(world)
            .expect("primary game cursor") = GAME_CURSOR;

        let mut maps = ActionMaps::default();
        maps.insert(
            SEAT,
            ActionMap::from_bindings([
                ActionBinding::mouse(ActionId::new("click").unwrap(), MouseButton::Left),
                ActionBinding::key(ActionId::new("jump").unwrap(), KeyCode::Space),
            ])
            .unwrap(),
        )
        .unwrap();
        let (completed, completion) = mpsc::channel();
        app.insert_resource(maps)
            .unwrap()
            .insert_resource(Verification {
                deadline: Instant::now() + Duration::from_secs(15),
                saw_rejected_frame: false,
                completed,
            })
            .unwrap()
            .insert_resource(PostProcess2d {
                screen_fade: Some(ScreenFade2d {
                    color: Color::rgb(0.0, 1.0, 0.0),
                    alpha: 1.0,
                }),
                ..Default::default()
            })
            .unwrap()
            .add_systems(First, feed_input.before(InputSet::ProjectInput))
            .unwrap()
            .add_systems(Last, check_presentation)
            .unwrap();
        assert_eq!(app.run().unwrap(), AppExit::Success);
        completion
            .try_recv()
            .expect("native presentation and input evidence");
        println!("External UI native presentation verified");
    }

    fn feed_input(
        display: Res<DesktopPresentation>,
        ui: Res<UiState>,
        mut ingress: MessageWriter<InputEdge>,
    ) {
        if display.latest().is_none() && !first_frame_rejected(&display) {
            return;
        }
        // Keep synthetic input on its own seat and independent of native desktop focus.
        let center = Vec2::splat((PANEL_START + PANEL_SIZE / 2) as f32);
        let position = ui.presented.map_or(center, |(_, rect)| {
            Vec2::from_array(rect.position) + Vec2::from_array(rect.size) * 0.5
        });
        let click = |phase| InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button: MouseButton::Left,
            phase,
            position: Some(position),
        };
        for kind in [
            InputEdgeKind::Window(InputWindowEvent::Focused(true)),
            click(ButtonTransitionPhase::Pressed),
            click(ButtonTransitionPhase::Released),
            InputEdgeKind::Key {
                key: KeyCode::Space,
                phase: ButtonTransitionPhase::Pressed,
            },
            InputEdgeKind::Key {
                key: KeyCode::Space,
                phase: ButtonTransitionPhase::Released,
            },
        ] {
            ingress.write(InputEdge::new(InputWindowId::PRIMARY, SEAT, kind));
        }
    }

    fn route_input(mut frame: ResMut<InputFrame>, mut ui: ResMut<UiState>) {
        let Some((_, rect)) = ui.presented else {
            return;
        };
        let [left, top] = rect.position;
        let [width, height] = rect.size;
        for index in 0..frame.edges().len() {
            let edge = &frame.edges()[index];
            if edge.window == InputWindowId::PRIMARY
                && edge.seat == SEAT
                && let InputEdgeKind::PointerButton {
                    button: MouseButton::Left,
                    phase: ButtonTransitionPhase::Pressed,
                    position: Some(position),
                    ..
                } = edge.kind
                && (left..left + width).contains(&position.x)
                && (top..top + height).contains(&position.y)
                && frame.consume(index)
            {
                ui.routed_presses += 1;
            }
        }
    }

    fn check_presentation(
        display: Option<Res<DesktopPresentation>>,
        ui: Res<UiState>,
        actions: Res<ActionState>,
        windows: Query<(&CursorOptions, &WindowCursorHint, &WindowImeState), With<PrimaryWindow>>,
        mut verification: ResMut<Verification>,
        mut exit: ResMut<AppExitRequests>,
    ) {
        let display = display.expect("desktop presentation observation");
        let (cursor, hint, ime) = windows.single().expect("primary window controls");
        assert_eq!(*cursor, GAME_CURSOR);
        let actions = actions.for_seat(SEAT);
        if let Some(presented) = display.latest() {
            assert!(
                verification.saw_rejected_frame,
                "the rejected frame must be observed before a successful present"
            );
            let (frame, rect) = ui.presented.expect("presented panel bounds");
            assert_eq!(
                (presented.window, presented.frame_index),
                (WindowId::PRIMARY, frame)
            );
            assert_eq!(*hint, PANEL_CURSOR);
            assert_eq!(
                *ime,
                WindowImeState {
                    enabled: true,
                    candidate_rect: Some(rect)
                }
            );
            assert_eq!(ui.routed_presses, 1);
            assert!(!actions.just_pressed("click"));
            assert!(actions.just_pressed("jump"));
            verification.completed.send(()).unwrap();
            exit.request_success();
        } else {
            assert!(ui.presented.is_none());
            assert_eq!(*hint, WindowCursorHint::Inherit);
            assert_eq!(*ime, WindowImeState::default());
            if first_frame_rejected(&display) {
                assert!(actions.just_pressed("click"));
                verification.saw_rejected_frame = true;
            }
            assert!(
                Instant::now() < verification.deadline,
                "timed out waiting for native present: {:?}",
                display.last_error()
            );
        }
    }

    fn first_frame_rejected(display: &DesktopPresentation) -> bool {
        display
            .last_error()
            .is_some_and(|error| error.contains(REJECTED_FRAME))
    }

    struct PanelPass {
        image: Handle<RenderImage2d>,
        recorded: Option<(RenderFramePacket, wgpu::Device, wgpu::Buffer)>,
        attempted_window: bool,
    }

    impl RenderPass for PanelPass {
        fn begin_frame(&mut self) {
            self.recorded = None;
        }

        fn abort_frame(&mut self) {
            self.recorded = None;
        }

        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            assert!(context.frame.views().is_empty());
            draw_panel(context)?;
            if matches!(context.frame.target(), RenderFrameTarget::Window(_)) {
                let image = context.frame_image(self.image).expect("companion image");
                let pixels = context.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("UI composite readback"),
                    size: 8,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let mut source = image.texture().as_image_copy();
                source.origin = wgpu::Origin3d {
                    x: PANEL_START - 1,
                    y: PANEL_START,
                    z: 0,
                };
                context.encoder.copy_texture_to_buffer(
                    source,
                    wgpu::TexelCopyBufferInfo {
                        buffer: &pixels,
                        layout: Default::default(),
                    },
                    wgpu::Extent3d {
                        width: 2,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                );
                self.recorded = Some((context.frame.clone(), context.device.clone(), pixels));
                if !std::mem::replace(&mut self.attempted_window, true) {
                    return Err(WgpuRenderError::InvalidTarget(REJECTED_FRAME));
                }
            }
            Ok(())
        }

        fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
            Some(self)
        }
    }

    impl RenderPresentationHook for PanelPass {
        fn on_presented(
            &mut self,
            world: &mut World,
            frame: &RenderFramePacket,
        ) -> Result<(), WgpuRenderError> {
            let RenderFrameTarget::Window(window) = frame.target() else {
                return Ok(());
            };
            let Some((_, device, pixels)) =
                self.recorded.take_if(|(recorded, ..)| *recorded == *frame)
            else {
                return Ok(());
            };
            if world.resource::<UiState>().presented.is_none() {
                check_pixels(&device, &pixels);
            }

            let scale = window.resolution.scale_factor as f32;
            let rect = WindowImeRect::new(
                [PANEL_START as f32 / scale; 2],
                [PANEL_SIZE as f32 / scale; 2],
            );
            let (mut hint, mut ime) = world
                .query_filtered::<(&mut WindowCursorHint, &mut WindowImeState), With<PrimaryWindow>>()
                .single_mut(world)
                .expect("primary window controls");
            *hint = PANEL_CURSOR;
            *ime = WindowImeState {
                enabled: true,
                candidate_rect: Some(rect),
            };
            world.resource_mut::<UiState>().presented = Some((frame.frame_index(), rect));
            Ok(())
        }
    }

    fn check_pixels(device: &wgpu::Device, pixels: &wgpu::Buffer) {
        let (send, receive) = mpsc::channel();
        pixels.map_async(wgpu::MapMode::Read, .., move |result| {
            send.send(result).unwrap()
        });
        let timeout = Duration::from_secs(5);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        receive.recv_timeout(timeout).unwrap().unwrap();
        let pixels = pixels.get_mapped_range(..).unwrap();
        // The green world fade survives outside the panel. The red panel is drawn above the fade.
        assert_eq!(&pixels[..], &[0, 255, 0, 255, 255, 0, 0, 255]);
    }

    fn draw_panel(context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let shader = context
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("external UI panel"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
                @vertex fn vertex(@location(0) point: vec2f) -> @builtin(position) vec4f {
                    return vec4f(point, 0.0, 1.0);
                }
                @fragment fn fragment() -> @location(0) vec4f {
                    return vec4f(1.0, 0.0, 0.0, 1.0);
                }
            "#
                    .into(),
                ),
            });
        let pipeline = context
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("external UI panel"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: 8,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x2],
                    })],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fragment"),
                    targets: &[Some(context.target.format.into())],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
        let points = [-1.0_f32, -1.0, 3.0, -1.0, -1.0, 3.0].map(f32::to_ne_bytes);
        let vertices = context.upload_buffer(
            "external UI vertices",
            wgpu::BufferUsages::VERTEX,
            points.as_flattened(),
        )?;
        let mut pass = context.begin_color_pass("External UI panel", wgpu::LoadOp::Load);
        pass.set_pipeline(&pipeline);
        pass.set_vertex_buffer(0, vertices.slice(..));
        pass.set_scissor_rect(PANEL_START, PANEL_START, PANEL_SIZE, PANEL_SIZE);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}
