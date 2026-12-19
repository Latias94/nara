//! Transactional Fret season controls and keyboard shortcuts.

use std::fmt::Write as _;

use nara::prelude::*;

use crate::{
    DemoResult, ShowcaseRevisions,
    seasons::{SeasonController, SeasonId, TimeOfDay, TransitionSpeed},
    world_layout::CameraShotKind,
};

const ACTIONS: &[(&str, Control)] = &[
    ("ghibli.spring", Control::Season(SeasonId::Spring)),
    ("ghibli.summer", Control::Season(SeasonId::Summer)),
    ("ghibli.autumn", Control::Season(SeasonId::Autumn)),
    ("ghibli.winter", Control::Season(SeasonId::Winter)),
    ("ghibli.fast", Control::Speed(TransitionSpeed::Stress1s)),
    ("ghibli.normal", Control::Speed(TransitionSpeed::Default12s)),
    ("ghibli.slow", Control::Speed(TransitionSpeed::Cinema60s)),
    ("ghibli.cycle", Control::Auto),
    ("ghibli.noon", Control::Time(TimeOfDay::Noon)),
    ("ghibli.golden", Control::Time(TimeOfDay::GoldenHour)),
    ("ghibli.blue_hour", Control::Time(TimeOfDay::BlueHour)),
    ("ghibli.moonlight", Control::Time(TimeOfDay::Moonlight)),
    (
        "ghibli.panorama",
        Control::Shot(CameraShotKind::HeroPanorama),
    ),
    ("ghibli.creek", Control::Shot(CameraShotKind::CreekWalk)),
    (
        "ghibli.closeup",
        Control::Shot(CameraShotKind::IntimateCloseup),
    ),
    (
        "ghibli.witness",
        Control::Shot(CameraShotKind::SeasonWitness),
    ),
    ("ghibli.orbit", Control::Shot(CameraShotKind::FreeOrbit)),
    ("ghibli.painterly", Control::Painterly),
    ("ghibli.ink", Control::Ink),
];

#[derive(Clone, Copy)]
enum Control {
    Season(SeasonId),
    Speed(TransitionSpeed),
    Time(TimeOfDay),
    Shot(CameraShotKind),
    Painterly,
    Ink,
    Auto,
    Nudge(f32),
    NextTime,
    Pause,
}

impl Control {
    fn apply(self, ctrl: &mut SeasonController) {
        match self {
            Self::Season(season) => ctrl.set_target_season(season.season_t()),
            Self::Speed(speed) => ctrl.speed = speed,
            Self::Time(time) => ctrl.time_of_day = time,
            Self::Shot(shot) => ctrl.active_shot = shot,
            Self::Painterly => ctrl.painterly_enabled = !ctrl.painterly_enabled,
            Self::Ink => ctrl.ink_enabled = !ctrl.ink_enabled,
            Self::Auto => ctrl.auto_cycle = !ctrl.auto_cycle,
            Self::Nudge(delta) => ctrl.set_target_season(ctrl.target_season_t + delta),
            Self::NextTime => {
                ctrl.time_of_day =
                    TimeOfDay::ALL[(ctrl.time_of_day as usize + 1) % TimeOfDay::ALL.len()]
            }
            Self::Pause => ctrl.paused = !ctrl.paused,
        }
    }
}

