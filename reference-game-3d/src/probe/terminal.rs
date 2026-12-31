use std::time::{Duration, Instant};

use nara::{
    ecs::{
        NonSend,
        bevy_ecs::message::{MessageReader, MessageWriter},
    },
    input::{
        ButtonTransitionPhase,
        ButtonTransitionPhase::{Pressed, Released},
        FixedActionState, GamepadButton, GamepadInputKind, InputEdge, InputEdgeKind, InputFrame,
        InputPointerId, InputSeatId, InputWindowEvent, InputWindowId, TouchPhase,
    },
    picking::PickPointer,
    prelude::*,
    render_core::WorldCanvasFrame,
    render_wgpu::desktop::DesktopPresentation,
    ui::{FretAction, UiActionEvent, core::PseudoState},
    window::{Window, WindowId, WindowResolution, backend::BackendWindowHandles},
};

use crate::{
    GameResult,
    presentation::hud::{TERMINAL_ACTION, TERMINAL_BUTTON, VaultUi, authored_node},
    simulation::{Phase, Run},
};

#[derive(Resource)]
pub(super) struct TerminalProbe {
    stage: Stage,
    blocker: Option<Entity>,
    simultaneous: [Option<nara::input::TouchOwner>; 4],
    deadline: Instant,
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Setup,
    PrepareBlocker,
    WaitForPause,
    ScreenClick(Click),
    ResetPauseKey {
        window: WindowId,
        tick: u64,
    },
    WaitForResume,
    OccludedClick(Click),
    ShortRangeClick {
        click: Click,
        camera: Entity,
        previous: RayPick3d,
    },
    NoPickClick {
        click: Click,
        camera: Entity,
        previous: RayPick3d,
    },
    WaitForRemoval(Entity),
    FourTouches(Click, u64, nara::audio::AudioEpoch),
    Retiring(Click, u64, nara::audio::AudioEpoch),
    Recovering(u64, nara::audio::AudioEpoch),
    FreshTouch(Click, nara::audio::AudioEpoch),
    PadPause,
    PadResume,
    Restored,
    PadConfirm,
    WaitForPadEscape(u64),
    ResetAfterPad,
    FinalClick,
    TerminalClick(Click),
    WaitForEscape(u64),
    Passed,
    Failed,
}

impl TerminalProbe {
    pub(super) fn passed(&self) -> bool {
        matches!(self.stage, Stage::Passed)
    }
}

pub(super) fn install(app: &mut App) -> GameResult<()> {
    app.insert_resource(TerminalProbe {
        stage: Stage::Setup,
        blocker: None,
        simultaneous: [None; 4],
        deadline: Instant::now() + Duration::from_secs(35),
    })?;
    use nara::ecs::schedule::IntoScheduleConfigs;
    app.add_systems(
        First,
        retire_after_routing.after(nara::input::InputSet::RouteWorldUi),
    )?;
    app.add_systems(Last, advance)?;
    Ok(())
}

// Retire only after all four contacts have passed through the native routers.
// Cancel pending gameplay samples before calibration, just like a seat loss.
fn retire_after_routing(
    mut probe: ResMut<TerminalProbe>,
    handles: Res<BackendWindowHandles>,
    lifecycle: Res<nara::window::LifecycleStateMachine>,
    mut controls: ResMut<nara::input::VirtualControls>,
    mut actions: ResMut<nara::input::ActionState>,
) {
    if let Stage::FourTouches(click, old, _) = probe.stage
        && let Some(stamp) = handles
            .current_presentation(click.window)
            .map(|p| p.surface)
        && stamp.binding.get() == old
    {
        probe.simultaneous = [101, 102, 103, 104].map(|id| {
            controls.owner(nara::input::TouchKey {
                window: InputWindowId::new(click.window.get()),
                seat: InputSeatId::PRIMARY,
                id,
            })
        });
        if lifecycle.record(nara::window::LifecycleEvent::SurfaceLost { stamp })
            != Ok(nara::window::TransitionOutcome::Applied)
        {
            return;
        }
        handles.set_surface_available(click.window, false);
        controls.cancel_seat(InputSeatId::PRIMARY, &mut actions);
    }
}
#[derive(Clone, Copy, Debug)]
struct Click {
    window: WindowId,
    logical: Vec2,
    button: MouseButton,
}

