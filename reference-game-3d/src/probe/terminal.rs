use std::time::{Duration, Instant};

use nara::{
    ecs::{
        NonSend,
        bevy_ecs::message::{MessageReader, MessageWriter},
    },
    input::{
        ButtonTransitionPhase,
        ButtonTransitionPhase::{Pressed, Released},
        InputEdge, InputEdgeKind, InputFrame, InputPointerId, InputSeatId, InputWindowEvent,
        InputWindowId,
    },
    prelude::*,
    render_core::ExtractedViews,
    render_wgpu::desktop::DesktopPresentation,
    gameplay3d::picking::PickPointer3d,
    ui::{FretAction, UiActionEvent, core::PseudoState},
    window::{Window, WindowId},
};

use crate::{
    GameResult,
    presentation::hud::{
        TERMINAL_ACTION, TERMINAL_BUTTON, VaultUi, authored_node, terminal_surface,
    },
    simulation::{Phase, Run},
};

#[derive(Resource)]
pub(super) struct TerminalProbe {
    stage: Stage,
    blocker: Option<Entity>,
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
        deadline: Instant::now() + Duration::from_secs(35),
    })?;
    app.add_systems(Last, advance)?;
    Ok(())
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
    surfaces: Res<'w, VaultUi>,
    ui: NonSend<'w, Ui>,
    views: Res<'w, ExtractedViews>,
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
        let mode = terminal_surface();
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
        let window = self
            .windows
            .iter()
            .find(|window| window.id == frame.window)?;
        let view = self.views.as_slice().iter().rev().find(|view| {
            view.mapping_3d().is_some() && view.target.window_id(Some(window.id)) == Some(window.id)
        })?;
        let logical =
            view.world_to_viewport_3d(point)?.truncate() / window.resolution.scale_factor as f32;
        // Extract can be one frame ahead of presentation. Check the displayed ray as well.
        let ray = self.pointer.ray_3d(window.id, logical)?;
        if ray.frame_index != frame.frame_index || ray.view != view.id {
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

#[derive(SystemParam)]
struct Input<'w, 's> {
    frame: Res<'w, InputFrame>,
    send: MessageWriter<'w, InputEdge>,
    actions: MessageReader<'w, 's, UiActionEvent>,
    picks: MessageReader<'w, 's, PointerPickEvent3d>,
    fixed: Res<'w, FixedTime>,
}

impl Input<'_, '_> {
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
                    && pick.pointer == PickPointer3d::Pointer(InputPointerId::PRIMARY)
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
        eprintln!("Relay Vault terminal probe at {:?}: {error}", probe.stage);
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
                    "RELAY_VAULT_TERMINAL screen_intercepted=true collider_occluded=true terminal_triggers=1 phase=Escape"
                );
                Stage::Passed
            }
            stage => {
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
                                        Transform3d::from_translation(target.blocker_center),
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
