//! A logical window uses the same Fret routing and GPU passes as the native window.
//! The only scripted input accepted by the driver is a physical gamepad sample.
use crate::{
    PilotInput, Round, TITLE, WINDOW_SIZE,
    campaign::{Campaign, Sector},
    desktop::{
        self,
        hud::HudState,
        menu::{self, MenuFlow, MenuOrigin, Screen},
        settings::{
            self, BindDevice, BindingSlot, ControlAction, PromptDevices, Settings, SettingsSnapshot,
        },
    },
};
use GamepadButton::*;
use nara::{
    app::{FrameIntent, FrameIntentSet},
    ecs::{bevy_ecs::message::MessageReader, schedule::IntoScheduleConfigs},
    input::{
        ActionContext, ActionPhase, AxisValue,
        ButtonTransitionPhase::{Pressed, Released},
        ConfirmConvention, GamepadLayout, InputBinding, InputEdge, InputEdgeKind, InputFrame,
        InputSeatId, InputWindowEvent, InputWindowId, PromptDevice, PromptFamily,
    },
    prelude::*,
    render_wgpu::OffscreenRunner,
    save::prelude::{ManagedSaveSlot, SaveStore},
    ui::{
        FretAction, Ui, UiActionEvent,
        core::{ChangeSource, SeatId, text::TextContent},
    },
    window::{Window, WindowPlugin, WindowResolution},
};
use std::{
    error::Error,
    path::Path,
    time::{Duration, Instant},
};
type Check<T = ()> = Result<T, Box<dyn Error>>;
const PAD: u64 = 113;
const SEAT: InputSeatId = InputSeatId::PRIMARY;
const RESTART: BindingSlot = BindingSlot {
    action: ControlAction::Restart,
    device: BindDevice::Gamepad,
};
const ROW: &str = "rebind-restart-gamepad";
const STEP: Duration = Duration::from_nanos(16_666_667);