struct Target {
    click: Click,
    blocker_center: Vec3,
    enabled: bool,
    menu_visible: bool,
}

#[derive(SystemParam)]
struct Presented<'w, 's> {
    desktop: Res<'w, DesktopPresentation>,
    handles: Res<'w, BackendWindowHandles>,
    controls: Res<'w, nara::input::VirtualControls>,
    surfaces: Res<'w, VaultUi>,
    ui: NonSend<'w, Ui>,
    canvas: Option<Res<'w, WorldCanvas>>,
    windows: Query<'w, 's, &'static Window>,
    pointer: WorldPointer<'w, 's>,
    cameras: Query<'w, 's, &'static RayPick3d>,
}

impl Presented<'_, '_> {
    fn target(&self) -> Option<Target> {
        let frame = self.desktop.latest()?;
        let hud = self.surfaces.hud?;
        let terminal = self.surfaces.terminal;
        for id in [hud, terminal] {
            let ui_frame = self.ui.presentation(id)?;
            if ui_frame.window != frame.window || ui_frame.frame_index != frame.frame_index {
                return None;
            }
        }
        let window = self
            .windows
            .iter()
            .find(|window| window.id == frame.window)?;
        let resolution = window.resolution;
        // The survey camera covers the window. Resolve it from the displayed
        // geometry, since extraction can already be preparing another frame.
        let center = Vec2::new(
            resolution.physical_width as f32,
            resolution.physical_height as f32,
        ) / (2.0 * resolution.scale_factor as f32);
        let (stamp, mut views) = self.pointer.arbitrate(window.id, center, None)?;
        if stamp.frame_index != frame.frame_index {
            return None;
        }
        let view = views.find(|v| v.mapping_3d().is_some())?;
        let panel = self.ui.world_presentation(
            terminal,
            RenderTarget::Window(window.id),
            view.id,
            stamp,
        )?;
        let mode = panel.mode;
        let UiSurfaceMode::WorldSpace3d {
            transform,
            size_meters,
            resolution,
            ..
        } = mode
        else {
            return None;
        };
        let document = self.ui.document(terminal)?;
        let tree = document.tree();
        let button = authored_node(tree, document.root(), TERMINAL_BUTTON)?;
        let bounds = tree.visual_bounds(button)?;
        let local = Vec2::new(
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        );
        let uv = local / Vec2::new(resolution.width as f32, resolution.height as f32);
        let point = transform.transform_point3(
            ((uv - Vec2::splat(0.5)) * size_meters * Vec2::new(1.0, -1.0)).extend(0.0),
        );
        let logical = raster_to_logical(
            panel.view.world_to_viewport_3d(point)?.truncate(),
            window.resolution,
            self.canvas.as_deref().copied(),
        )?;
        let ray = self.pointer.ray_3d(window.id, logical)?;
        if ray.presentation != stamp || ray.view != view.id {
            return None;
        }
        let hit = mode.intersect_world_ray(ray.ray)?;
        if !bounds.contains(hit.x, hit.y) || hit.distance <= 1.0 {
            return None;
        }
        let screen = self.ui.document(hud)?;
        Some(Target {
            click: Click {
                window: window.id,
                logical,
                button: MouseButton::Left,
            },
            blocker_center: ray.ray.origin() + ray.ray.direction() * (hit.distance - 0.7),
            enabled: !tree.pseudo_state(button).contains(PseudoState::DISABLED),
            menu_visible: authored_node(screen.tree(), screen.root(), "run-menu").is_some(),
        })
    }
}

fn raster_to_logical(
    pixel: Vec2,
    window: WindowResolution,
    canvas: Option<WorldCanvas>,
) -> Option<Vec2> {
    let Some(canvas) = canvas else {
        return Some(pixel / window.scale_factor as f32);
    };
    let frame = WorldCanvasFrame::new(canvas, window)?;
    let extent = frame.extent();
    let uv = pixel / Vec2::new(extent.width as f32, extent.height as f32);
    // uv_to_panel already returns logical points, including DPI and letterboxing.
    frame
        .mapping()
        .uv_to_panel(uv.to_array())
        .map(Vec2::from_array)
}