#[derive(Default, Resource, UiBindable)]
pub(crate) struct GhibliHudModel {
    season_t: f32,
    season: String,
    time: String,
    shot: String,
    weather: String,
    cycle_label: String,
    painterly_label: String,
    ink_label: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HudReadoutSnapshot {
    season_t_bits: u32,
    season: SeasonId,
    time: TimeOfDay,
    shot: CameraShotKind,
    // Only refresh when a displayed digit changes.
    resolution: Option<(u32, Option<u32>)>,
    season_hundredths: u32,
    snow_percent: u32,
    frost_percent: u32,
    wind_tenths: u32,
    auto_cycle: bool,
    painterly_enabled: bool,
    ink_enabled: bool,
}

#[derive(Resource)]
pub(crate) struct HudState {
    id: UiId,
    baseline: Option<SeasonController>,
    snapshot: HudReadoutSnapshot,
    scratch: String,
}

pub fn install_hud(app: &mut App) -> DemoResult<()> {
    let document = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "GhibliHud",
        FretHostBindings {
            externs: GhibliHudModel::FIELDS
                .iter()
                .map(|field| format!("ghibli.{field}"))
                .collect(),
            actions: ACTIONS.iter().map(|(name, _)| (*name).into()).collect(),
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(document);
    let id = overlay.id();
    app.world_mut()?.spawn(overlay);
    let mut model = GhibliHudModel::default();
    let mut scratch = String::with_capacity(64);
    let snapshot = {
        let ctrl = app.world().resource::<SeasonController>();
        let wind_speed = app
            .world()
            .get_resource::<ShowcaseRevisions>()
            .map_or_else(|| ctrl.climate().wind.speed, |rev| rev.climate.wind.speed);
        let snapshot = snapshot_readout(
            ctrl,
            model.season_t,
            false,
            wind_speed,
            app.world().get_resource::<DynamicResolutionController>(),
        );
        apply_readout(&mut model, None, snapshot, ctrl, wind_speed, &mut scratch);
        snapshot
    };
    app.insert_resource(model)?
        .insert_resource(HudState {
            id,
            baseline: None,
            snapshot,
            scratch,
        })?
        .insert_resource(DebugHudConfig {
            metrics: Some(DebugHudShortcut {
                key: KeyCode::F3,
                modifiers: DebugHudModifiers {
                    shift: true,
                    ..Default::default()
                },
            }),
            ..Default::default()
        })?
        .bind_ui_resource_with_mode::<GhibliHudModel>(id, "ghibli", UiLivePreviewMode::Live)?
        .add_systems(
            CoreStage::First,
            route_autumn_shortcut
                .after(InputSet::ProjectInput)
                .before(InputSet::CaptureInput),
        )?;
    Ok(())
}

fn route_autumn_shortcut(
    mut frame: ResMut<InputFrame>,
    keys: Res<ButtonInput<KeyCode>>,
    mut ctrl: ResMut<SeasonController>,
    hud: Res<HudState>,
) {
    // Reconstruct Shift state in exact edge order across this frame so fast Shift+F3 chords
    // never misroute to Autumn even if Shift is released later in the same frame.
    let mut left_shift = keys.pressed(KeyCode::ShiftLeft);
    let mut right_shift = keys.pressed(KeyCode::ShiftRight);
    for edge in frame.edges().iter().rev() {
        if let InputEdgeKind::Key { key, phase } = edge.kind {
            match (key, phase) {
                (KeyCode::ShiftLeft, ButtonTransitionPhase::Pressed) => left_shift = false,
                (KeyCode::ShiftLeft, ButtonTransitionPhase::Released) => left_shift = true,
                (KeyCode::ShiftRight, ButtonTransitionPhase::Pressed) => right_shift = false,
                (KeyCode::ShiftRight, ButtonTransitionPhase::Released) => right_shift = true,
                _ => {}
            }
        }
    }
    for index in 0..frame.edges().len() {
        let key_edge = match frame.edges()[index].kind {
            InputEdgeKind::Key { key, phase } => Some((key, phase)),
            _ => None,
        };
        match key_edge {
            Some((KeyCode::ShiftLeft, phase)) => {
                left_shift = phase == ButtonTransitionPhase::Pressed
            }
            Some((KeyCode::ShiftRight, phase)) => {
                right_shift = phase == ButtonTransitionPhase::Pressed
            }
            Some((KeyCode::F3, ButtonTransitionPhase::Pressed))
                if !left_shift && !right_shift && frame.consume(index) =>
            {
                apply_control(
                    Control::Season(SeasonId::Autumn),
                    &mut ctrl,
                    hud.baseline.is_some(),
                );
            }
            _ => {}
        }
    }
}

pub(crate) fn apply_controls(
    mut ctrl: ResMut<SeasonController>,
    mut hud: ResMut<HudState>,
    model: Res<GhibliHudModel>,
    mut actions: MessageReader<UiActionEvent>,
    mut edits: MessageReader<UiTransactionOutcome>,
    keys: Res<ButtonInput<KeyCode>>,
) {
    let id = hud.id;
    for edit in edits.read().filter(|edit| edit.ui == id) {
        match (edit.phase, &edit.outcome) {
            (UiEditPhase::Preview, Ok(true)) => {
                hud.baseline.get_or_insert_with(|| ctrl.clone());
                scrub(&mut ctrl, model.season_t);
            }
            (UiEditPhase::Commit, Ok(_)) => {
                if edit.outcome == Ok(true) || hud.baseline.is_some() {
                    scrub(&mut ctrl, model.season_t);
                }
                hud.baseline = None;
            }
            (UiEditPhase::Cancel | UiEditPhase::Commit, _) => {
                if let Some(baseline) = hud.baseline.take() {
                    ctrl.season_t = baseline.season_t;
                    ctrl.target_season_t = baseline.target_season_t;
                    ctrl.auto_cycle = baseline.auto_cycle;
                    ctrl.velocity = baseline.velocity;
                    ctrl.snow_state = baseline.snow_state;
                    ctrl.wetness_state = baseline.wetness_state;
                    ctrl.litter_state = baseline.litter_state;
                    ctrl.frost_state = baseline.frost_state;
                }
            }
            (UiEditPhase::Preview, _) => {}
        }
    }
    for event in actions.read().filter(|event| event.ui == id) {
        if let Some((_, control)) = ACTIONS
            .iter()
            .find(|(name, _)| event.name.as_deref() == Some(name))
        {
            apply_control(*control, &mut ctrl, hud.baseline.is_some());
        }
    }
    for (index, key) in [
        KeyCode::Digit1,
        KeyCode::Digit2,
        KeyCode::Digit3,
        KeyCode::Digit4,
        KeyCode::Digit5,
    ]
    .into_iter()
    .enumerate()
    {
        if keys.just_pressed(key) {
            Control::Shot(CameraShotKind::from_index(index)).apply(&mut ctrl);
        }
    }
    if keys.just_pressed(KeyCode::KeyP)
        && (keys.pressed(KeyCode::ShiftLeft) || keys.pressed(KeyCode::ShiftRight))
    {
        Control::Painterly.apply(&mut ctrl);
    }
    let shortcuts = [
        (KeyCode::F1, Control::Season(SeasonId::Spring)),
        (KeyCode::F2, Control::Season(SeasonId::Summer)),
        (KeyCode::F4, Control::Season(SeasonId::Winter)),
        (KeyCode::KeyQ, Control::Nudge(-0.1)),
        (KeyCode::KeyE, Control::Nudge(0.1)),
        (KeyCode::KeyT, Control::NextTime),
        (KeyCode::KeyI, Control::Ink),
        (KeyCode::KeyC, Control::Auto),
        (KeyCode::Space, Control::Pause),
    ];
    for (key, control) in shortcuts {
        if keys.just_pressed(key) {
            apply_control(control, &mut ctrl, hud.baseline.is_some());
        }
    }
}

fn apply_control(control: Control, ctrl: &mut SeasonController, scrubbing: bool) {
    if !scrubbing
        || !matches!(
            control,
            Control::Season(_) | Control::Nudge(_) | Control::Auto
        )
    {
        control.apply(ctrl);
    }
}

fn scrub(ctrl: &mut SeasonController, season_t: f32) {
    ctrl.auto_cycle = false;
    ctrl.snap_to(season_t, ctrl.time_of_day);
}

pub(crate) fn refresh_readout(
    ctrl: Res<SeasonController>,
    resolution: Option<Res<DynamicResolutionController>>,
    revisions: Option<Res<ShowcaseRevisions>>,
    mut hud: ResMut<HudState>,
    mut model: ResMut<GhibliHudModel>,
) {
    let scrubbing = hud.baseline.is_some();
    let wind_speed = revisions
        .as_deref()
        .map_or_else(|| ctrl.climate().wind.speed, |rev| rev.climate.wind.speed);
    let next = snapshot_readout(
        &ctrl,
        model.season_t,
        scrubbing,
        wind_speed,
        resolution.as_deref(),
    );
    if hud.snapshot == next {
        return;
    }
    let prev = hud.snapshot;
    let hud = &mut *hud;
    hud.snapshot = next;
    apply_readout(
        &mut model,
        Some(prev),
        next,
        &ctrl,
        wind_speed,
        &mut hud.scratch,
    );
}

fn snapshot_readout(
    ctrl: &SeasonController,
    current_season_t: f32,
    scrubbing: bool,
    wind_speed: f32,
    resolution: Option<&DynamicResolutionController>,
) -> HudReadoutSnapshot {
    let next_season_t = if !scrubbing && current_season_t.rem_euclid(4.0) != ctrl.season_t {
        ctrl.season_t
    } else {
        current_season_t
    };
    let season = SeasonId::ALL[ctrl.season_t.round() as usize % SeasonId::ALL.len()];
    HudReadoutSnapshot {
        season_t_bits: next_season_t.to_bits(),
        season,
        time: ctrl.time_of_day,
        shot: ctrl.active_shot,
        resolution: resolution.map(|c| {
            (
                (c.current_scale() * 1000.0).round() as u32,
                c.ema_frame_time_ms().map(|ms| (ms * 100.0).round() as u32),
            )
        }),
        season_hundredths: (f64::from(next_season_t) * 100.0).round_ties_even() as u32,
        snow_percent: (ctrl.snow_state * 100.0).round_ties_even() as u32,
        frost_percent: (ctrl.frost_state * 100.0).round_ties_even() as u32,
        wind_tenths: (f64::from(wind_speed) * 10.0).round_ties_even() as u32,
        auto_cycle: ctrl.auto_cycle,
        painterly_enabled: ctrl.painterly_enabled,
        ink_enabled: ctrl.ink_enabled,
    }
}

fn replace_str(target: &mut String, next: &str) {
    if target != next {
        target.clear();
        target.push_str(next);
    }
}

fn apply_readout(
    model: &mut GhibliHudModel,
    prev: Option<HudReadoutSnapshot>,
    next: HudReadoutSnapshot,
    ctrl: &SeasonController,
    wind_speed: f32,
    scratch: &mut String,
) {
    let next_season_t = f32::from_bits(next.season_t_bits);
    if model.season_t.to_bits() != next.season_t_bits {
        model.season_t = next_season_t;
    }
    if prev.is_none_or(|old| {
        old.season != next.season || old.season_hundredths != next.season_hundredths
    }) {
        scratch.clear();
        let _ = write!(scratch, "{}  {:.2}", next.season.label(), next_season_t);
        replace_str(&mut model.season, scratch);
    }
    if prev.is_none_or(|old| old.time != next.time) {
        replace_str(&mut model.time, next.time.label());
    }
    if prev.is_none_or(|old| old.shot != next.shot || old.resolution != next.resolution) {
        scratch.clear();
        scratch.push_str(next.shot.label());
        if let Some((scale, ema)) = next.resolution {
            let _ = write!(
                scratch,
                "\ndyn_res_scale={:.3}   ema_gpu_ms=",
                scale as f32 / 1000.0
            );
            if let Some(ema) = ema {
                let _ = write!(scratch, "{:.2}", ema as f32 / 100.0);
            } else {
                scratch.push_str("pending");
            }
        }
        replace_str(&mut model.shot, scratch);
    }
    if prev.is_none_or(|old| {
        old.snow_percent != next.snow_percent
            || old.frost_percent != next.frost_percent
            || old.wind_tenths != next.wind_tenths
    }) {
        scratch.clear();
        let _ = write!(
            scratch,
            "Snow {:.0}%  /  Frost {:.0}%   ·   Wind {:.1} m/s",
            ctrl.snow_state * 100.0,
            ctrl.frost_state * 100.0,
            wind_speed
        );
        replace_str(&mut model.weather, scratch);
    }
    if prev.is_none_or(|old| old.auto_cycle != next.auto_cycle) {
        replace_str(
            &mut model.cycle_label,
            if next.auto_cycle {
                "Cycle ON"
            } else {
                "Cycle OFF"
            },
        );
    }
    if prev.is_none_or(|old| old.painterly_enabled != next.painterly_enabled) {
        replace_str(
            &mut model.painterly_label,
            if next.painterly_enabled {
                "Painterly ON"
            } else {
                "Painterly OFF"
            },
        );
    }
    if prev.is_none_or(|old| old.ink_enabled != next.ink_enabled) {
        replace_str(
            &mut model.ink_label,
            if next.ink_enabled {
                "Ink ON"
            } else {
                "Ink OFF"
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara::ui::{
        UiPlugin,
        core::{InputEvent, KeyStroke, PointerButton, PointerId, layout::ViewportMetrics},
    };

    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "requires a native GPU and GHIBLI_HUD_CAPTURE"]
    fn capture_hud_for_visual_review() -> DemoResult<()> {
        use nara::{
            render_core::RenderTarget,
            render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, write_rgba8_png},
        };
        let capture_path = std::env::var("GHIBLI_HUD_CAPTURE")?;
        let gpu = OffscreenRunner::request_gpu(None, None)?;
        let extent = Extent2d::new(1280, 720).unwrap();
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen())?;
        let mut builder =
            OffscreenRunner::builder(gpu, app, extent, OffscreenRunnerConfig::default())?;
        let target = RenderTarget::Image(builder.primary_image().image());
        let quality = crate::ShowcaseQuality {
            dyn_res: std::env::var_os("GHIBLI_HUD_DYN_RES").is_some(),
            ..Default::default()
        };
        crate::setup_world(
            builder.app_mut(),
            target,
            Extent2d::new(640, 360).unwrap(),
            SeasonController::default(),
            quality,
            false,
        )?;
        install_hud(builder.app_mut())?;
        if quality.dyn_res {
            builder
                .app_mut()
                .add_systems(
                    Update,
                    crate::adapt_reflection.before(crate::tick_showcase_world),
                )?
                .add_systems(Update, refresh_readout.after(crate::tick_showcase_world))?;
        }
        let world = builder.app_mut().world_mut()?;
        world.query::<&mut UiOverlay>().single_mut(world)?.target = target;
        let mut runner = builder.start()?;
        let output = runner.step_frames(16, FixedTime::DEFAULT_TIMESTEP)?;
        let pixels = runner.readback_primary(&output)?;
        write_rgba8_png(
            std::path::Path::new(&capture_path),
            extent.width,
            extent.height,
            &pixels,
        )?;
        Ok(runner.finish()?)
    }

    #[test]
    fn f3_selects_autumn_and_shift_f3_toggles_metrics() -> DemoResult<()> {
        use nara::render_core::gpu::RenderDiagnostics;

        let mut app = App::new();
        app.add_plugins((
            nara::asset::AssetPlugin,
            InputPlugin,
            UiPlugin,
            UiDebugHudPlugin,
        ))?;
        app.insert_resource(SeasonController::default())?;
        install_hud(&mut app)?;
        let edge = |key, phase| {
            InputEdge::new(
                InputWindowId::PRIMARY,
                InputSeatId::PRIMARY,
                InputEdgeKind::Key { key, phase },
            )
        };
        let pressed = ButtonTransitionPhase::Pressed;
        let released = ButtonTransitionPhase::Released;
        app.world_mut()?.write_message(edge(KeyCode::F3, pressed));
        app.update_with_delta(Duration::ZERO)?;
        assert_eq!(
            app.world().resource::<SeasonController>().target_season_t,
            SeasonId::Autumn.season_t()
        );
        assert!(!app.world().resource::<RenderDiagnostics>().is_enabled());

        app.world_mut()?
            .resource_mut::<SeasonController>()
            .set_target_season(0.0);
        for input in [
            edge(KeyCode::F3, released),
            edge(KeyCode::ShiftLeft, pressed),
            edge(KeyCode::F3, pressed),
        ] {
            app.world_mut()?.write_message(input);
        }
        app.update_with_delta(Duration::ZERO)?;
        assert_eq!(
            app.world().resource::<SeasonController>().target_season_t,
            0.0
        );
        assert!(app.world().resource::<RenderDiagnostics>().is_enabled());
        Ok(())
    }

    fn dispatch(app: &mut App, id: UiId, input: InputEvent) -> DemoResult<()> {
        let world = app.world_mut()?;
        let actions = {
            let mut ui = world.non_send_mut::<Ui>();
            let mut document = ui.document_mut(id).unwrap();
            document.prepare(ViewportMetrics::new([1280.0, 720.0]), 1.0, 0.0)?;
            document.dispatch(input);
            document
                .publish_actions()?
                .into_actions()
                .collect::<Vec<_>>()
        };
        for action in actions {
            world.write_message(UiActionEvent {
                ui: id,
                name: None,
                action,
            });
        }
        Ok(())
    }

    #[test]
    fn season_slider_previews_rolls_back_and_commits() -> DemoResult<()> {
        let mut app = App::new();
        app.add_plugins((nara::asset::AssetPlugin, nara::input::InputPlugin, UiPlugin))?;
        let mut baseline = SeasonController::at(0.5, TimeOfDay::Noon);
        baseline.set_target_season(1.0);
        baseline.auto_cycle = true;
        app.insert_resource(baseline.clone())?;
        install_hud(&mut app)?;
        app.add_systems(Update, (apply_controls, refresh_readout).chain())?;
        app.update_with_delta(Duration::ZERO)?;
        let id = app.world().resource::<HudState>().id;
        let point = {
            let mut ui = app.world_mut()?.non_send_mut::<Ui>();
            let mut document = ui.document_mut(id).unwrap();
            document.prepare(ViewportMetrics::new([1280.0, 720.0]), 1.0, 0.0)?;
            let tree = document.tree();
            let thumb = tree.find_by_key(document.root(), "season-thumb").unwrap();
            let bounds = tree.bounds(thumb).unwrap();
            [
                bounds.x + bounds.width * 0.5,
                bounds.y + bounds.height * 0.5,
            ]
        };
        let to = [point[0] + 150.0, point[1]];
        for cancel in [true, false] {
            dispatch(
                &mut app,
                id,
                InputEvent::PointerDown {
                    id: PointerId::Mouse,
                    point,
                    button: PointerButton::Primary,
                },
            )?;
            dispatch(
                &mut app,
                id,
                InputEvent::PointerMove {
                    id: PointerId::Mouse,
                    point: to,
                    delta: [150.0, 0.0],
                },
            )?;
            app.update_with_delta(Duration::ZERO)?;
            let preview = app.world().resource::<SeasonController>().season_t;
            assert!(preview > baseline.season_t + 0.5, "preview was {preview}");

            let finish = if cancel {
                InputEvent::KeyDown {
                    stroke: KeyStroke::logical(nara::ui::core::KeyCode::Escape, Default::default()),
                    repeat: false,
                }
            } else {
                InputEvent::PointerUp {
                    id: PointerId::Mouse,
                    point: to,
                    button: PointerButton::Primary,
                }
            };
            dispatch(&mut app, id, finish)?;
            app.update_with_delta(Duration::ZERO)?;
            let ctrl = app.world().resource::<SeasonController>();
            assert_eq!(
                ctrl.season_t,
                if cancel { baseline.season_t } else { preview }
            );
            assert_eq!(
                ctrl.target_season_t,
                if cancel {
                    baseline.target_season_t
                } else {
                    preview
                }
            );
            assert_eq!(ctrl.auto_cycle, cancel);
        }
        Ok(())
    }
}