#[derive(Resource, Default, Debug)]
struct Audit {
    keyboard_edges: usize,
    mouse_edges: usize,
    gamepad_edges: usize,
    synthetic_ui_clicks: usize,
    modal_gameplay_started: usize,
    modal_gameplay_motion: usize,
    restarts: usize,
}
// Sample before menu transitions invalidate contributions, including zero-tick frames.
fn audit(
    frame: Res<InputFrame>,
    actions: Res<ActionState>,
    flow: Res<MenuFlow>,
    mut audit: ResMut<Audit>,
    mut events: MessageReader<UiActionEvent>,
) {
    for event in events.read() {
        if event.name.as_deref() != Some("menu-focus")
            && let FretAction::Trigger { source_kind, .. } | FretAction::SetPath { source_kind, .. } =
                &event.action
            && *source_kind != ChangeSource::Gamepad
        {
            audit.synthetic_ui_clicks += 1;
        }
    }
    for edge in frame.edges() {
        match edge.kind {
            InputEdgeKind::Gamepad { .. } => audit.gamepad_edges += 1,
            InputEdgeKind::Window(_) => (),
            InputEdgeKind::Key { .. } | InputEdgeKind::Text(_) | InputEdgeKind::Ime(_) => {
                audit.keyboard_edges += 1
            }
            _ => audit.mouse_edges += 1,
        }
    }
    if flow.screen != Screen::Playing {
        audit.modal_gameplay_started += actions
            .edges()
            .iter()
            .filter(|e| e.context == ActionContext::gameplay() && e.phase == ActionPhase::Started)
            .count();
        audit.modal_gameplay_motion += usize::from(actions.axis_2d("move") != Vec2::ZERO);
    } else if actions.just_pressed("restart") {
        audit.restarts += 1;
    }
}
struct Probe {
    runner: OffscreenRunner,
    deadline: Instant,
    last_focus: Option<Option<String>>,
    direct_focus_assignments: usize,
}
impl Probe {
    fn world(&self) -> &World {
        self.runner.runtime().world()
    }
    fn flow(&self) -> &MenuFlow {
        self.world().resource()
    }
    fn settings(&self) -> &Settings {
        self.world().resource()
    }
    fn round(&self) -> &Round {
        self.world().resource()
    }
    fn focus(&self) -> Option<String> {
        let doc = self
            .world()
            .non_send::<Ui>()
            .document(self.flow().ui_id()?)?;
        let tree = doc.tree();
        tree.key(tree.focused_for_seat(SeatId(SEAT.get()))?)
            .map(str::to_owned)
    }
    fn check(&self, condition: bool, what: &str) -> Check {
        if !condition {
            return Err(format!(
                "{what} (screen {:?}, focus {:?}, capture {:?}, audit {:?})",
                self.flow().screen,
                self.focus(),
                self.flow().capture,
                self.world().resource::<Audit>()
            )
            .into());
        }
        Ok(())
    }
    fn text(&self, key: &str) -> Option<String> {
        let id = self
            .flow()
            .ui_id()
            .unwrap_or_else(|| self.world().resource::<HudState>().id());
        let doc = self.world().non_send::<Ui>().document(id)?;
        let tree = doc.tree();
        match tree.text_content(tree.find_by_key(doc.root(), key)?)? {
            TextContent::Plain(s) => Some(s.to_string()),
            _ => None,
        }
    }
    fn data(&self, path: &str) -> Option<String> {
        let doc = self
            .world()
            .non_send::<Ui>()
            .document(self.flow().ui_id()?)?;
        let data = doc.data();
        data.get(data.find_path(path)?)?.as_str().map(str::to_owned)
    }
    fn frame(&mut self, inputs: impl IntoIterator<Item = GamepadInputKind>) -> Check {
        self.check(Instant::now() < self.deadline, "gamepad probe timed out")?;
        let result = self.runner.runtime_mut().with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for kind in inputs {
                    world.write_message(InputEdge::new(
                        InputWindowId::PRIMARY,
                        SEAT,
                        InputEdgeKind::Gamepad { gamepad: PAD, kind },
                    ));
                }
            })
        })?;
        if let Some(fault) = result.post_operation_fault {
            return Err(format!("ingress fault {fault:?}").into());
        }
        // Only a runtime step may change focus. Check both sides of probe ingress.
        if self
            .last_focus
            .as_ref()
            .is_some_and(|last| last != &self.focus())
        {
            self.direct_focus_assignments += 1;
        }
        self.runner.step(STEP)?;
        self.last_focus = Some(self.focus());
        Ok(())
    }
    fn tap(&mut self, button: GamepadButton) -> Check {
        self.frame([Pressed, Released].map(|phase| GamepadInputKind::Button { button, phase }))
    }
    fn navigate(&mut self, target: &str, button: GamepadButton) -> Check {
        for _ in 0..32 {
            if self.focus().as_deref() == Some(target) {
                return Ok(());
            }
            self.tap(button)?;
        }
        self.check(false, &format!("navigation missed {target}"))
    }
    fn layout(&mut self, layout: GamepadLayout, family: PromptFamily) -> Check {
        let result = self.runner.runtime_mut().with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                // Connected edges carry an ID only. Supply the same metadata a native backend provides.
                world.insert_resource(PromptDevices(vec![PromptDevice {
                    seat: SEAT,
                    gamepad: PAD,
                    layout,
                }]));
            })
        })?;
        if result.post_operation_fault.is_some() {
            return Err("layout change failed".into());
        }
        self.frame([
            GamepadInputKind::Connected,
            GamepadInputKind::Button {
                button: Select,
                phase: Pressed,
            },
            GamepadInputKind::Button {
                button: Select,
                phase: Released,
            },
        ])?;
        self.check(
            self.world().resource::<ActiveInputDevice>().primary() == InputDeviceKind::Gamepad(PAD)
                && settings::Prompts::from_world(self.world()).is_some_and(|p| p.family == family),
            "incorrect active layout",
        )
    }
    fn capture(&mut self, confirm: GamepadButton) -> Check {
        for phase in [Pressed, Released] {
            self.frame([GamepadInputKind::Button {
                button: confirm,
                phase,
            }])?;
            self.check(
                self.flow().capture == Some(RESTART)
                    && self.world().resource::<InputCapture>().is_active(SEAT),
                "capture must wait for a fresh press",
            )?;
        }
        Ok(())
    }
}
fn stick(value: f32) -> GamepadInputKind {
    GamepadInputKind::Axis {
        axis: GamepadAxis::LeftStickX,
        value: AxisValue::new(value).unwrap(),
    }
}