#[test]
fn drs_projection_uses_the_displayed_canvas_and_applies_dpi_once() {
    let window = WindowResolution::new(1120, 720).with_scale_factor(1.75);
    let canvas = WorldCanvas::from_pixel_art(
        nara::render_core::PixelArtPreset2d::new([840, 540].into()).with_integer_scaling(false),
    );
    let pixel = Vec2::new(630.0, 135.0);
    let point = raster_to_logical(pixel, window, canvas).unwrap();
    assert!(point.abs_diff_eq(Vec2::new(840., 180.) / 1.75, 0.001));
    assert_eq!(
        raster_to_logical(Vec2::new(840., 180.), window, None),
        Some(point)
    );
}

#[derive(SystemParam)]
struct Input<'w, 's> {
    frame: Res<'w, InputFrame>,
    send: MessageWriter<'w, InputEdge>,
    actions: MessageReader<'w, 's, UiActionEvent>,
    picks: MessageReader<'w, 's, PointerPickEvent3d>,
    fixed: Res<'w, FixedTime>,
    gameplay: Res<'w, FixedActionState>,
    mixer: Res<'w, AudioMixer>,
}

impl Input<'_, '_> {
    fn edge(&mut self, window: WindowId, kind: InputEdgeKind) {
        self.send.write(InputEdge::new(
            InputWindowId::new(window.get()),
            InputSeatId::PRIMARY,
            kind,
        ));
    }
    fn pad(&mut self, window: WindowId, button: GamepadButton) {
        for phase in [Pressed, Released] {
            self.edge(
                window,
                InputEdgeKind::Gamepad {
                    gamepad: 1,
                    kind: GamepadInputKind::Button { button, phase },
                },
            );
        }
    }
    fn touch(&mut self, click: Click, id: u64, phase: TouchPhase) {
        self.edge(
            click.window,
            InputEdgeKind::Touch {
                id,
                phase,
                position: click.logical,
                force: None,
            },
        );
    }
    fn click(&mut self, click: Click) {
        self.focus(click.window);
        for phase in [Pressed, Released] {
            self.send.write(InputEdge::new(
                InputWindowId::new(click.window.get()),
                InputSeatId::PRIMARY,
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button: click.button,
                    phase,
                    position: Some(click.logical),
                },
            ));
        }
    }

    fn pause_key(&mut self, window: WindowId, phase: ButtonTransitionPhase) {
        self.send.write(InputEdge::new(
            InputWindowId::new(window.get()),
            InputSeatId::PRIMARY,
            InputEdgeKind::Key {
                key: KeyCode::Escape,
                phase,
            },
        ));
    }

    fn focus(&mut self, window: WindowId) {
        self.send.write(InputEdge::new(
            InputWindowId::new(window.get()),
            InputSeatId::PRIMARY,
            InputEdgeKind::Window(InputWindowEvent::Focused(true)),
        ));
    }

    fn touch_owner(&self, id: u64) -> Option<nara::input::TouchOwner> {
        self.frame
            .edges()
            .iter()
            .enumerate()
            .find_map(|(index, edge)| match edge.kind {
                InputEdgeKind::Touch {
                    id: contact,
                    phase: TouchPhase::Started,
                    ..
                } if contact == id => self.frame.touch_owner(index),
                _ => None,
            })
    }

    fn receipt(&mut self, click: Click, terminal: UiId) -> Receipt {
        let consumed = self
            .frame
            .edges()
            .iter()
            .enumerate()
            .filter_map(|(index, edge)| {
                if edge.window.get() == click.window.get()
                    && edge.seat == InputSeatId::PRIMARY
                    && let InputEdgeKind::PointerButton {
                        pointer: InputPointerId::PRIMARY,
                        button,
                        phase,
                        position: Some(position),
                    } = edge.kind
                    && button == click.button
                    && position == click.logical
                {
                    Some((phase, self.frame.is_consumed(index)))
                } else {
                    None
                }
            })
            .collect();
        let picks = self
            .picks
            .read()
            .filter_map(|event| {
                if let PointerPickEvent3d::Click { pick, button } = event
                    && *button == click.button
                    && pick.window == click.window
                    && pick.seat == InputSeatId::PRIMARY
                    && pick.pointer == PickPointer::Pointer(InputPointerId::PRIMARY)
                    && pick.logical_position == click.logical
                {
                    Some(pick.hit.entity)
                } else {
                    None
                }
            })
            .collect();
        let triggers = self
            .actions
            .read()
            .filter(|event| {
                event.ui == terminal
                    && event.name.as_deref() == Some(TERMINAL_ACTION)
                    && matches!(event.action, FretAction::Trigger { .. })
            })
            .count();
        Receipt {
            consumed,
            picks,
            triggers,
        }
    }
}