pub fn verify_dw9_input(save_dir: &Path) -> Check {
    desktop::fresh_save_directory(save_dir)?;
    let store = || SaveStore::in_dir(save_dir);
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let adapter = gpu.adapter().get_info().name;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    app.add_plugin(WindowPlugin {
        primary_window: Some(Window::new(
            TITLE,
            WindowResolution::new(WINDOW_SIZE.0, WINDOW_SIZE.1),
        )),
    })?;
    desktop::configure_presentation(&mut app, RenderTarget::PrimaryWindow, Some(store()))?;
    app.insert_resource(Campaign::default())?;
    desktop::install_current_runtime(&mut app, Sector::One)?;
    desktop::fonts::install(app.world_mut()?)?;
    menu::install(app.world_mut()?).map_err(|e| e.to_string())?;
    app.init_resource::<Audit>()?.add_systems(
        FrameIntent,
        audit.in_set(FrameIntentSet::Collect).before(menu::route),
    )?;
    app.world_mut()?.write_message(InputEdge::new(
        InputWindowId::PRIMARY,
        SEAT,
        InputEdgeKind::Window(InputWindowEvent::Focused(true)),
    ));
    let mut p = Probe {
        runner: OffscreenRunner::new_window(gpu, app, Default::default())?,
        last_focus: None,
        direct_focus_assignments: 0,
        deadline: Instant::now() + Duration::from_secs(115),
    };
    p.frame([])?;
    while !desktop::gallery_ready(p.world(), Sector::One) {
        p.frame([])?;
    }
    // 1–5. Spatial navigation, then both shoulder directions and the authored control order.
    p.layout(GamepadLayout::Xbox, PromptFamily::Xbox)?;
    p.check(
        p.flow().screen == Screen::Title && p.focus().as_deref() == Some("new-run"),
        "initial title focus",
    )?;
    p.tap(DPadDown)?;
    p.check(
        p.focus().as_deref() != Some("new-run"),
        "D-pad did not move focus",
    )?;
    p.navigate("settings", RightShoulder)?;
    p.tap(South)?;
    p.check(
        p.flow().screen == Screen::Settings(MenuOrigin::Title),
        "enter title settings",
    )?;
    let focus = p.focus();
    p.tap(RightShoulder)?;
    p.check(p.focus() != focus, "next tab")?;
    p.tap(LeftShoulder)?;
    p.check(p.focus() == focus, "previous tab")?;
    p.navigate(ROW, RightShoulder)?;
    // 6–8. Check the very first host frame, without pumping a second frame for projection.
    p.capture(South)?;
    p.check(
        p.settings().binding(RESTART) == InputBinding::GamepadButton(West.code()),
        "opening Confirm rebound Restart",
    )?;
    let revision = p
        .world()
        .resource::<ActionMaps>()
        .evaluator()
        .revision(SEAT);
    p.tap(North)?;
    p.check(
        p.flow().capture.is_none()
            && p.settings().binding(RESTART) == InputBinding::GamepadButton(North.code())
            && p.world()
                .resource::<ActionMaps>()
                .evaluator()
                .revision(SEAT)
                > revision
            && p.text("restart-gamepad-label").as_deref() == Some("Y")
            && p.data("bindings.restart_gamepad").as_deref() == Some("Y")
            && p.data("settings.preview")
                .is_some_and(|s| s.contains("Y  Restart")),
        "same-frame rebind projection",
    )?;
    // 9–12. The new cancel must end only capture, restoring the selected row.
    p.navigate("east-confirm", LeftShoulder)?;
    p.tap(South)?;
    p.check(
        p.settings().confirm_convention == ConfirmConvention::EastConfirm
            && p.world().resource::<ActionMaps>().confirm_convention(SEAT)
                == ConfirmConvention::EastConfirm,
        "confirm convention",
    )?;
    p.navigate(ROW, RightShoulder)?;
    p.frame([])?;
    p.check(
        p.text("prompt-preview").is_some_and(|s| {
            s.contains("B  Confirm") && s.contains("A  Cancel") && s.contains("Y  Restart")
        }),
        "painted prompt preview",
    )?;
    if let Some(path) = std::env::var_os("NARA_DW9_SCREENSHOT") {
        let frame = p.runner.render_current()?;
        p.runner.write_primary_png(&frame, path)?;
    }
    p.capture(East)?;
    p.check(
        p.data("menu.note").is_some_and(|s| s.contains("A cancels")),
        "dynamic capture cancel prompt",
    )?;
    p.tap(South)?;
    p.check(
        p.focus().as_deref() == Some(ROW)
            && p.flow().capture.is_none()
            && p.settings().binding(RESTART) == InputBinding::GamepadButton(North.code()),
        "cancel must restore the row",
    )?;
    p.tap(South)?;
    p.check(
        p.flow().screen == Screen::Title && p.focus().as_deref() == Some("settings"),
        "restore title settings focus",
    )?;
    // 13–15. Exercise the fixed input path and the real pause action.
    p.navigate("new-run", LeftShoulder)?;
    p.tap(East)?;
    while p.flow().screen != Screen::Playing {
        p.frame([])?;
    }
    let origin = p.round().position();
    p.frame([stick(0.85)])?;
    while p.round().position().distance(origin) < 1.0 {
        p.frame([])?;
    }
    p.frame([stick(0.)])?;
    p.check(
        p.text("controls").is_some_and(|s| s.contains("Y  Retry")),
        "Xbox HUD",
    )?;
    p.tap(Start)?;
    p.check(
        p.flow().screen == Screen::Paused && p.focus().as_deref() == Some("resume"),
        "pause",
    )?;
    let paused = p.round().clone();
    // 16–19. Keep the axis and restart physically held across both modal boundaries.
    p.frame([
        stick(0.85),
        GamepadInputKind::Button {
            button: North,
            phase: Pressed,
        },
    ])?;
    p.navigate("settings", RightShoulder)?;
    p.tap(East)?;
    p.check(
        p.flow().screen == Screen::Settings(MenuOrigin::Paused),
        "paused settings",
    )?;
    p.tap(South)?;
    p.check(
        p.flow().screen == Screen::Paused
            && p.focus().as_deref() == Some("settings")
            && p.round() == &paused,
        "restore pause settings focus",
    )?;
    p.tap(Start)?;
    p.check(p.flow().screen == Screen::Playing, "resume via Start")?;
    for _ in 0..3 {
        p.frame([])?;
    }
    p.check(
        p.round().elapsed > paused.elapsed
            && p.round().position() == paused.position()
            && p.world().resource::<PilotInput>().movement == Vec2::ZERO
            && p.world().resource::<Audit>().restarts == 0,
        "held movement or restart leaked on resume",
    )?;
    // 20–21. A new press must restart once. Reopen the committed file through the game loader.
    p.frame([
        stick(0.),
        GamepadInputKind::Button {
            button: North,
            phase: Released,
        },
    ])?;
    let before = p.round().elapsed;
    p.tap(North)?;
    p.frame([])?;
    p.check(
        p.world().resource::<Audit>().restarts == 1
            && p.round().elapsed < before
            && p.round().position() == origin,
        "fresh restart",
    )?;
    let flush = p.runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world
                .resource_mut::<ManagedSaveSlot<SettingsSnapshot>>()
                .flush_blocking()
        })
    })?;
    flush.output?;
    let mut reopened = World::new();
    settings::install(&mut reopened, Some(store())).map_err(|e| e.to_string())?;
    let loaded = reopened.resource::<Settings>();
    p.check(
        loaded == p.settings()
            && loaded.confirm_convention == ConfirmConvention::EastConfirm
            && loaded.binding(RESTART) == InputBinding::GamepadButton(North.code()),
        "save round trip",
    )?;
    // 22–24. Keep the physical binding and change the layout, then damage an unrelated record.
    for (layout, family, retry, confirm) in [
        (
            GamepadLayout::PlayStation,
            PromptFamily::PlayStation,
            "Triangle",
            "Circle",
        ),
        (GamepadLayout::Nintendo, PromptFamily::Nintendo, "X", "A"),
    ] {
        p.frame([GamepadInputKind::Disconnected])?;
        p.layout(layout, family)?;
        p.check(
            p.text("controls")
                .is_some_and(|s| s.contains(&format!("{retry}  Retry")))
                && settings::Prompts::from_world(p.world())
                    .unwrap()
                    .navigation("ui.confirm")
                    == confirm,
            "layout-specific glyphs",
        )?;
    }
    let corrupt = SettingsSnapshot::from(loaded).with_invalid_override();
    let recovered = nara::save::round_trip_typed_snapshot(&corrupt)?.into_settings();
    p.check(&recovered == loaded, "partial override recovery")?;
    let audit = p.world().resource::<Audit>();
    let contexts = p
        .world()
        .resource::<ActionMaps>()
        .context_stack()
        .layers()
        .count();
    let capture =
        p.world().resource::<InputCapture>().is_active(SEAT) || p.flow().capture.is_some();
    p.check(
        audit.keyboard_edges == 0
            && audit.mouse_edges == 0
            && audit.synthetic_ui_clicks == 0
            && p.direct_focus_assignments == 0
            && audit.gamepad_edges > 0
            && audit.modal_gameplay_started == 0
            && audit.modal_gameplay_motion == 0
            && contexts == 0
            && !capture,
        "input isolation",
    )?;
    let receipt = format!(
        "NIGHT_RELAY_DW9_INPUT steps=24 gamepad_only=true gamepad_edges={} keyboard_edges={} mouse_edges={} synthetic_ui_clicks={} direct_focus_assignments_by_probe={} menu_navigation=true rebind=true prompt_same_frame=true confirm_swap=true pause_resume=true focus_restore=true modal_gameplay_started={} modal_gameplay_motion={} overrides_round_trip=true playstation=Triangle nintendo=X partial_recovery=true contexts_remaining={contexts} capture_remaining={capture} adapter={adapter:?}",
        audit.gamepad_edges,
        audit.keyboard_edges,
        audit.mouse_edges,
        audit.synthetic_ui_clicks,
        p.direct_focus_assignments,
        audit.modal_gameplay_started,
        audit.modal_gameplay_motion
    );
    p.runner.finish()?;
    println!("{receipt}");
    Ok(())
}