#[derive(Debug)]
struct Receipt {
    consumed: Vec<(ButtonTransitionPhase, bool)>,
    picks: Vec<Entity>,
    triggers: usize,
}

impl Receipt {
    fn verify(&self, consumed: bool, picks: &[Entity], triggers: usize) -> Result<(), String> {
        if self.consumed == [(Pressed, consumed), (Released, consumed)]
            && self.picks == picks
            && self.triggers == triggers
        {
            Ok(())
        } else {
            Err(format!(
                "expected consumed={consumed}, picks={picks:?}, terminal triggers={triggers}; got {self:?}"
            ))
        }
    }
}

fn advance(
    mut probe: ResMut<TerminalProbe>,
    mut run: ResMut<Run>,
    presented: Presented,
    physics: Res<PhysicsWorld3d>,
    mut input: Input,
    mut commands: Commands,
    mut exit: ResMut<AppExitRequests>,
) {
    if matches!(probe.stage, Stage::Passed | Stage::Failed) {
        return;
    }
    let result = if Instant::now() >= probe.deadline {
        Err("timed out waiting for terminal verification".into())
    } else {
        probe.step(&mut run, &presented, &physics, &mut input, &mut commands)
    };
    if let Err(error) = result {
        eprintln!(
            "Relay Vault terminal probe at {:?} (phase={:?}, paused={}, focus={:?}): {error}",
            probe.stage,
            run.phase,
            run.paused,
            presented.ui.causal_snapshot().focus
        );
        if let Some(blocker) = probe.blocker.take() {
            commands.entity(blocker).despawn();
        }
        probe.stage = Stage::Failed;
        exit.request_exit();
    }
}

impl TerminalProbe {
    fn step(
        &mut self,
        run: &mut Run,
        presented: &Presented,
        physics: &PhysicsWorld3d,
        input: &mut Input,
        commands: &mut Commands,
    ) -> Result<(), String> {
        let terminal = presented.surfaces.terminal;
        self.stage = match self.stage {
            Stage::ScreenClick(click) => {
                input.receipt(click, terminal).verify(true, &[], 0)?;
                let overlay = presented.surfaces.hud.ok_or("missing pause overlay")?;
                let owned = input.touch_owner(104)
                    == Some(nara::input::TouchOwner::ScreenUi(
                        nara::input::UiRouteToken(overlay.raw()),
                    ));
                if !owned || leaked(&input.gameplay) {
                    return Err("pause overlay did not own the touch".into());
                }
                if !run.paused || run.phase != Phase::ChargeGate {
                    return Err("the pause scrim did not preserve the charged, paused run".into());
                }
                Stage::ResetPauseKey {
                    window: click.window,
                    tick: input.fixed.tick(),
                }
            }
            Stage::OccludedClick(click) => {
                let blocker = self.blocker.ok_or("the probe collider is missing")?;
                input
                    .receipt(click, terminal)
                    .verify(false, &[blocker], 0)?;
                if run.phase != Phase::ChargeGate {
                    return Err("the occluded click activated the terminal".into());
                }
                let camera = presented
                    .pointer
                    .ray_3d(click.window, click.logical)
                    .ok_or("the presented terminal ray disappeared")?
                    .camera;
                let previous = *presented
                    .cameras
                    .get(camera)
                    .map_err(|_| "missing gameplay pick settings")?;
                commands.entity(camera).insert(RayPick3d {
                    max_distance: 0.0,
                    ..previous
                });
                input.click(click);
                Stage::ShortRangeClick {
                    click,
                    camera,
                    previous,
                }
            }
            Stage::ShortRangeClick {
                click,
                camera,
                previous,
            } => {
                input.receipt(click, terminal).verify(false, &[], 0)?;
                commands.entity(camera).remove::<RayPick3d>();
                input.click(click);
                Stage::NoPickClick {
                    click,
                    camera,
                    previous,
                }
            }
            Stage::NoPickClick {
                click,
                camera,
                previous,
            } => {
                input.receipt(click, terminal).verify(false, &[], 0)?;
                commands.entity(camera).insert(previous);
                let blocker = self.blocker.ok_or("the probe collider is missing")?;
                commands.entity(blocker).despawn();
                self.blocker = None;
                Stage::WaitForRemoval(blocker)
            }
            Stage::FourTouches(click, old, epoch) => {
                use nara::input::{TouchOwner, UiRouteToken, VirtualControlId};
                let hud = presented.surfaces.hud.ok_or("missing HUD")?;
                let owners = [101, 102, 103, 104].map(|id| input.touch_owner(id));
                if owners != self.simultaneous
                    || owners
                        != [
                            Some(TouchOwner::VirtualControl(VirtualControlId(1))),
                            Some(TouchOwner::VirtualControl(VirtualControlId(2))),
                            Some(TouchOwner::WorldUi(UiRouteToken(terminal.raw()))),
                            Some(TouchOwner::ScreenUi(UiRouteToken(hud.raw()))),
                        ]
                {
                    return Err(format!(
                        "incorrect contact owners {owners:?}, live {:?}",
                        self.simultaneous
                    ));
                }
                if presented
                    .handles
                    .current_presentation(click.window)
                    .is_some()
                    || presented.handles.is_surface_target_active(click.window)
                {
                    return Err("retired surface still admits its presentation".into());
                }
                // Exercise the retired backend directly, without a synthetic loss notification.
                input.touch(click, 104, TouchPhase::Cancelled);
                input.click(click);
                input.touch(click, 105, TouchPhase::Started);
                input.touch(click, 105, TouchPhase::Ended);
                Stage::Retiring(click, old, epoch)
            }
            Stage::Retiring(click, old, epoch) => {
                presented.handles.set_surface_available(click.window, true);
                let world =
                    nara::input::TouchOwner::WorldUi(nara::input::UiRouteToken(terminal.raw()));
                if input.touch_owner(105) == Some(world) || leaked(&input.gameplay) {
                    return Err(format!(
                        "unexpected terminal ownership before/after retirement: {:?} {:?}",
                        input.touch_owner(103),
                        input.touch_owner(105)
                    ));
                }
                let receipt = input.receipt(click, terminal);
                if receipt.triggers != 0
                    || !receipt.picks.is_empty()
                    || run.phase != Phase::ChargeGate
                    || input.mixer.causal_snapshot().audio_epoch != Some(epoch)
                {
                    return Err(format!(
                        "stale terminal input survived retirement: {receipt:?}"
                    ));
                }
                Stage::Recovering(old, epoch)
            }
            Stage::FreshTouch(click, epoch) => {
                if input.actions.read().any(|a| a.ui == terminal)
                    || run.phase != Phase::ChargeGate
                    || input.touch_owner(106)
                        != Some(nara::input::TouchOwner::WorldUi(nara::input::UiRouteToken(
                            terminal.raw(),
                        )))
                    || input.mixer.causal_snapshot().audio_epoch != Some(epoch)
                {
                    return Err("replacement surface failed fresh touch or audio continuity".into());
                }
                input.touch(click, 106, TouchPhase::Cancelled);
                input.pad(click.window, GamepadButton::Start);
                Stage::PadPause
            }
            Stage::PadResume => {
                let resumes = input
                    .actions
                    .read()
                    .filter(|a| {
                        Some(a.ui) == presented.surfaces.hud
                            && a.name.as_deref() == Some("vault.resume")
                    })
                    .count();
                if resumes != 1 || !run.paused || leaked(&input.gameplay) {
                    return Err(format!(
                        "pause Confirm emitted {resumes} resume actions or leaked gameplay"
                    ));
                }
                Stage::Restored
            }
            Stage::PadConfirm => {
                if input
                    .actions
                    .read()
                    .filter(|a| a.ui == terminal && a.name.as_deref() == Some(TERMINAL_ACTION))
                    .count()
                    != 1
                    || run.phase != Phase::ChargeGate
                    || run.running
                    || !run.grounded
                    || leaked(&input.gameplay)
                {
                    return Err(
                        "gamepad Confirm did not exclusively activate the world terminal".into(),
                    );
                }
                Stage::WaitForPadEscape(input.fixed.tick())
            }
            Stage::WaitForPadEscape(tick) => {
                if input.fixed.tick() <= tick {
                    return Ok(());
                }
                if run.phase != Phase::Escape || leaked(&input.gameplay) {
                    return Err("gamepad terminal action leaked into gameplay".into());
                }
                input.pad(WindowId::PRIMARY, GamepadButton::North);
                Stage::ResetAfterPad
            }
            Stage::TerminalClick(click) => {
                input.receipt(click, terminal).verify(true, &[], 1)?;
                if run.phase != Phase::ChargeGate || run.paused {
                    return Err("the terminal changed the run before the next fixed tick".into());
                }
                Stage::WaitForEscape(input.fixed.tick())
            }
            Stage::ResetPauseKey { window, tick } => {
                if input.fixed.tick() <= tick {
                    return Ok(());
                }
                input.focus(window);
                input.pause_key(window, Pressed);
                Stage::WaitForResume
            }
            Stage::WaitForEscape(tick) => {
                if input.fixed.tick() <= tick {
                    return Ok(());
                }
                if run.phase != Phase::Escape {
                    return Err("terminal input did not unlock the gate in the fixed step".into());
                }
                println!(
                    "RELAY_VAULT_TERMINAL screen_intercepted=true collider_occluded=true terminal_triggers=1 phase=Escape gamepad_confirm=true resume_triggers=1 stale_rejected=true audio_epoch_preserved=true four_contacts=true surface_generation_advanced=true fresh_touch=true"
                );
                Stage::Passed
            }
            stage => {
                if matches!(stage, Stage::Recovering(..))
                    && input.actions.read().any(|a| a.ui == terminal)
                {
                    return Err("retired touch reactivated on recovery".into());
                }
                input.actions.clear();
                input.picks.clear();
                let Some(target) = presented.target() else {
                    return Ok(());
                };
                match stage {
                    Stage::Setup if run.phase == Phase::FindCell => {
                        run.phase = Phase::ChargeGate;
                        Stage::PrepareBlocker
                    }
                    Stage::PrepareBlocker if target.enabled => {
                        if let Some(blocker) = self.blocker {
                            if physics.body_pose(blocker).is_some() {
                                // Desktop frames can present without advancing the fixed clock.
                                input.focus(target.click.window);
                                input.pause_key(target.click.window, Pressed);
                                Stage::WaitForPause
                            } else {
                                stage
                            }
                        } else {
                            self.blocker = Some(
                                commands
                                    .spawn((
                                        Transform::from_translation(target.blocker_center),
                                        Collider3d::Sphere { radius: 0.32 },
                                    ))
                                    .id(),
                            );
                            stage
                        }
                    }
                    Stage::WaitForPause if run.paused && target.menu_visible => {
                        // Fret assigns the menu actions to the primary button.
                        let click = Click {
                            button: MouseButton::Right,
                            ..target.click
                        };
                        input.pause_key(click.window, Released);
                        input.click(click);
                        let scrim = Click {
                            logical: Vec2::splat(12.0),
                            ..click
                        };
                        input.touch(scrim, 104, TouchPhase::Started);
                        input.touch(scrim, 104, TouchPhase::Ended);
                        Stage::ScreenClick(click)
                    }
                    Stage::WaitForResume if !run.paused && target.enabled => {
                        input.pause_key(target.click.window, Released);
                        input.click(target.click);
                        Stage::OccludedClick(target.click)
                    }
                    Stage::WaitForRemoval(blocker)
                        if target.enabled && physics.body_pose(blocker).is_none() =>
                    {
                        let click = target.click;
                        let generation = presented
                            .desktop
                            .latest()
                            .ok_or("missing presented surface")?
                            .surface_generation;
                        let epoch = input
                            .mixer
                            .causal_snapshot()
                            .audio_epoch
                            .ok_or("missing audio epoch")?;
                        let metrics = presented
                            .handles
                            .viewport_metrics(click.window)
                            .ok_or("missing viewport")?;
                        let layout = presented
                            .controls
                            .layout(InputWindowId::new(click.window.get()), InputSeatId::PRIMARY)
                            .filter(|layout| layout.geometry_revision == metrics.geometry_revision)
                            .ok_or("missing current HUD touch layout")?;
                        let hud = presented
                            .ui
                            .document(presented.surfaces.hud.ok_or("missing HUD")?)
                            .ok_or("missing HUD document")?;
                        let title = authored_node(hud.tree(), hud.root(), "hud")
                            .and_then(|id| hud.tree().children(id).first().copied())
                            .and_then(|id| hud.tree().children(id).first().copied())
                            .and_then(|id| hud.tree().visual_bounds(id))
                            .ok_or("missing mission title")?;
                        for (id, control) in (101..).zip(&layout.controls) {
                            input.touch(
                                Click {
                                    logical: (control.region.min + control.region.max) * 0.5,
                                    ..click
                                },
                                id,
                                TouchPhase::Started,
                            );
                        }
                        input.touch(click, 103, TouchPhase::Started);
                        input.touch(
                            Click {
                                logical: Vec2::new(
                                    title.x + title.width * 0.5,
                                    title.y + title.height * 0.5,
                                ),
                                ..click
                            },
                            104,
                            TouchPhase::Started,
                        );
                        Stage::FourTouches(click, generation, epoch)
                    }
                    Stage::Recovering(old, epoch)
                        if target.enabled
                            && presented.desktop.latest().is_some_and(|frame| {
                                frame.surface_generation > old
                                    && presented.handles.current_presentation(frame.window)
                                        == Some(frame.presentation)
                            }) =>
                    {
                        if run.phase != Phase::ChargeGate
                            || input.mixer.causal_snapshot().audio_epoch != Some(epoch)
                        {
                            return Err("recovery disturbed audio or terminal".into());
                        }
                        input.focus(target.click.window);
                        input.touch(target.click, 103, TouchPhase::Ended);
                        input.touch(target.click, 106, TouchPhase::Started);
                        Stage::FreshTouch(target.click, epoch)
                    }
                    Stage::PadPause
                        if run.paused
                            && target.menu_visible
                            && presented.ui.causal_snapshot().focus.trapped =>
                    {
                        input.pad(target.click.window, GamepadButton::South);
                        Stage::PadResume
                    }
                    Stage::Restored if !run.paused && target.enabled && !target.menu_visible => {
                        let ui = presented.ui.causal_snapshot();
                        if ui.surface_id != Some(terminal.raw()) || ui.focus.node_id.is_none() {
                            return Ok(());
                        }
                        if run.phase != Phase::ChargeGate || leaked(&input.gameplay) {
                            return Err("resume changed gameplay".into());
                        }
                        input.pad(target.click.window, GamepadButton::South);
                        Stage::PadConfirm
                    }
                    Stage::ResetAfterPad if run.phase == Phase::FindCell => {
                        run.phase = Phase::ChargeGate;
                        Stage::FinalClick
                    }
                    Stage::FinalClick if target.enabled => {
                        input.click(target.click);
                        Stage::TerminalClick(target.click)
                    }
                    _ => stage,
                }
            }
        };
        Ok(())
    }
}

fn leaked(fixed: &FixedActionState) -> bool {
    [
        "jump",
        "fire",
        "restart",
        "move-forward",
        "move-back",
        "move-left",
        "move-right",
    ]
    .into_iter()
    .any(|a| fixed.button(a) || fixed.just_pressed(a))
        || fixed.axis_2d(crate::simulation::MOVE) != Vec2::ZERO
        || fixed.axis_2d(crate::simulation::SCREEN_MOVE) != Vec2::ZERO
        || fixed.just_pressed_in(
            &crate::simulation::command_context(),
            crate::simulation::RESTART,
        )
}

#[cfg(test)]
mod tests;
