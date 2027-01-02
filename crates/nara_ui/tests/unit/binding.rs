use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use fret_core::{
    ActionId, ChangeReason, ChangeSource, EditMode, EditPhase, InputEvent, KeyCode, KeyStroke,
    PathId, PointerButton, PointerId, SeatId, SurfaceOrigin, UiAction, UiTree,
    layout::{Length, ViewportMetrics},
    value::VectorChannel,
};
use fret_data::{DataStore, PathOrigin, UiValueCodec, ValueKey, parse_blueprint};
use nara_app::{App, CoreStage, FrameIntent, FrameIntentSet};
use nara_ecs::{
    Component, Disabled, IntoScheduleConfigs, Res, ResMut, Resource, World,
    bevy_ecs::message::{MessageCursor, MessageReader, Messages},
};
use nara_input::{InputPlugin, InputSet};
use nara_render_core::RenderTarget;

use crate::{Ui, UiActionEvent, UiDocument, UiId, UiSurfaceMode};

use super::*;
use super::{dispatch::apply, ecs::Bindings};

#[test]
fn derived_bindings_flatten_nested_generic_fields_and_validate_edits() {
    #[derive(UiBindable)]
    struct Panel<T> {
        #[ui(rename = "sound")]
        audio: T,
        #[ui(skip)]
        cached: std::time::Instant,
        enabled: bool,
    }

    #[derive(UiBindable)]
    struct Audio {
        volume: u16,
        title: String,
    }

    let cached = std::time::Instant::now();
    let mut panel = Panel {
        audio: Audio {
            volume: 10,
            title: "Before".into(),
        },
        cached,
        enabled: true,
    };
    assert_eq!(
        Panel::<Audio>::ui_fields(),
        ["sound.volume", "sound.title", "enabled"]
    );
    assert_eq!(panel.ui_field("sound.volume"), Some(UiValue::I64(10)));
    assert_eq!(panel.ui_field("enabled"), Some(UiValue::Bool(true)));
    assert_eq!(panel.ui_field("audio.volume"), None);
    assert_eq!(panel.ui_field("cached"), None);
    assert!(!panel.set_ui_field("sound.volume", &UiValue::I64(-1)));
    assert!(panel.set_ui_field("sound.volume", &UiValue::I64(10)));
    assert!(panel.set_ui_field("sound.volume", &UiValue::I64(20)));
    assert!(panel.set_ui_field("sound.title", &UiValue::Str("After".into())));
    assert!(!panel.set_ui_field("enabled.child", &UiValue::Bool(false)));
    assert_eq!(panel.audio.volume, 20);
    assert_eq!(panel.audio.title, "After");
    assert_eq!(panel.cached, cached);
}

#[derive(Default, Resource)]
struct Settings {
    volume: i32,
    preview: i32,
    projections: AtomicUsize,
}

impl UiBindable for Settings {
    const FIELDS: &'static [&'static str] = &["audio.volume", "preview"];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        match field {
            "audio.volume" => {
                self.projections.fetch_add(1, Ordering::Relaxed);
                self.volume.encode()
            }
            "preview" => self.preview.encode(),
            _ => None,
        }
    }

    fn set_ui_field(&mut self, field: &str, value: &UiValue) -> bool {
        let Some(value) = i32::decode(value) else {
            return false;
        };
        let target = match field {
            "audio.volume" => &mut self.volume,
            "preview" => &mut self.preview,
            _ => return false,
        };
        let value = value.clamp(0, 10);
        *target = value;
        true
    }
}

#[derive(Component)]
struct Dial(bool);

impl UiBindable for Dial {
    const FIELDS: &'static [&'static str] = &["enabled"];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        (field == "enabled").then_some(UiValue::Bool(self.0))
    }

    fn set_ui_field(&mut self, field: &str, value: &UiValue) -> bool {
        let Some(enabled) = bool::decode(value).filter(|_| field == "enabled") else {
            return false;
        };
        self.0 = enabled;
        true
    }
}

fn mount(app: &mut App) -> UiId {
    mount_source(app, "@fret(1)\nexport component Hud() { frame }")
}

fn mount_source(app: &mut App, source: &str) -> UiId {
    let world = app.world_mut().unwrap();
    if world.get_non_send::<Ui>().is_none() {
        world.insert_non_send(Ui::default());
    }
    let blueprint = parse_blueprint(source).unwrap();
    let document = UiDocument::new(blueprint, "Hud").unwrap();
    world.non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    )
}

fn dispatch_control(app: &mut App, ui: UiId, input: InputEvent) -> Vec<EditPhase> {
    let world = app.world_mut().unwrap();
    let (actions, generation) = {
        let mut host = world.non_send_mut::<Ui>();
        let generation = host.binding_generation(ui);
        let mut document = host.document_mut(ui).unwrap();
        document
            .prepare(ViewportMetrics::new([300.0, 160.0]), 1.0, 0.0)
            .unwrap();
        document.dispatch(input);
        (
            document
                .publish_actions()
                .unwrap()
                .into_actions()
                .collect::<Vec<_>>(),
            generation,
        )
    };
    actions
        .into_iter()
        .filter_map(|action| {
            let UiAction::SetPath { phase, .. } = &action else {
                return None;
            };
            let phase = *phase;
            let message = world
                .write_message(UiActionEvent {
                    ui,
                    action,
                    name: None,
                })
                .unwrap();
            world
                .resource_mut::<CommitOrigins>()
                .record(message, generation);
            Some(phase)
        })
        .collect()
}

fn value(app: &App, ui: UiId, name: &str) -> Option<UiValue> {
    let document = app.world().non_send::<Ui>().document(ui).unwrap();
    document
        .data()
        .get(document.data().find_path(name)?)
        .cloned()
}

fn declare_path(app: &mut App, ui: UiId, name: &str, origin: PathOrigin) {
    let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
    let mut document = host.document_mut(ui).unwrap();
    let data = document.data_mut();
    let path = data.path_with_origin(name, origin);
    assert!(data.set(path, UiValue::I64(2)));
}

fn edit_event(app: &App, ui: UiId, name: &str, phase: EditPhase, value: UiValue) -> UiActionEvent {
    let document = app.world().non_send::<Ui>().document(ui).unwrap();
    UiActionEvent {
        ui,
        name: Some(name.into()),
        action: edit_action(
            document.tree().surface_origin(document.root()),
            document.data().find_path(name).unwrap(),
            phase,
            EditMode::Absolute(value),
        ),
    }
}

fn edit_action(surface: SurfaceOrigin, path: PathId, phase: EditPhase, mode: EditMode) -> UiAction {
    UiAction::SetPath {
        source: surface.root(),
        path,
        mode,
        phase,
        source_kind: ChangeSource::Keyboard,
        reason: ChangeReason::Programmatic,
        seat: SeatId::PRIMARY,
        surface,
        tx: TransactionId::allocate(),
        channel: None,
    }
}

#[derive(Resource)]
struct Scrubber {
    season: i64,
    day: i64,
    writes: Vec<(&'static str, i64)>,
}

impl UiBindable for Scrubber {
    const FIELDS: &'static [&'static str] = &["season", "day"];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        match field {
            "season" => self.season.encode(),
            "day" => self.day.encode(),
            _ => None,
        }
    }

    fn set_ui_field(&mut self, field: &str, value: &UiValue) -> bool {
        let (name, field) = match field {
            "season" => ("season", &mut self.season),
            "day" => ("day", &mut self.day),
            _ => return false,
        };
        let Some(value) = i64::decode(value) else {
            return false;
        };
        if *field != value {
            self.writes.push((name, value));
            *field = value;
        }
        true
    }
}

fn send_edit(
    app: &mut App,
    ui: UiId,
    path: &str,
    tx: TransactionId,
    phase: EditPhase,
    mode: EditMode,
) {
    let mut event = edit_event(app, ui, path, phase, UiValue::Null);
    if let UiAction::SetPath {
        tx: id, mode: edit, ..
    } = &mut event.action
    {
        *id = tx;
        *edit = mode;
    }
    app.world_mut().unwrap().write_message(event);
}

#[test]
fn live_bindings_coalesce_across_frame_schedules_and_settle_interleaved_fields() {
    let mut app = App::new();
    let ui = mount(&mut app);
    for path in ["season", "day"] {
        declare_path(&mut app, ui, path, PathOrigin::Host);
    }
    app.insert_resource(Scrubber {
        season: 11,
        day: 40,
        writes: Vec::new(),
    })
    .unwrap()
    .bind_ui_resource_with_mode::<Scrubber>(ui, "", UiLivePreviewMode::Live)
    .unwrap();
    let mut receipts = MessageCursor::<UiTransactionOutcome>::default();
    let (season, day) = (TransactionId::allocate(), TransactionId::allocate());
    let send = |app: &mut App, field, tx, phase, value| {
        send_edit(
            app,
            ui,
            field,
            tx,
            phase,
            EditMode::Absolute(UiValue::I64(value)),
        )
    };
    send(&mut app, "season", season, EditPhase::Begin, 0);
    send(&mut app, "day", day, EditPhase::Begin, 0);
    for value in 1..=4 {
        send(&mut app, "season", season, EditPhase::Live, value);
    }
    let mut later = edit_event(&app, ui, "season", EditPhase::Live, UiValue::I64(5));
    if let UiAction::SetPath { tx, .. } = &mut later.action {
        *tx = season;
    }
    app.add_systems(
        CoreStage::PreUpdate,
        move |mut commands: nara_ecs::Commands, mut sent: nara_ecs::Local<bool>| {
            if !std::mem::replace(&mut *sent, true) {
                let event = later.clone();
                commands.queue(move |world: &mut World| {
                    world.write_message(event);
                });
            }
        },
    )
    .unwrap();
    send(&mut app, "day", day, EditPhase::Live, 41);
    app.update_with_delta(Duration::ZERO).unwrap();
    let model = app.world().resource::<Scrubber>();
    assert_eq!(model.writes, [("day", 41), ("season", 5)]);
    let result = receipts
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .collect::<Vec<_>>();
    assert_eq!(result.len(), 2);
    assert!(
        result
            .iter()
            .all(|result| result.phase == UiEditPhase::Preview && result.outcome == Ok(true))
    );

    send_edit(
        &mut app,
        ui,
        "season",
        season,
        EditPhase::Live,
        EditMode::RelativeDelta(6.0),
    );
    send(&mut app, "day", day, EditPhase::Live, 45);
    app.update_with_delta(Duration::ZERO).unwrap();
    let model = app.world().resource::<Scrubber>();
    assert_eq!((model.season, model.day), (17, 45));
    receipts
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .for_each(drop);

    send(&mut app, "season", season, EditPhase::Live, 98);
    send(&mut app, "season", season, EditPhase::Cancel, 99);
    send(&mut app, "day", day, EditPhase::Live, 38);
    send(&mut app, "day", day, EditPhase::Commit, 47);
    app.update_with_delta(Duration::ZERO).unwrap();
    let model = app.world().resource::<Scrubber>();
    assert_eq!(&model.writes[4..], &[("season", 11), ("day", 47)]);
    assert_eq!(value(&app, ui, "season"), Some(UiValue::I64(11)));
    let result = receipts
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|result| (result.transaction, result.phase, result.outcome.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        result,
        [
            (season, UiEditPhase::Cancel, Ok(true)),
            (day, UiEditPhase::Commit, Ok(true))
        ]
    );

    let next = TransactionId::allocate();
    send(&mut app, "day", day, EditPhase::Cancel, 0);
    send(&mut app, "day", next, EditPhase::Begin, 0);
    send(&mut app, "day", next, EditPhase::Live, 50);
    app.update_with_delta(Duration::ZERO).unwrap();
    send(&mut app, "day", next, EditPhase::Cancel, 0);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Scrubber>().day, 47);
}

#[test]
fn live_retirement_rejects_late_commits_and_keeps_older_active_gestures() {
    let mut app = App::new();
    let ui = mount(&mut app);
    for path in ["season", "day"] {
        declare_path(&mut app, ui, path, PathOrigin::Host);
    }
    app.insert_resource(Scrubber {
        season: 11,
        day: 40,
        writes: Vec::new(),
    })
    .unwrap()
    .bind_ui_resource_with_mode::<Scrubber>(ui, "", UiLivePreviewMode::Live)
    .unwrap();
    let send = |app: &mut App, field, tx, phase, value| {
        send_edit(
            app,
            ui,
            field,
            tx,
            phase,
            EditMode::Absolute(UiValue::I64(value)),
        )
    };
    let gesture = TransactionId::allocate();
    send(&mut app, "season", gesture, EditPhase::Begin, 11);
    send(&mut app, "season", gesture, EditPhase::Live, 12);
    // One gesture can also publish a commit for a different field.
    send(&mut app, "day", gesture, EditPhase::Commit, 41);
    app.update_with_delta(Duration::ZERO).unwrap();
    for value in 100..400 {
        send(
            &mut app,
            "day",
            TransactionId::allocate(),
            EditPhase::Commit,
            value,
        );
    }
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    let mut outcomes = world
        .resource::<Messages<UiTransactionOutcome>>()
        .get_cursor_current();
    let mut results = world
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    send(&mut app, "day", gesture, EditPhase::Commit, 0);
    send(&mut app, "season", gesture, EditPhase::Commit, 13);
    send(&mut app, "season", gesture, EditPhase::Commit, 0);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let model = world.resource::<Scrubber>();
    assert_eq!((model.season, model.day), (13, 399));
    let terminals = outcomes
        .read(world.resource::<Messages<UiTransactionOutcome>>())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].transaction, gesture);
    assert_eq!(terminals[0].path_name.as_deref(), Some("season"));
    assert_eq!(terminals[0].outcome, Ok(true));
    assert_eq!(
        results
            .read(world.resource::<Messages<UiBindingResult>>())
            .map(|result| result.outcome.clone())
            .collect::<Vec<_>>(),
        [
            Err(UiCommitError::MissingSource),
            Ok(true),
            Err(UiCommitError::MissingSource)
        ]
    );
}

#[test]
fn plugin_shutdown_rolls_back_previews_before_close_participants_read_the_world() {
    use nara_app::{
        RuntimeCloseContext, RuntimeCloseParticipant, RuntimeCloseParticipantError,
        RuntimeCloseParticipantId, RuntimeCloseProgress,
    };

    struct Persist;

    impl RuntimeCloseParticipant for Persist {
        fn begin_close(
            &mut self,
            context: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            let model = context.world().resource::<Scrubber>();
            assert_eq!((model.season, model.day), (11, 41));
            Ok(RuntimeCloseProgress::Complete)
        }

        fn poll_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            unreachable!("persistence completed during begin_close")
        }
    }

    let mut app = App::new();
    app.add_plugins((nara_asset::AssetPlugin, InputPlugin, crate::UiPlugin))
        .unwrap();
    app.register_close_participant(RuntimeCloseParticipantId::new("test.ui-persist"), Persist)
        .unwrap();
    let ui = mount(&mut app);
    for path in ["season", "day"] {
        declare_path(&mut app, ui, path, PathOrigin::Host);
    }
    app.insert_resource(Scrubber {
        season: 11,
        day: 40,
        writes: Vec::new(),
    })
    .unwrap()
    .bind_ui_resource_with_mode::<Scrubber>(ui, "", UiLivePreviewMode::Live)
    .unwrap();
    let tx = TransactionId::allocate();
    send_edit(
        &mut app,
        ui,
        "season",
        tx,
        EditPhase::Begin,
        EditMode::Absolute(UiValue::I64(11)),
    );
    send_edit(
        &mut app,
        ui,
        "season",
        tx,
        EditPhase::Live,
        EditMode::Absolute(UiValue::I64(12)),
    );
    send_edit(
        &mut app,
        ui,
        "day",
        TransactionId::allocate(),
        EditPhase::Commit,
        EditMode::Absolute(UiValue::I64(41)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Scrubber>().season, 12);
    assert!(app.finish().unwrap().is_empty());
}

#[test]
fn live_component_cancel_uses_the_original_component_after_rebind() {
    let mut app = App::new();
    let ui = mount(&mut app);
    declare_path(&mut app, ui, "enabled", PathOrigin::Host);
    let entity = app.world_mut().unwrap().spawn(Dial(false)).id();
    let replacement = app.world_mut().unwrap().spawn(Dial(true)).id();
    app.bind_ui_component_with_mode::<Dial>(ui, entity, "", UiLivePreviewMode::Live)
        .unwrap();
    let tx = TransactionId::allocate();
    let send = |app: &mut App, phase| {
        send_edit(
            app,
            ui,
            "enabled",
            tx,
            phase,
            EditMode::Absolute(UiValue::Bool(true)),
        )
    };
    send(&mut app, EditPhase::Begin);
    send(&mut app, EditPhase::Live);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Dial>(entity).unwrap().0);
    let mut outcomes = app
        .world()
        .resource::<Messages<UiTransactionOutcome>>()
        .get_cursor_current();
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .set_bound_entity(ui, Some(replacement));
    send(&mut app, EditPhase::Cancel);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(entity).unwrap().0);
    assert!(app.world().get::<Dial>(replacement).unwrap().0);
    let terminal = outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|result| (result.transaction, result.phase, result.outcome.clone()))
        .collect::<Vec<_>>();
    assert_eq!(terminal, [(tx, UiEditPhase::Cancel, Ok(true))]);
}

#[test]
fn stale_live_begin_retires_transaction_across_a_rebind() {
    let mut app = App::new();
    let ui = mount(&mut app);
    declare_path(&mut app, ui, "enabled", PathOrigin::Host);
    let world = app.world_mut().unwrap();
    let original = world.spawn(Dial(false)).id();
    let replacement = world.spawn(Dial(false)).id();
    app.bind_ui_component_with_mode::<Dial>(ui, original, "", UiLivePreviewMode::Live)
        .unwrap();
    let tx = TransactionId::allocate();
    let mut begin = edit_event(&app, ui, "enabled", EditPhase::Begin, UiValue::Bool(true));
    if let UiAction::SetPath { tx: id, .. } = &mut begin.action {
        *id = tx;
    }
    let world = app.world_mut().unwrap();
    let generation = world.non_send::<Ui>().binding_generation(ui);
    let message = world.write_message(begin).unwrap();
    world
        .resource_mut::<CommitOrigins>()
        .record(message, generation);
    assert!(
        world
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, Some(replacement))
    );
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut results = app
        .world()
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    let commit = |app: &mut App, tx| {
        send_edit(
            app,
            ui,
            "enabled",
            tx,
            EditPhase::Commit,
            EditMode::Absolute(UiValue::Bool(true)),
        )
    };
    commit(&mut app, tx);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(original).unwrap().0);
    assert!(!app.world().get::<Dial>(replacement).unwrap().0);
    assert_eq!(
        results
            .read(app.world().resource::<Messages<UiBindingResult>>())
            .next()
            .unwrap()
            .outcome,
        Err(UiCommitError::MissingSource)
    );

    commit(&mut app, TransactionId::allocate());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Dial>(replacement).unwrap().0);
}

#[test]
fn live_commit_rolls_back_rejected_conversion_and_accepts_unchanged_preview() {
    #[derive(Resource, UiBindable)]
    struct Knob {
        level: u8,
    }

    for (commit, expected, outcome) in [
        (300, 10, Err(UiCommitError::FieldWriteRejected)),
        (20, 20, Ok(false)),
    ] {
        let mut app = App::new();
        let ui = mount(&mut app);
        declare_path(&mut app, ui, "level", PathOrigin::Host);
        app.insert_resource(Knob { level: 10 })
            .unwrap()
            .bind_ui_resource_with_mode::<Knob>(ui, "", UiLivePreviewMode::Live)
            .unwrap();
        let tx = TransactionId::allocate();
        let send = |app: &mut App, phase, level| {
            send_edit(
                app,
                ui,
                "level",
                tx,
                phase,
                EditMode::Absolute(UiValue::I64(level)),
            )
        };
        send(&mut app, EditPhase::Begin, 10);
        send(&mut app, EditPhase::Live, 20);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<Knob>().level, 20);

        let mut transactions = app
            .world()
            .resource::<Messages<UiTransactionOutcome>>()
            .get_cursor_current();
        let mut results = app
            .world()
            .resource::<Messages<UiBindingResult>>()
            .get_cursor_current();
        send(&mut app, EditPhase::Commit, commit);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<Knob>().level, expected);
        assert_eq!(
            value(&app, ui, "level"),
            Some(UiValue::I64(i64::from(expected)))
        );
        let terminal = transactions
            .read(app.world().resource::<Messages<UiTransactionOutcome>>())
            .map(|result| (result.transaction, result.phase, result.outcome.clone()))
            .collect::<Vec<_>>();
        assert_eq!(terminal, [(tx, UiEditPhase::Commit, outcome.clone())]);
        assert_eq!(
            results
                .read(app.world().resource::<Messages<UiBindingResult>>())
                .next()
                .unwrap()
                .outcome,
            outcome
        );
    }
}

#[test]
fn live_cancel_restores_component_while_entity_is_disabled() {
    let mut app = App::new();
    let ui = mount_scalar_slider(&mut app);
    let entity = app.world_mut().unwrap().spawn(ScalarSlider(0.25)).id();
    app.bind_ui_component_with_mode::<ScalarSlider>(ui, entity, "", UiLivePreviewMode::Live)
        .unwrap();
    let tx = TransactionId::allocate();
    let send = |app: &mut App, phase, gain| {
        send_edit(
            app,
            ui,
            "gain",
            tx,
            phase,
            EditMode::Absolute(UiValue::F64(gain)),
        )
    };
    send(&mut app, EditPhase::Begin, 0.25);
    send(&mut app, EditPhase::Live, 0.8);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, 0.8);

    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    send(&mut app, EditPhase::Cancel, 0.8);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, 0.25);
    assert_eq!(value(&app, ui, "gain"), Some(UiValue::F64(0.25)));
}

#[test]
fn unsigned_codecs_preserve_the_full_unsigned_range() {
    let wide = UiValue::U64(u64::MAX);
    assert_eq!(u64::MAX.encode(), Some(wide.clone()));
    assert_eq!(u64::decode(&wide), Some(u64::MAX));
    assert_eq!(usize::decode(&wide), usize::try_from(u64::MAX).ok());
    let native = UiValue::U64(usize::MAX as u64);
    assert_eq!(usize::MAX.encode(), Some(native.clone()));
    assert_eq!(usize::decode(&native), Some(usize::MAX));
    assert_eq!(u64::decode(&UiValue::I64(1)), None);
}

#[test]
fn resource_projection_uses_ecs_changes_and_preserves_local_paths() {
    let mut app = App::new();
    let ui = mount(&mut app);
    declare_path(&mut app, ui, "hud.preview", PathOrigin::Local);
    app.init_resource::<Settings>()
        .unwrap()
        .bind_ui_resource::<Settings>(ui, "hud")
        .unwrap();

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, "hud.audio.volume"), 0_i32.encode());
    assert_eq!(value(&app, ui, "hud.preview"), 2_i32.encode());
    assert_eq!(
        app.world()
            .resource::<Settings>()
            .projections
            .load(Ordering::Relaxed),
        1
    );

    for (phase, volume) in [
        (EditPhase::Begin, 4_i32),
        (EditPhase::Live, 5),
        (EditPhase::Cancel, 6),
        (EditPhase::Commit, 0),
    ] {
        let event = edit_event(
            &app,
            ui,
            "hud.audio.volume",
            phase,
            UiValue::I64(i64::from(volume)),
        );
        app.world_mut().unwrap().write_message(event).unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Settings>().volume, 0);
    assert_eq!(
        app.world()
            .resource::<Settings>()
            .projections
            .load(Ordering::Relaxed),
        4
    );

    app.world_mut().unwrap().resource_mut::<Settings>().volume = 3;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, "hud.audio.volume"), 3_i32.encode());
    assert_eq!(value(&app, ui, "hud.preview"), 2_i32.encode());
    assert_eq!(
        app.world()
            .resource::<Settings>()
            .projections
            .load(Ordering::Relaxed),
        5
    );
}

#[test]
fn ecs_projects_readonly_externs_and_rejects_ui_edits_to_them() {
    let mut app = App::new();
    let blueprint = parse_blueprint(
        r#"@fret(1)

extern readonly volume: Int = "hud.audio.volume"

export component Hud() {
    text(f"{volume}")
}"#,
    )
    .unwrap();
    let mut host = Ui::default();
    let ui = host.mount(
        UiDocument::new(blueprint, "Hud").unwrap(),
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    app.world_mut().unwrap().insert_non_send(host);
    app.init_resource::<Settings>()
        .unwrap()
        .bind_ui_resource::<Settings>(ui, "hud")
        .unwrap();

    let path = "hud.audio.volume";
    app.world_mut().unwrap().resource_mut::<Settings>().volume = 3;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, path), 3_i32.encode());

    let event = edit_event(&app, ui, path, EditPhase::Commit, UiValue::I64(7));
    app.world_mut().unwrap().write_message(event).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Settings>().volume, 3);
    assert_eq!(value(&app, ui, path), 3_i32.encode());
}

#[test]
fn base_switch_settles_each_ecs_commit_across_frames() {
    let mut app = App::new();
    let ui = mount_source(
        &mut app,
        r#"@fret(1)

extern enabled: Bool

export component Hud() {
    switch(enter_activates: true, value <=> enabled) {
        frame(key: "trigger", w: 50px, h: 28px) @wire(headless::Switch::Trigger) as part trigger
    }
}"#,
    );
    let entity = app.world_mut().unwrap().spawn(Dial(false)).id();
    app.bind_ui_component::<Dial>(ui, entity, "").unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = host.document_mut(ui).unwrap();
        document
            .prepare(ViewportMetrics::new([300.0, 160.0]), 1.0, 0.0)
            .unwrap();
        let trigger = document
            .tree()
            .find_by_key(document.root(), "trigger")
            .unwrap();
        document.set_focus(Some(trigger));
    }
    for expected in [true, false, true] {
        let phases = dispatch_control(
            &mut app,
            ui,
            InputEvent::KeyDown {
                stroke: KeyStroke::logical(KeyCode::Enter, Default::default()),
                repeat: false,
            },
        );
        assert!(phases.contains(&EditPhase::Commit));
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().get::<Dial>(entity).unwrap().0, expected);
        assert_eq!(value(&app, ui, "enabled"), expected.encode());
    }
}

#[test]
fn unbinding_clears_required_and_nullable_readonly_externs() {
    let mut app = App::new();
    let ui = mount_source(
        &mut app,
        r#"@fret(1)

extern readonly required: Bool = "required.enabled"

extern readonly optional: Bool? = "optional.enabled"

export component Hud() {
    frame
}"#,
    );
    let entity = app.world_mut().unwrap().spawn(Dial(true)).id();
    app.bind_ui_component::<Dial>(ui, entity, "required")
        .unwrap();
    app.bind_ui_component::<Dial>(ui, entity, "optional")
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    for path in ["required.enabled", "optional.enabled"] {
        assert_eq!(value(&app, ui, path), true.encode());
    }
    assert!(
        app.world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, None)
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, "required.enabled"), false.encode());
    assert_eq!(value(&app, ui, "optional.enabled"), Some(UiValue::Null));
}

#[derive(Default, Resource)]
struct Observed {
    actions: Vec<(UiId, Option<String>, UiAction)>,
    before_simulation: i32,
}

#[test]
fn exact_step_applies_commits_in_message_order_and_exposes_all_actions() {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let first = mount(&mut app);
    let second = mount(&mut app);
    let volume = "hud.audio.volume";
    let unrelated = "hud.audio.volumeExtra";
    declare_path(&mut app, first, volume, PathOrigin::Host);
    declare_path(&mut app, second, volume, PathOrigin::Host);
    declare_path(&mut app, first, unrelated, PathOrigin::Host);
    declare_path(&mut app, first, "hud.preview", PathOrigin::Local);
    app.init_resource::<Settings>()
        .unwrap()
        .init_resource::<Observed>()
        .unwrap()
        .bind_ui_resource::<Settings>(first, "hud")
        .unwrap()
        .bind_ui_resource::<Settings>(second, "hud")
        .unwrap();

    let surface = {
        let document = app.world().non_send::<Ui>().document(first).unwrap();
        document.tree().surface_origin(document.root())
    };
    let mut actions = vec![
        edit_event(&app, first, volume, EditPhase::Begin, UiValue::I64(1)),
        edit_event(&app, first, volume, EditPhase::Live, UiValue::I64(8)),
        edit_event(&app, second, volume, EditPhase::Commit, UiValue::I64(4)),
        edit_event(&app, first, volume, EditPhase::Commit, UiValue::I64(11)),
        edit_event(&app, first, volume, EditPhase::Cancel, UiValue::I64(6)),
        edit_event(&app, first, volume, EditPhase::Commit, UiValue::Bool(false)),
        edit_event(&app, first, unrelated, EditPhase::Commit, UiValue::I64(6)),
        edit_event(
            &app,
            first,
            "hud.preview",
            EditPhase::Commit,
            UiValue::I64(7),
        ),
        UiActionEvent {
            ui: first,
            name: Some(volume.into()),
            action: UiAction::Trigger {
                source: surface.root(),
                action: ActionId(1),
                payload: None,
                source_kind: ChangeSource::Keyboard,
                seat: SeatId::PRIMARY,
                surface,
                tx: TransactionId::allocate(),
                point: None,
                command_context: None,
            },
        },
    ];
    let expected: Vec<_> = actions
        .iter()
        .map(|event| (event.ui, event.name.clone(), event.action.clone()))
        .collect();

    app.add_systems(
        FrameIntent,
        (
            (move |mut outbox: ResMut<Messages<UiActionEvent>>| {
                for event in actions.drain(..) {
                    outbox.write(event);
                }
            })
            .in_set(InputSet::RouteUi),
            (|mut inbox: MessageReader<UiActionEvent>,
              mut observed: ResMut<Observed>,
              settings: Res<Settings>| {
                observed.actions.extend(
                    inbox
                        .read()
                        .map(|event| (event.ui, event.name.clone(), event.action.clone())),
                );
                observed.before_simulation = settings.volume;
            })
            .in_set(FrameIntentSet::Collect),
        ),
    )
    .unwrap();
    app.add_systems(CoreStage::FixedUpdate, |mut settings: ResMut<Settings>| {
        settings.volume -= 1;
    })
    .unwrap();

    app.step_fixed(Duration::from_millis(16)).unwrap();
    let observed = app.world().resource::<Observed>();
    assert_eq!(observed.before_simulation, 10);
    assert_eq!(observed.actions, expected);
    assert_eq!(app.world().resource::<Settings>().volume, 9);
    assert_eq!(app.world().resource::<Settings>().preview, 0);
    assert_eq!(value(&app, first, volume), 9_i32.encode());
    assert_eq!(value(&app, second, volume), 9_i32.encode());
    assert_eq!(value(&app, first, unrelated), 2_i32.encode());
    assert_eq!(value(&app, first, "hud.preview"), 2_i32.encode());

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Settings>().volume, 9);
    assert_eq!(app.world().resource::<Observed>().actions, expected);
}

#[test]
fn component_binding_targets_one_entity_and_rejects_duplicate_paths() {
    let mut app = App::new();
    let ui = mount(&mut app);
    let world = app.world_mut().unwrap();
    let target = world.spawn(Dial(false)).id();
    let other = world.spawn(Dial(false)).id();
    app.bind_ui_component::<Dial>(ui, target, "").unwrap();
    assert!(app.bind_ui_component::<Dial>(ui, other, "").is_err());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, "enabled"), false.encode());

    let commit = edit_event(&app, ui, "enabled", EditPhase::Commit, UiValue::Bool(true));
    app.world_mut().unwrap().write_message(commit).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Dial>(target).unwrap().0);
    assert!(!app.world().get::<Dial>(other).unwrap().0);
    assert_eq!(value(&app, ui, "enabled"), true.encode());

    let commit = edit_event(&app, ui, "enabled", EditPhase::Commit, UiValue::Bool(true));
    app.world_mut().unwrap().despawn(target);
    app.world_mut().unwrap().write_message(commit).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(other).unwrap().0);
}

#[test]
fn rebinding_projects_unchanged_targets_and_commits_only_to_the_selected_entity() {
    let mut app = App::new();
    let ui = mount(&mut app);
    let world = app.world_mut().unwrap();
    let original = world.spawn(Dial(true)).id();
    let selected = world.spawn(Dial(false)).id();
    app.bind_ui_component::<Dial>(ui, original, "selected")
        .unwrap();
    declare_path(&mut app, ui, "expanded", PathOrigin::Local);
    let root = app.world().non_send::<Ui>().document(ui).unwrap().root();
    let field = "selected.enabled";
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, field), true.encode());

    assert!(
        app.world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, Some(selected))
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, field), false.encode());
    let commit = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(true));
    app.world_mut().unwrap().write_message(commit).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert!(app.world().get::<Dial>(selected).unwrap().0);

    let commit = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(false));
    app.world_mut().unwrap().write_message(commit).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(selected).unwrap().0);
    assert!(app.world().get::<Dial>(original).unwrap().0);

    let commit = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(true));
    let world = app.world_mut().unwrap();
    assert!(world.non_send_mut::<Ui>().set_bound_entity(ui, None));
    world.write_message(commit).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(value(&app, ui, field), Some(UiValue::Null));
    assert_eq!(value(&app, ui, "expanded"), 2_i32.encode());
    assert!(!app.world().get::<Dial>(selected).unwrap().0);
    assert_eq!(
        app.world().non_send::<Ui>().document(ui).unwrap().root(),
        root
    );
}

#[test]
fn stale_commit_is_rejected_after_rebinding_or_disabling_entity() {
    let mut app = App::new();
    let ui = mount(&mut app);
    let world = app.world_mut().unwrap();
    let original = world.spawn(Dial(false)).id();
    let selected = world.spawn(Dial(false)).id();
    app.bind_ui_component::<Dial>(ui, original, "selected")
        .unwrap();
    let field = "selected.enabled";
    app.update_with_delta(Duration::ZERO).unwrap();

    // Simulate a commit recorded against `original` before rebinding to `selected`.
    let commit = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(true));
    let other = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(false));
    let origin_gen = app.world().non_send::<Ui>().binding_generation(ui);
    let mut results = app
        .world()
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    {
        let world = app.world_mut().unwrap();
        world.write_message(other).unwrap();
        let message = world.write_message(commit).unwrap();
        world
            .resource_mut::<CommitOrigins>()
            .record(message, origin_gen);
        assert!(
            world
                .non_send_mut::<Ui>()
                .set_bound_entity(ui, Some(selected))
        );
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let outcomes: Vec<_> = results
        .read(app.world().resource::<Messages<UiBindingResult>>())
        .map(|result| &result.outcome)
        .collect();
    assert_eq!(outcomes, [&Ok(false), &Err(UiCommitError::MissingSource)]);
    assert!(!app.world().get::<Dial>(original).unwrap().0);
    assert!(!app.world().get::<Dial>(selected).unwrap().0);

    // Disabling the bound entity must also reject commits until re-enabled.
    let commit = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(true));
    let current_gen = app.world().non_send::<Ui>().binding_generation(ui);
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(selected).insert(Disabled);
        let message = world.write_message(commit).unwrap();
        world
            .resource_mut::<CommitOrigins>()
            .record(message, current_gen);
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(selected).unwrap().0);
}

#[derive(Component)]
struct ScalarSlider(f64);

impl UiBindable for ScalarSlider {
    const FIELDS: &'static [&'static str] = &["gain"];

    fn ui_field(&self, _field: &str) -> Option<UiValue> {
        self.0.encode()
    }

    fn set_ui_field(&mut self, _field: &str, value: &UiValue) -> bool {
        let Some(value) = value.as_f64() else {
            return false;
        };
        self.0 = value;
        true
    }
}

fn mount_scalar_slider(app: &mut App) -> UiId {
    mount_source(
        app,
        r#"@fret(1)

extern gain: Number

export component Hud() {
    slider(w: 240px, h: 30px, min: 0, max: 1, step: 0.05, value <=> gain) {
        row(w: 240px, h: 30px) @wire(headless::Slider::Track) as part track {
            frame(key: "thumb", w: 20px, h: 20px) @wire(headless::Slider::Thumb) as part thumb
        }
    }
}"#,
    )
}

fn slider_thumb_point(app: &mut App, ui: UiId) -> [f32; 2] {
    let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
    let mut document = host.document_mut(ui).unwrap();
    document
        .prepare(ViewportMetrics::new([300.0, 160.0]), 1.0, 0.0)
        .unwrap();
    let thumb = document
        .tree()
        .find_by_key(document.root(), "thumb")
        .unwrap();
    let bounds = document.tree().bounds(thumb).unwrap();
    [
        bounds.x + bounds.width * 0.5,
        bounds.y + bounds.height * 0.5,
    ]
}

#[test]
fn live_scalar_slider_previews_and_handles_escape_and_release() {
    let mut app = App::new();
    let ui = mount_scalar_slider(&mut app);
    let entity = app.world_mut().unwrap().spawn(ScalarSlider(0.25)).id();
    app.bind_ui_component_with_mode::<ScalarSlider>(ui, entity, "", UiLivePreviewMode::Live)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    for phase in [EditPhase::Cancel, EditPhase::Commit] {
        let point = slider_thumb_point(&mut app, ui);
        let delta = [90.0, 0.0];
        let to = [point[0] + delta[0], point[1]];
        let start = InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        };
        assert!(dispatch_control(&mut app, ui, start).contains(&EditPhase::Begin));
        let drag = InputEvent::PointerMove {
            id: PointerId::Mouse,
            point: to,
            delta,
        };
        assert!(dispatch_control(&mut app, ui, drag).contains(&EditPhase::Live));
        app.update_with_delta(Duration::ZERO).unwrap();
        let preview = app.world().get::<ScalarSlider>(entity).unwrap().0;
        assert!(preview > 0.25);

        let finish = if phase == EditPhase::Cancel {
            InputEvent::KeyDown {
                stroke: KeyStroke::logical(KeyCode::Escape, Default::default()),
                repeat: false,
            }
        } else {
            InputEvent::PointerUp {
                id: PointerId::Mouse,
                point: to,
                button: PointerButton::Primary,
            }
        };
        assert!(dispatch_control(&mut app, ui, finish).contains(&phase));
        app.update_with_delta(Duration::ZERO).unwrap();
        let expected = if phase == EditPhase::Cancel {
            0.25
        } else {
            preview
        };
        assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, expected);
        assert_eq!(value(&app, ui, "gain"), expected.encode());
    }
}

#[test]
fn scalar_slider_release_after_same_value_rebind_is_rejected_and_unlocks() {
    let mut app = App::new();
    let ui = mount_scalar_slider(&mut app);
    let world = app.world_mut().unwrap();
    let original = world.spawn(ScalarSlider(0.25)).id();
    let selected = world.spawn(ScalarSlider(0.25)).id();
    app.bind_ui_component::<ScalarSlider>(ui, original, "")
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut results = app
        .world()
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    let point = slider_thumb_point(&mut app, ui);
    let start = || InputEvent::PointerDown {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    };
    let end = || InputEvent::PointerUp {
        id: PointerId::Mouse,
        point: [point[0] + 90.0, point[1]],
        button: PointerButton::Primary,
    };
    assert!(dispatch_control(&mut app, ui, start()).contains(&EditPhase::Begin));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Bindings>().sessions.len(), 1);
    assert!(
        app.world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, Some(selected))
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(dispatch_control(&mut app, ui, end()).contains(&EditPhase::Commit));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(original).unwrap().0, 0.25);
    assert_eq!(app.world().get::<ScalarSlider>(selected).unwrap().0, 0.25);
    assert_eq!(
        results
            .read(app.world().resource::<Messages<UiBindingResult>>())
            .next()
            .unwrap()
            .outcome,
        Err(UiCommitError::MissingSource)
    );

    assert!(dispatch_control(&mut app, ui, start()).contains(&EditPhase::Begin));
    assert!(dispatch_control(&mut app, ui, end()).contains(&EditPhase::Commit));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<ScalarSlider>(selected).unwrap().0 > 0.25);
}

#[test]
fn resource_commit_ignores_component_rebind_after_delivery() {
    let mut app = App::new();
    let ui = mount(&mut app);
    let world = app.world_mut().unwrap();
    let original = world.spawn(Dial(false)).id();
    let selected = world.spawn(Dial(false)).id();
    app.bind_ui_component::<Dial>(ui, original, "selected")
        .unwrap();
    app.init_resource::<Settings>()
        .unwrap()
        .bind_ui_resource::<Settings>(ui, "global")
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let commit = edit_event(
        &app,
        ui,
        "global.audio.volume",
        EditPhase::Commit,
        UiValue::I64(7),
    );
    let world = app.world_mut().unwrap();
    let generation = world.non_send::<Ui>().binding_generation(ui);
    let message = world.write_message(commit).unwrap();
    world
        .resource_mut::<CommitOrigins>()
        .record(message, generation);
    assert!(
        world
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, Some(selected))
    );

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Settings>().volume, 7);
    assert_eq!(
        value(&app, ui, "global.audio.volume"),
        Some(UiValue::I64(7))
    );
}

#[test]
fn shared_binding_projections_prune_unmounted_documents_and_edits() {
    let mut app = App::new();
    let original = app.world_mut().unwrap().spawn(Dial(false)).id();
    app.init_resource::<Settings>().unwrap();
    let mounts = std::array::from_fn::<_, 6, _>(|_| {
        let ui = mount(&mut app);
        app.bind_ui_component::<Dial>(ui, original, "selected")
            .unwrap();
        app.bind_ui_resource::<Settings>(ui, "global").unwrap();
        ui
    });
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Bindings>().installed.len(), 2);
    for (index, ui) in mounts.into_iter().enumerate() {
        assert_eq!(value(&app, ui, "selected.enabled"), false.encode());
        assert_eq!(value(&app, ui, "global.audio.volume"), 0_i32.encode());
        let begin = edit_event(
            &app,
            ui,
            "selected.enabled",
            EditPhase::Begin,
            UiValue::Bool(false),
        );
        app.world_mut().unwrap().write_message(begin).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<Bindings>().sessions.len(), 1);
        assert!(
            app.world_mut()
                .unwrap()
                .non_send_mut::<Ui>()
                .unmount(ui)
                .is_some()
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        let bindings = app.world().resource::<Bindings>();
        let remaining = mounts.len() - index - 1;
        assert_eq!(bindings.documents.len(), remaining);
        assert_eq!(
            bindings.projected.values().map(Vec::len).sum::<usize>(),
            remaining * 2
        );
        assert!(bindings.sessions.is_empty());
        assert!(bindings.retired.is_empty());
    }
    assert!(app.world().resource::<Bindings>().projected.is_empty());
}

#[derive(Resource)]
struct Rows(Arc<[UiValue]>);

impl UiBindable for Rows {
    const FIELDS: &'static [&'static str] = &["rows"];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        (field == "rows").then(|| UiValue::List(Arc::clone(&self.0)))
    }

    fn set_ui_field(&mut self, field: &str, value: &UiValue) -> bool {
        if let UiValue::List(rows) = value
            && field == "rows"
        {
            if self.0 != *rows {
                self.0 = Arc::clone(rows);
            }
            return true;
        }
        false
    }
}

fn row(id: impl Into<UiValue>, field: &str, value: impl Into<UiValue>) -> UiValue {
    UiValue::Object(Arc::new(
        [("id".into(), id.into()), (field.into(), value.into())].into(),
    ))
}

#[test]
fn projected_edit_follows_the_row_key_and_rejects_a_deleted_row() {
    let row = |id: &str, name: &str| row(id, "name", name);
    let peer = row("8", "peer");
    let mut app = App::new();
    let ui = mount(&mut app);
    app.world_mut()
        .unwrap()
        .insert_resource(Rows([row("7", "old"), peer.clone()].into()));
    app.bind_ui_resource::<Rows>(ui, "hud").unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let (surface, path) = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = host.document_mut(ui).unwrap();
        let store = doc.data_mut();
        let list = store.find_path("hud.rows").unwrap();
        let path = store
            .project_row(list, "id", &ValueKey::Str("7".into()), 0, "name")
            .unwrap();
        assert!(store.resolve_path(path).is_none());
        assert_eq!(
            UiEditTarget::resolve(store, path),
            Ok(UiEditTarget::Row {
                list_path: "hud.rows".into(),
                hops: vec![UiRowHop {
                    key_field: "id".into(),
                    row_key: ValueKey::Str("7".into()),
                    field: "name".into(),
                }],
            })
        );
        (doc.tree().surface_origin(doc.root()), path)
    };
    let edit = |mode| UiActionEvent {
        ui,
        name: Some("hud.rows".into()),
        action: edit_action(surface, path, EditPhase::Commit, mode),
    };
    let apply = |app: &mut App, event, rows, expected| {
        let mut results = app
            .world()
            .resource::<Messages<UiBindingResult>>()
            .get_cursor_current();
        let world = app.world_mut().unwrap();
        world.write_message(event).unwrap();
        world.resource_mut::<Rows>().0 = rows;
        app.update_with_delta(Duration::ZERO).unwrap();
        let [result] = results
            .read(app.world().resource::<Messages<UiBindingResult>>())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!(result.path, path);
        assert_eq!(result.outcome, expected);
    };
    apply(
        &mut app,
        edit(EditMode::Absolute("updated".into())),
        [peer.clone(), row("7", "old")].into(),
        Ok(true),
    );
    assert_eq!(
        app.world().resource::<Rows>().0.as_ref(),
        &[peer.clone(), row("7", "updated")]
    );

    apply(
        &mut app,
        edit(EditMode::RelativeDelta(1.0)),
        [peer.clone(), row("7", "updated")].into(),
        Err(UiCommitError::RelativeDeltaUnsupported),
    );
    assert_eq!(
        app.world().resource::<Rows>().0.as_ref(),
        &[peer.clone(), row("7", "updated")]
    );

    apply(
        &mut app,
        edit(EditMode::Absolute("another edit".into())),
        [peer.clone()].into(),
        Err(UiCommitError::MissingRow),
    );
    assert_eq!(app.world().resource::<Rows>().0.as_ref(), &[peer]);
}

#[test]
fn nested_row_edit_follows_both_keys_after_reordering() {
    let group = |id, children| row(id, "children", UiValue::List(children));
    let updated = row("7", "name", "updated");
    let original = row("7", "name", "original");
    let sibling = row("8", "name", "sibling");
    let other_group = group("other", [row("7", "name", "other group")].into());
    let mut app = App::new();
    let ui = mount(&mut app);
    app.world_mut().unwrap().insert_resource(Rows(
        [
            group("selected", [original.clone(), sibling.clone()].into()),
            other_group.clone(),
        ]
        .into(),
    ));
    app.bind_ui_resource::<Rows>(ui, "hud").unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let (surface, path) = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = host.document_mut(ui).unwrap();
        let store = doc.data_mut();
        let root_list = store.find_path("hud.rows").unwrap();
        let nested_list = store
            .project_row(
                root_list,
                "id",
                &ValueKey::Str("selected".into()),
                0,
                "children",
            )
            .unwrap();
        let path = store
            .project_row(nested_list, "id", &ValueKey::Str("7".into()), 0, "name")
            .unwrap();
        assert_eq!(
            UiEditTarget::resolve(store, path),
            Ok(UiEditTarget::Row {
                list_path: "hud.rows".into(),
                hops: vec![
                    UiRowHop {
                        key_field: "id".into(),
                        row_key: ValueKey::Str("selected".into()),
                        field: "children".into()
                    },
                    UiRowHop {
                        key_field: "id".into(),
                        row_key: ValueKey::Str("7".into()),
                        field: "name".into()
                    },
                ],
            })
        );
        (doc.tree().surface_origin(doc.root()), path)
    };
    let world = app.world_mut().unwrap();
    world
        .write_message(UiActionEvent {
            ui,
            name: None,
            action: edit_action(
                surface,
                path,
                EditPhase::Commit,
                EditMode::Absolute("updated".into()),
            ),
        })
        .unwrap();
    world.resource_mut::<Rows>().0 = [
        other_group.clone(),
        group("selected", [sibling.clone(), original].into()),
    ]
    .into();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<Rows>().0.as_ref(),
        &[other_group, group("selected", [sibling, updated].into()),]
    );
}

fn channel_edit(
    surface: SurfaceOrigin,
    path: PathId,
    tx: TransactionId,
    phase: EditPhase,
    mode: EditMode,
) -> UiAction {
    let mut action = edit_action(surface, path, phase, mode);
    if let UiAction::SetPath {
        tx: id, channel, ..
    } = &mut action
    {
        *id = tx;
        *channel = Some(VectorChannel::X);
    }
    action
}

#[test]
fn vector_channel_edits_use_begin_and_merge_into_the_current_keyed_row() {
    let point = |position| row(u64::MAX, "point", UiValue::Vec3(position));
    let peer = row(1_u64, "point", UiValue::Vec3([100.0; 3]));
    let mut app = App::new();
    let ui = mount(&mut app);
    app.world_mut()
        .unwrap()
        .insert_resource(Rows([point([2.0, 3.0, 4.0]), peer.clone()].into()));
    app.bind_ui_resource::<Rows>(ui, "hud").unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let (surface, path) = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = host.document_mut(ui).unwrap();
        let store = document.data_mut();
        let list = store.find_path("hud.rows").unwrap();
        let path = store
            .project_row(list, "id", &ValueKey::U64(u64::MAX), 0, "point")
            .unwrap();
        (document.tree().surface_origin(document.root()), path)
    };
    let send = |app: &mut App, tx, phase, mode| {
        let world = app.world_mut().unwrap();
        let message = world
            .write_message(UiActionEvent {
                ui,
                name: Some("hud.rows".into()),
                action: channel_edit(surface, path, tx, phase, mode),
            })
            .unwrap();
        let generation = world.non_send::<Ui>().binding_generation(ui);
        world
            .resource_mut::<CommitOrigins>()
            .record(message, generation);
    };
    let check_result = |app: &App, results: &mut MessageCursor<UiBindingResult>, expected| {
        let mut messages = results.read(app.world().resource::<Messages<UiBindingResult>>());
        assert_eq!(messages.next().unwrap().outcome, expected);
        assert!(messages.next().is_none());
    };
    let mut results = app
        .world()
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    let tx = TransactionId::allocate();
    send(&mut app, tx, EditPhase::Begin, EditMode::RelativeDelta(0.0));
    send(&mut app, tx, EditPhase::Live, EditMode::RelativeDelta(6.0));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Rows>().0[0], point([2.0, 3.0, 4.0]));
    app.world_mut().unwrap().resource_mut::<Rows>().0 =
        [peer.clone(), point([20.0, 30.0, 40.0])].into();
    send(
        &mut app,
        tx,
        EditPhase::Commit,
        EditMode::RelativeDelta(7.0),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    let committed = [peer, point([9.0, 30.0, 40.0])];
    assert_eq!(app.world().resource::<Rows>().0.as_ref(), &committed);
    check_result(&app, &mut results, Ok(true));

    let tx = TransactionId::allocate();
    send(&mut app, tx, EditPhase::Begin, EditMode::RelativeDelta(0.0));
    send(
        &mut app,
        tx,
        EditPhase::Cancel,
        EditMode::RelativeDelta(0.0),
    );
    send(
        &mut app,
        tx,
        EditPhase::Commit,
        EditMode::RelativeDelta(100.0),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Rows>().0.as_ref(), &committed);
    check_result(&app, &mut results, Err(UiCommitError::MissingEditBaseline));

    let tx = TransactionId::allocate();
    send(&mut app, tx, EditPhase::Begin, EditMode::RelativeDelta(0.0));
    assert!(
        app.world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, None)
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    send(
        &mut app,
        tx,
        EditPhase::Commit,
        EditMode::Absolute(UiValue::F64(15.0)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<Rows>().0[1],
        point([15.0, 30.0, 40.0])
    );
    check_result(&app, &mut results, Ok(true));
}

#[derive(Component)]
struct BoundPoint([f32; 3]);

impl UiBindable for BoundPoint {
    const FIELDS: &'static [&'static str] = &["point"];

    fn ui_field(&self, _field: &str) -> Option<UiValue> {
        Some(UiValue::Vec3(self.0))
    }

    fn set_ui_field(&mut self, _field: &str, value: &UiValue) -> bool {
        let UiValue::Vec3(point) = value else {
            return false;
        };
        self.0 = *point;
        true
    }
}

#[test]
fn abandoned_vector_transactions_do_not_block_new_edits_or_apply_late_commits() {
    let mut app = App::new();
    let ui = mount(&mut app);
    let world = app.world_mut().unwrap();
    let original = world.spawn(BoundPoint([2.0, 3.0, 4.0])).id();
    let selected = world.spawn(BoundPoint([2.0, 3.0, 4.0])).id();
    app.bind_ui_component::<BoundPoint>(ui, original, "hud")
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let (surface, path) = {
        let document = app.world().non_send::<Ui>().document(ui).unwrap();
        let path = document.data().find_path("hud.point").unwrap();
        (document.tree().surface_origin(document.root()), path)
    };
    let send = |app: &mut App, tx, phase, mode| {
        app.world_mut()
            .unwrap()
            .write_message(UiActionEvent {
                ui,
                name: None,
                action: channel_edit(surface, path, tx, phase, mode),
            })
            .unwrap();
    };
    let begin = |app: &mut App, tx| send(app, tx, EditPhase::Begin, EditMode::RelativeDelta(0.0));
    let commit = |app: &mut App, tx, mode| send(app, tx, EditPhase::Commit, mode);
    let mut results = app
        .world()
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    let abandoned = TransactionId::allocate();
    begin(&mut app, abandoned);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Bindings>().sessions.len(), 1);

    assert!(
        app.world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .set_bound_entity(ui, Some(selected))
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<Bindings>().sessions.is_empty());
    assert_eq!(app.world().resource::<Bindings>().retired.len(), 1);

    let relative = TransactionId::allocate();
    begin(&mut app, relative);
    commit(&mut app, abandoned, EditMode::Absolute(UiValue::F64(90.0)));
    commit(&mut app, relative, EditMode::RelativeDelta(3.0));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<BoundPoint>(selected).unwrap().0,
        [5.0, 3.0, 4.0]
    );
    assert_eq!(
        app.world().get::<BoundPoint>(original).unwrap().0,
        [2.0, 3.0, 4.0]
    );
    let outcomes = results
        .read(app.world().resource::<Messages<UiBindingResult>>())
        .map(|result| &result.outcome)
        .collect::<Vec<_>>();
    assert_eq!(outcomes, [&Err(UiCommitError::MissingSource), &Ok(true)]);

    let superseded = TransactionId::allocate();
    let absolute = TransactionId::allocate();
    begin(&mut app, superseded);
    begin(&mut app, absolute);
    commit(&mut app, absolute, EditMode::Absolute(UiValue::F64(8.0)));
    commit(
        &mut app,
        superseded,
        EditMode::Absolute(UiValue::F64(100.0)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<BoundPoint>(selected).unwrap().0,
        [8.0, 3.0, 4.0]
    );
    let outcomes = results
        .read(app.world().resource::<Messages<UiBindingResult>>())
        .map(|result| &result.outcome)
        .collect::<Vec<_>>();
    assert_eq!(outcomes, [&Ok(true), &Err(UiCommitError::MissingSource)]);
}

#[test]
fn live_keyed_projections_report_duplicate_and_missing_rows() {
    let mut store = DataStore::new();
    let list = store.path("rows");
    let edited = row("7", "name", "old");
    let peer = row("8", "name", "peer");
    assert!(store.set(list, UiValue::List([edited.clone(), peer.clone()].into())));
    let key = ValueKey::Str("7".into());
    let path = store.project_row(list, "id", &key, 0, "name").unwrap();
    let target = UiEditTarget::resolve(&store, path).unwrap();

    assert!(store.set(
        list,
        UiValue::List([edited.clone(), edited.clone(), peer.clone()].into())
    ));
    assert_eq!(
        UiEditTarget::resolve(&store, path),
        Err(UiCommitError::DuplicateRowKey)
    );

    assert!(store.set(list, UiValue::List([peer].into())));
    assert!(store.row_projection(path).is_some());
    assert_eq!(
        UiEditTarget::resolve(&store, path),
        Err(UiCommitError::MissingRow)
    );

    let current = store.get(list).unwrap().as_list().unwrap()[0].clone();
    assert!(store.set(list, UiValue::List([current, edited].into())));
    assert_eq!(UiEditTarget::resolve(&store, path), Ok(target));
}

#[test]
fn rejects_non_finite_edits_at_resolution_and_application() {
    let mut store = DataStore::new();
    let path = store.path("value");
    let mut tree = UiTree::new();
    let source = tree.spawn(fret_core::NodeKind::Box, Default::default());
    let surface = tree.surface_origin(source);
    let target = UiEditTarget::Field("value".into());
    let invalid = [
        UiValue::F64(f64::NAN),
        UiValue::Vec2([0.0, f32::INFINITY]),
        UiValue::Vec3([0.0, f32::NEG_INFINITY, 0.0]),
        UiValue::Vec4([f32::NAN, 0.0, 0.0, 0.0]),
        UiValue::Length(Length::Vmin(f32::INFINITY)),
        UiValue::Color(fret_render::Color {
            a: f32::NAN,
            ..Default::default()
        }),
        UiValue::List([row("7", "size", UiValue::Length(Length::Px(f32::NAN)))].into()),
    ];
    for mode in invalid.into_iter().map(EditMode::Absolute).chain(
        [f64::NAN, f64::INFINITY, f64::NEG_INFINITY]
            .into_iter()
            .map(EditMode::RelativeDelta),
    ) {
        let action = edit_action(surface, path, EditPhase::Commit, mode.clone());
        let commit = UiCommit {
            target: target.clone(),
            mode,
            channel: None,
        };
        assert_eq!(
            UiCommit::resolve(&store, &action).unwrap_err(),
            UiCommitError::NonFiniteValue
        );
        assert_eq!(
            UiCommitBatch::resolve(
                match &action {
                    UiAction::SetPath { tx, .. } => *tx,
                    _ => unreachable!(),
                },
                &store,
                [&action],
            )
            .unwrap_err(),
            UiCommitError::NonFiniteValue
        );
        assert_eq!(
            commit.apply_to(&UiValue::I64(0)),
            Err(UiCommitError::NonFiniteValue)
        );
        let mut world = World::new();
        world.insert_resource(Rows([row("7", "name", "old")].into()));
        let before = world.resource::<Rows>().0.clone();
        assert_eq!(
            apply(world.resource_mut::<Rows>(), "rows", &commit, None),
            Err(UiCommitError::NonFiniteValue)
        );
        assert_eq!(world.resource::<Rows>().0, before);
        assert_eq!(
            UiCommitBatch::new(TransactionId(1), vec![commit]).unwrap_err(),
            UiCommitError::NonFiniteValue
        );
    }
}

#[test]
fn commit_batch_rejects_mixed_transactions() {
    let mut store = DataStore::new();
    let path = store.path("value");
    let mut tree = UiTree::new();
    let source = tree.spawn(fret_core::NodeKind::Box, Default::default());
    let surface = tree.surface_origin(source);
    let action = |value| {
        edit_action(
            surface,
            path,
            EditPhase::Commit,
            EditMode::Absolute(UiValue::I64(value)),
        )
    };
    let first = action(1);
    let second = action(2);
    let (UiAction::SetPath { tx: expected, .. }, UiAction::SetPath { tx: actual, .. }) =
        (&first, &second)
    else {
        unreachable!();
    };
    assert_eq!(
        UiCommitBatch::resolve(*expected, &store, [&first])
            .unwrap()
            .commits()
            .len(),
        1
    );
    assert_eq!(
        UiCommitBatch::resolve(*expected, &store, [&first, &second]).unwrap_err(),
        UiCommitError::TransactionMismatch {
            expected: *expected,
            actual: *actual
        }
    );
}

#[test]
fn relative_edit_rejects_type_mismatch_and_floating_point_overflow() {
    let edit = UiCommit {
        target: UiEditTarget::Field("value".into()),
        mode: EditMode::RelativeDelta(f64::MAX),
        channel: None,
    };
    assert_eq!(
        edit.apply_to(&UiValue::Bool(true)),
        Err(UiCommitError::RelativeDeltaTypeMismatch)
    );
    assert_eq!(
        edit.apply_to(&UiValue::F64(f64::MAX)),
        Err(UiCommitError::NonFiniteValue)
    );
    assert_eq!(
        edit.apply_to(&UiValue::F64(0.0)),
        Ok(UiValue::F64(f64::MAX))
    );
}

#[test]
fn absolute_vector_edit_rejects_invalid_channels_and_preserves_other_components() {
    let baseline = UiValue::Vec2([1.0, 2.0]);
    let latest = UiValue::Vec2([3.0, 4.0]);
    let mut commit = UiCommit {
        target: UiEditTarget::Field("point".into()),
        mode: EditMode::Absolute(UiValue::U64(9)),
        channel: Some(VectorChannel::X),
    };
    assert_eq!(
        commit.apply_to_latest(&baseline, &latest),
        Ok(UiValue::Vec2([9.0, 4.0]))
    );
    commit.mode = EditMode::Absolute(UiValue::F64(f64::MAX));
    assert_eq!(
        commit.apply_to_latest(&baseline, &latest),
        Err(UiCommitError::InvalidVectorChannel)
    );
    commit.mode = EditMode::Absolute(UiValue::F64(5.0));
    commit.channel = Some(VectorChannel::Z);
    assert_eq!(
        commit.apply_to_latest(&baseline, &latest),
        Err(UiCommitError::InvalidVectorChannel)
    );
}

#[test]
fn multi_edit_transaction_validates_every_target_before_publishing_one_undo() {
    struct Selection {
        values: [UiValue; 2],
        second_locked: bool,
        undo: Vec<(TransactionId, [UiValue; 2])>,
    }

    let mut tree = UiTree::new();
    let source = tree.spawn(fret_core::NodeKind::Box, Default::default());
    let surface = tree.surface_origin(source);
    let mut store = DataStore::new();
    let a = store.path("entity.a");
    let b = store.path("entity.b");
    let before = [UiValue::I64(2), UiValue::Vec3([3.0, 4.0, 5.0])];
    assert!(store.set(a, before[0].clone()));
    assert!(store.set(b, before[1].clone()));
    let id = tree.with_input_origin(source, SeatId::PRIMARY, |tree| {
        tree.emit_trigger(
            source,
            ActionId(1),
            None,
            ChangeSource::Keyboard,
            SeatId::PRIMARY,
        );
        let Some(UiAction::Trigger { tx, .. }) = tree.pending_actions().last() else {
            panic!("expected a trigger with an input transaction");
        };
        let tx = *tx;
        tree.emit_path_edit(
            source,
            a,
            EditMode::Absolute(UiValue::I64(10)),
            EditPhase::Commit,
            ChangeSource::Keyboard,
        );
        tree.emit_action(channel_edit(
            surface,
            b,
            tx,
            EditPhase::Begin,
            EditMode::RelativeDelta(0.0),
        ));
        tree.emit_action(channel_edit(
            surface,
            b,
            tx,
            EditPhase::Commit,
            EditMode::RelativeDelta(4.0),
        ));
        tx
    });
    tree.emit_path_edit(
        source,
        a,
        EditMode::Absolute(UiValue::I64(99)),
        EditPhase::Commit,
        ChangeSource::Keyboard,
    );
    let publication = store.publish_frame(&mut tree, []).unwrap();
    assert_eq!(publication.actions().len(), 5);
    let batch = UiCommitBatch::from_publication(id, &store, &publication).unwrap();
    let latest = [UiValue::I64(2), UiValue::Vec3([30.0, 40.0, 50.0])];
    let mut selection = Selection {
        values: latest.clone(),
        second_locked: true,
        undo: Vec::new(),
    };
    let apply = |batch: UiCommitBatch, selection: &mut Selection| {
        batch.apply(
            selection,
            |model, edits| {
                let mut staged = model.values.clone();
                for edit in edits {
                    let index = match edit.target.path() {
                        "entity.a" => 0,
                        "entity.b" if model.second_locked => return Err("entity B is locked"),
                        "entity.b" => 1,
                        _ => return Err("entity is absent"),
                    };
                    staged[index] = edit
                        .apply_to_latest(&before[index], &staged[index])
                        .map_err(|_| "invalid edit mode")?;
                }
                Ok(staged)
            },
            |model, transaction, staged| {
                model
                    .undo
                    .push((transaction, std::mem::replace(&mut model.values, staged)))
            },
        )
    };
    let (batch, rejection) = apply(batch, &mut selection).unwrap_err();
    assert_eq!(batch.transaction(), id);
    assert_eq!(batch.commits().len(), 2);
    assert_eq!(
        rejection,
        UiTransactionRejected {
            transaction: id,
            reason: "entity B is locked"
        }
    );
    assert_eq!(selection.values, latest);
    assert!(selection.undo.is_empty());

    selection.second_locked = false;
    apply(batch, &mut selection).unwrap();
    assert_eq!(
        selection.values,
        [UiValue::I64(10), UiValue::Vec3([7.0, 40.0, 50.0])]
    );
    assert_eq!(selection.undo, [(id, latest)]);
}

#[test]
fn successful_apply_requires_ownership_of_the_batch() {
    let id = TransactionId(3);
    let batch = UiCommitBatch::new(
        id,
        vec![UiCommit {
            target: UiEditTarget::Field("value".into()),
            mode: EditMode::Absolute(UiValue::I64(2)),
            channel: None,
        }],
    )
    .unwrap();
    // Pin the receiver type so a reusable borrowed receiver fails this test at compile time.
    let apply: fn(UiCommitBatch, &mut Vec<TransactionId>, _, _) -> _ = UiCommitBatch::apply;
    let mut undo = Vec::new();
    apply(
        batch,
        &mut undo,
        |_: &Vec<TransactionId>, _: &[UiCommit]| Ok::<_, UiCommitError>(()),
        |undo: &mut Vec<TransactionId>, transaction, ()| undo.push(transaction),
    )
    .unwrap();
    assert_eq!(undo, [id]);
}

#[test]
fn root_prefix_readonly_extern_string_updates_rendered_text_node() {
    #[derive(Resource)]
    struct HudText {
        mode: String,
    }
    impl UiBindable for HudText {
        const FIELDS: &'static [&'static str] = &["mode"];
        fn ui_field(&self, field: &str) -> Option<UiValue> {
            (field == "mode").then(|| UiValue::Str(self.mode.as_str().into()))
        }
        fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
            false
        }
    }

    let mut app = App::new();
    let blueprint = parse_blueprint(
        r#"@fret(1)

extern readonly mode: String

skin HudTitleSkin {
    font_size: 15px
    font_weight: 700
    color: #7be6ff
}

skin HudLineSkin {
    font_size: 12px
    color: #d7eaf6
}

export component Hud() {
    row {
        text("STATIC", skin: HudTitleSkin)
        text(mode, skin: HudLineSkin)
    }
}"#,
    )
    .unwrap();
    let mut host = Ui::default();
    let ui = host.mount(
        UiDocument::new(blueprint, "Hud").unwrap(),
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    app.world_mut().unwrap().insert_non_send(host);
    app.insert_resource(HudText {
        mode: "PRODUCTION PBR".into(),
    })
    .unwrap()
    .bind_ui_resource::<HudText>(ui, "")
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
    let mut document = host.document_mut(ui).unwrap();
    document
        .prepare(ViewportMetrics::new([400.0, 200.0]), 1.0, 0.0)
        .unwrap();
    let box_node = document.tree().children(document.root())[0];
    let texts: Vec<_> = document
        .tree()
        .children(box_node)
        .iter()
        .map(|&id| document.tree().text_content(id).map(|text| text.as_str()))
        .collect();
    assert_eq!(texts, [Some("STATIC"), Some("PRODUCTION PBR")]);
    assert!(document.draw_list().glyphs().len() >= 18);
}

#[test]
fn live_cancel_and_rejected_commit_preserve_newer_ecs_mutations() {
    #[derive(Resource, UiBindable)]
    struct Knob {
        level: u8,
    }

    for (external, reject_commit, expected_level, expected_outcome) in [
        (false, false, 10, Ok(true)),
        (true, false, 70, Err(UiCommitError::ConflictingLiveEdit)),
        (true, true, 70, Err(UiCommitError::ConflictingLiveEdit)),
    ] {
        let mut app = App::new();
        let ui = mount(&mut app);
        declare_path(&mut app, ui, "level", PathOrigin::Host);
        app.insert_resource(Knob { level: 10 })
            .unwrap()
            .bind_ui_resource_with_mode::<Knob>(ui, "", UiLivePreviewMode::Live)
            .unwrap();
        let tx = TransactionId::allocate();
        let send = |app: &mut App, phase, level| {
            send_edit(
                app,
                ui,
                "level",
                tx,
                phase,
                EditMode::Absolute(UiValue::I64(level)),
            )
        };
        send(&mut app, EditPhase::Begin, 10);
        send(&mut app, EditPhase::Live, 20);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<Knob>().level, 20);

        if external {
            app.world_mut().unwrap().resource_mut::<Knob>().level = 70;
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(app.world().resource::<Knob>().level, 70);
        }

        let mut outcomes = app
            .world()
            .resource::<Messages<UiTransactionOutcome>>()
            .get_cursor_current();
        if reject_commit {
            send(&mut app, EditPhase::Commit, 300);
        } else {
            send(&mut app, EditPhase::Cancel, 10);
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<Knob>().level, expected_level);
        assert_eq!(
            value(&app, ui, "level"),
            Some(UiValue::I64(i64::from(expected_level)))
        );
        let terminal = outcomes
            .read(app.world().resource::<Messages<UiTransactionOutcome>>())
            .map(|entry| (entry.transaction, entry.phase, entry.outcome.clone()))
            .collect::<Vec<_>>();
        let phase = if reject_commit {
            UiEditPhase::Commit
        } else {
            UiEditPhase::Cancel
        };
        assert_eq!(terminal, [(tx, phase, expected_outcome)]);
    }
}

#[test]
fn live_vector_channel_cancel_guards_own_channel_while_allowing_sibling_edits() {
    let mut app = App::new();
    let ui = mount(&mut app);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(BoundPoint([2.0, 3.0, 4.0]))
        .id();
    app.bind_ui_component_with_mode::<BoundPoint>(ui, entity, "hud", UiLivePreviewMode::Live)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let (surface, path) = {
        let document = app.world().non_send::<Ui>().document(ui).unwrap();
        let path = document.data().find_path("hud.point").unwrap();
        (document.tree().surface_origin(document.root()), path)
    };
    let send = |app: &mut App, tx, phase, mode| {
        app.world_mut()
            .unwrap()
            .write_message(UiActionEvent {
                ui,
                name: None,
                action: channel_edit(surface, path, tx, phase, mode),
            })
            .unwrap();
    };

    // Editing Y externally does not conflict with an active X-channel preview.
    let tx_ok = TransactionId::allocate();
    send(
        &mut app,
        tx_ok,
        EditPhase::Begin,
        EditMode::RelativeDelta(0.0),
    );
    send(
        &mut app,
        tx_ok,
        EditPhase::Live,
        EditMode::Absolute(UiValue::F64(10.0)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<BoundPoint>(entity).unwrap().0,
        [10.0, 3.0, 4.0]
    );

    app.world_mut()
        .unwrap()
        .get_mut::<BoundPoint>(entity)
        .unwrap()
        .0[1] = 99.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    send(
        &mut app,
        tx_ok,
        EditPhase::Cancel,
        EditMode::Absolute(UiValue::F64(2.0)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<BoundPoint>(entity).unwrap().0,
        [2.0, 99.0, 4.0]
    );

    // Editing X externally conflicts with an active X-channel preview and preserves the ECS value.
    let tx_conflict = TransactionId::allocate();
    send(
        &mut app,
        tx_conflict,
        EditPhase::Begin,
        EditMode::RelativeDelta(0.0),
    );
    send(
        &mut app,
        tx_conflict,
        EditPhase::Live,
        EditMode::Absolute(UiValue::F64(15.0)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<BoundPoint>(entity)
        .unwrap()
        .0[0] = 55.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    send(
        &mut app,
        tx_conflict,
        EditPhase::Cancel,
        EditMode::Absolute(UiValue::F64(2.0)),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<BoundPoint>(entity).unwrap().0,
        [55.0, 99.0, 4.0]
    );
}

#[test]
fn live_disabled_entity_cancel_preserves_external_change_and_superseding_begin_recovers() {
    let mut app = App::new();
    let ui = mount_scalar_slider(&mut app);
    let entity = app.world_mut().unwrap().spawn(ScalarSlider(0.25)).id();
    app.bind_ui_component_with_mode::<ScalarSlider>(ui, entity, "", UiLivePreviewMode::Live)
        .unwrap();
    let tx1 = TransactionId::allocate();
    let send = |app: &mut App, tx, phase, gain| {
        send_edit(
            app,
            ui,
            "gain",
            tx,
            phase,
            EditMode::Absolute(UiValue::F64(gain)),
        )
    };
    send(&mut app, tx1, EditPhase::Begin, 0.25);
    send(&mut app, tx1, EditPhase::Live, 0.8);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, 0.8);

    // Disable entity and externally mutate it while disabled: Cancel must preserve 0.5.
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(entity).insert(Disabled);
        world.get_mut::<ScalarSlider>(entity).unwrap().0 = 0.5;
    }
    send(&mut app, tx1, EditPhase::Cancel, 0.25);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, 0.5);

    // Re-enable and start a preview, mutate externally, then supersede with a fresh Begin.
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let tx2 = TransactionId::allocate();
    send(&mut app, tx2, EditPhase::Begin, 0.5);
    send(&mut app, tx2, EditPhase::Live, 0.7);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<ScalarSlider>(entity)
        .unwrap()
        .0 = 0.9;
    app.update_with_delta(Duration::ZERO).unwrap();

    let tx3 = TransactionId::allocate();
    send(&mut app, tx3, EditPhase::Begin, 0.9);
    send(&mut app, tx3, EditPhase::Live, 0.4);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, 0.4);
    send(&mut app, tx3, EditPhase::Cancel, 0.9);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<ScalarSlider>(entity).unwrap().0, 0.9);
}

#[test]
fn live_retired_transactions_stay_bounded_after_ten_thousand_commits() {
    #[derive(Resource, UiBindable)]
    struct Knob {
        level: u8,
    }

    let mut app = App::new();
    let ui = mount(&mut app);
    declare_path(&mut app, ui, "level", PathOrigin::Host);
    app.insert_resource(Knob { level: 10 })
        .unwrap()
        .bind_ui_resource_with_mode::<Knob>(ui, "", UiLivePreviewMode::Live)
        .unwrap();
    for step in 0..10_000_i64 {
        let tx = TransactionId::allocate();
        let value = 10 + (step % 2);
        send_edit(
            &mut app,
            ui,
            "level",
            tx,
            EditPhase::Begin,
            EditMode::Absolute(UiValue::I64(value)),
        );
        send_edit(
            &mut app,
            ui,
            "level",
            tx,
            EditPhase::Commit,
            EditMode::Absolute(UiValue::I64(value)),
        );
        if (step + 1) % 100 == 0 {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
    }
    assert_eq!(app.world().resource::<Knob>().level, 11);
    let retired = app
        .world()
        .resource::<super::live::LiveEdits>()
        .retired_entry_count(ui);
    assert!(
        retired <= 256,
        "retired transaction table grew unbounded: {retired}"
    );
}

#[test]
fn rejected_host_projection_emits_ui_projection_rejection_message() {
    #[derive(Resource)]
    struct BadProjection(bool);

    impl UiBindable for BadProjection {
        const FIELDS: &'static [&'static str] = &["count"];

        fn ui_field(&self, field: &str) -> Option<UiValue> {
            (field == "count").then_some(UiValue::Bool(self.0))
        }
    }

    let mut app = App::new();
    let ui = mount_source(
        &mut app,
        r#"@fret(1)
extern count: Int
export component Hud() { frame }"#,
    );
    app.insert_resource(BadProjection(true))
        .unwrap()
        .bind_ui_resource::<BadProjection>(ui, "")
        .unwrap();
    let mut cursor = app
        .world()
        .resource::<Messages<super::UiProjectionRejection>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();
    let rejections: Vec<_> = cursor
        .read(
            app.world()
                .resource::<Messages<super::UiProjectionRejection>>(),
        )
        .cloned()
        .collect();
    assert_eq!(
        rejections,
        vec![super::UiProjectionRejection {
            ui,
            path: "count".into(),
            value_kind: "bool",
        }]
    );
}

#[test]
fn register_fallback_font_applies_to_existing_and_future_documents_and_deduplicates() {
    let font_bytes = include_bytes!("../../assets/FiraSans-Regular.ttf");
    let face = crate::FontFace::from_bytes(font_bytes.to_vec(), 0).unwrap();
    let mut ui = Ui::default();
    let first = UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let _first_id = ui.mount_overlay(first);
    ui.register_fallback_font(face.clone());
    ui.register_fallback_font(face);
    assert_eq!(ui.fallback_fonts().len(), 1);
    let second =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let second_id = ui.mount_overlay(second);
    assert!(ui.document(second_id).is_some());
}

#[test]
fn rollback_and_eviction_cancel_in_transaction_order() {
    for unmount in [false, true] {
        let mut app = App::new();
        let ui = mount(&mut app);
        for path in ["season", "day"] {
            declare_path(&mut app, ui, path, PathOrigin::Host);
        }
        app.insert_resource(Scrubber {
            season: 1,
            day: 2,
            writes: Vec::new(),
        })
        .unwrap()
        .bind_ui_resource_with_mode::<Scrubber>(ui, "", UiLivePreviewMode::Live)
        .unwrap();
        let first = TransactionId::allocate();
        let second = TransactionId::allocate();
        for (tx, path) in [(second, "day"), (first, "season")] {
            for phase in [EditPhase::Begin, EditPhase::Live] {
                send_edit(
                    &mut app,
                    ui,
                    path,
                    tx,
                    phase,
                    EditMode::Absolute(UiValue::I64(9)),
                );
            }
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        if unmount {
            world.non_send_mut::<Ui>().unmount(ui).unwrap();
            live::flush_live_edits(world);
        } else {
            cancel_all_live_edits(world).unwrap();
        }
        let order: Vec<_> = world
            .resource_mut::<Messages<UiTransactionOutcome>>()
            .drain()
            .filter(|event| event.phase == UiEditPhase::Cancel)
            .map(|event| event.transaction)
            .collect();
        assert_eq!(order, [first, second]);
        let model = world.resource::<Scrubber>();
        assert_eq!((model.season, model.day), (1, 2));
    }
}

#[test]
fn prune_keeps_pending_overlay_bindings_and_skips_overlay_scan_when_mounted() {
    // Part 1: Steady state where all bound surfaces are mounted must never populate owned_scratch.
    {
        let mut app = App::new();
        app.init_resource::<Settings>().unwrap();
        let kept = mount(&mut app);
        let extra = mount(&mut app);
        app.bind_ui_resource::<Settings>(kept, "global").unwrap();
        app.bind_ui_resource::<Settings>(extra, "global").unwrap();
        let asset_id = "ed887534-027e-4735-a0ff-871c4aeefac0".parse().unwrap();
        app.world_mut()
            .unwrap()
            .spawn(crate::UiOverlay::from_asset(asset_id, "Hud"));

        for _ in 0..3 {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        let bindings = app.world().resource::<Bindings>();
        assert_eq!(bindings.documents.len(), 2);
        assert_eq!(
            bindings.owned_scratch.capacity(),
            0,
            "steady-state mounted bindings must not allocate owned_scratch"
        );
    }

    // Part 2: Pending asset-backed UiOverlay bindings stay alive while unmounted non-overlay
    // surfaces are pruned, reusing owned_scratch without per-frame reallocation.
    let mut app = App::new();
    app.init_resource::<Settings>().unwrap();
    let kept = mount(&mut app);
    let dropped = mount(&mut app);
    let asset_id = "ed887534-027e-4735-a0ff-871c4aeefac1".parse().unwrap();
    let pending_overlay = crate::UiOverlay::from_asset(asset_id, "Hud");
    let pending = pending_overlay.id();
    let pending_entity = app.world_mut().unwrap().spawn(pending_overlay).id();

    app.bind_ui_resource::<Settings>(kept, "global").unwrap();
    app.bind_ui_resource::<Settings>(dropped, "global").unwrap();
    app.bind_ui_resource::<Settings>(pending, "global").unwrap();
    app.bind_world_hud(pending, "markers").unwrap();

    assert!(
        app.world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .unmount(dropped)
            .is_some()
    );

    app.update_with_delta(Duration::ZERO).unwrap();
    let scratch_cap = {
        let bindings = app.world().resource::<Bindings>();
        assert!(bindings.documents.contains_key(&kept));
        assert!(bindings.documents.contains_key(&pending));
        assert!(!bindings.documents.contains_key(&dropped));
        assert!(bindings.hud.contains_key(&pending));
        assert!(
            bindings
                .projected
                .values()
                .flat_map(|v| v.iter())
                .any(|p| p.ui == pending)
        );
        assert!(
            !bindings
                .projected
                .values()
                .flat_map(|v| v.iter())
                .any(|p| p.ui == dropped)
        );
        let cap = bindings.owned_scratch.capacity();
        assert!(cap > 0);
        cap
    };

    // Repeated frames with the pending overlay reuse owned_scratch without reallocating.
    for _ in 0..5 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert_eq!(
        app.world().resource::<Bindings>().owned_scratch.capacity(),
        scratch_cap
    );
    assert!(
        app.world()
            .resource::<Bindings>()
            .documents
            .contains_key(&pending)
    );

    // Despawning the pending UiOverlay prunes its bindings while retaining mounted ones.
    app.world_mut().unwrap().despawn(pending_entity);
    app.update_with_delta(Duration::ZERO).unwrap();
    let bindings = app.world().resource::<Bindings>();
    assert!(bindings.documents.contains_key(&kept));
    assert!(!bindings.documents.contains_key(&pending));
    assert!(!bindings.hud.contains_key(&pending));
}

#[test]
fn prune_shrinks_owned_scratch_after_transient_overlay_spike() {
    let mut app = App::new();
    app.world_mut().unwrap().insert_non_send(Ui::default());
    app.init_resource::<Settings>().unwrap();
    let asset_id = "ed887534-027e-4735-a0ff-871c4aeefac2".parse().unwrap();

    let kept_overlay = crate::UiOverlay::from_asset(asset_id, "Hud");
    let kept_pending = kept_overlay.id();
    let _kept_entity = app.world_mut().unwrap().spawn(kept_overlay).id();
    app.bind_ui_resource::<Settings>(kept_pending, "global")
        .unwrap();

    let transient: Vec<_> = (0..128)
        .map(|_| {
            app.world_mut()
                .unwrap()
                .spawn(crate::UiOverlay::from_asset(asset_id, "Hud"))
                .id()
        })
        .collect();

    app.update_with_delta(Duration::ZERO).unwrap();
    let peak_cap = {
        let bindings = app.world().resource::<Bindings>();
        assert!(bindings.owned_scratch.is_empty());
        assert!(bindings.owned_scratch.capacity() > 64);
        bindings.owned_scratch.capacity()
    };

    for entity in transient {
        app.world_mut().unwrap().despawn(entity);
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let shrunk_cap = {
        let bindings = app.world().resource::<Bindings>();
        assert!(bindings.owned_scratch.is_empty());
        assert!(bindings.documents.contains_key(&kept_pending));
        let cap = bindings.owned_scratch.capacity();
        assert!(
            cap > 0 && cap < peak_cap,
            "expected owned_scratch capacity to shrink below peak {peak_cap}, got {cap}"
        );
        cap
    };

    // Steady-state frames after shrinking reuse capacity without churn.
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert_eq!(
        app.world().resource::<Bindings>().owned_scratch.capacity(),
        shrunk_cap
    );
}

fn collect_tree_texts(tree: &UiTree, root: fret_core::NodeId) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let Some(text) = tree.text_content(node) {
            out.push(text.as_str().to_owned());
        }
        for &child in tree.children(node).iter().rev() {
            stack.push(child);
        }
    }
    out
}

#[test]
fn derived_vec_of_records_renders_fret_for_loop_and_emits_row_id() {
    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct ChoiceItem {
        id: String,
        title: String,
        cost: u8,
    }

    #[derive(Resource, UiBindable)]
    struct BattleHud {
        choices: Vec<ChoiceItem>,
    }

    let mut app = App::new();
    let ui = mount_source(
        &mut app,
        r#"@fret(1)

export struct ChoiceItem {
    id: String
    title: String
    cost: Int
}

extern choices: List<ChoiceItem>
action cmd(String) = "cmd"

export component Hud() {
    col(w: 240px, h: 160px) {
        for item in choices key item.id {
            button(key: item.id, w: 200px, h: 32px) {
                on click => emit cmd(item.id)
                text(f"{item.title} ({item.cost})", hit: .none)
            }
        }
    }
}"#,
    );
    app.insert_resource(BattleHud {
        choices: vec![
            ChoiceItem {
                id: "strike".into(),
                title: "Strike".into(),
                cost: 1,
            },
            ChoiceItem {
                id: "fireball".into(),
                title: "Fireball".into(),
                cost: 4,
            },
            ChoiceItem {
                id: "guard".into(),
                title: "Guard".into(),
                cost: 0,
            },
        ],
    })
    .unwrap()
    .bind_ui_resource::<BattleHud>(ui, "")
    .unwrap();

    let mut rejections = app
        .world()
        .resource::<Messages<UiProjectionRejection>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        rejections
            .read(app.world().resource::<Messages<UiProjectionRejection>>())
            .next()
            .is_none(),
        "expected List<ChoiceItem> projection to succeed cleanly"
    );

    let emitted = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = host.document_mut(ui).unwrap();
        document
            .prepare(ViewportMetrics::new([300.0, 200.0]), 1.0, 0.0)
            .unwrap();
        assert_eq!(
            collect_tree_texts(document.tree(), document.root()),
            ["Strike (1)", "Fireball (4)", "Guard (0)"]
        );
        let target = document
            .tree()
            .find_by_key(document.root(), "fireball")
            .expect("keyed choice button");
        let bounds = document.tree().bounds(target).unwrap();
        let center = [
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ];
        document.dispatch(InputEvent::PointerMove {
            id: PointerId::Mouse,
            point: center,
            delta: [0.0, 0.0],
        });
        document.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            point: center,
            button: PointerButton::Primary,
        });
        document.dispatch(InputEvent::PointerUp {
            id: PointerId::Mouse,
            point: center,
            button: PointerButton::Primary,
        });
        let actions = document.drain_actions();
        actions
            .into_iter()
            .filter_map(|action| match action {
                UiAction::Trigger {
                    action, payload, ..
                } if document.data().action_interner().resolve(action) == Some("cmd") => payload,
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(emitted, [UiValue::from("fireball")]);

    // Mutate the list in ECS and verify Fret re-renders the updated rows.
    app.world_mut()
        .unwrap()
        .resource_mut::<BattleHud>()
        .choices
        .push(ChoiceItem {
            id: "heal".into(),
            title: "Heal".into(),
            cost: 3,
        });
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = host.document_mut(ui).unwrap();
        document
            .prepare(ViewportMetrics::new([300.0, 200.0]), 1.0, 0.0)
            .unwrap();
        assert_eq!(
            collect_tree_texts(document.tree(), document.root()),
            ["Strike (1)", "Fireball (4)", "Guard (0)", "Heal (3)"]
        );
    }
}

#[test]
fn derived_nested_party_records_and_two_way_row_hop_edits_update_in_place_atomically() {
    // Intentionally omits `Default` and `Clone` on all record structs.
    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct Skill {
        id: String,
        title: String,
        cost: u8,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct Stats {
        hp: i32,
        mp: i32,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct PartyMember {
        id: String,
        stats: Stats,
        skills: Vec<Skill>,
        nickname: Option<String>,
    }

    #[derive(Resource, UiBindable)]
    struct PartyHud {
        party: Vec<PartyMember>,
    }

    let mut app = App::new();
    let ui = mount_source(
        &mut app,
        r#"@fret(1)

export struct Skill {
    id: String
    title: String
    cost: Int
}

export struct Stats {
    hp: Int
    mp: Int
}

export struct PartyMember {
    id: String
    stats: Stats
    skills: List<Skill>
    nickname: String?
}

extern party: List<PartyMember>

export component Hud() {
    col(w: 300px, h: 200px) {
        for member in party key member.id {
            col(key: member.id) {
                text(f"{member.id}:{member.stats.hp}/{member.stats.mp}")
                text(member.nickname ?? "none")
                for skill in member.skills key skill.id {
                    text(f"{skill.title}:{skill.cost}")
                }
            }
        }
    }
}"#,
    );
    app.insert_resource(PartyHud {
        party: vec![
            PartyMember {
                id: "aria".into(),
                stats: Stats { hp: 100, mp: 30 },
                skills: vec![
                    Skill {
                        id: "fire".into(),
                        title: "Fire".into(),
                        cost: 5,
                    },
                    Skill {
                        id: "ice".into(),
                        title: "Ice".into(),
                        cost: 4,
                    },
                ],
                nickname: Some("Pyro".into()),
            },
            PartyMember {
                id: "bran".into(),
                stats: Stats { hp: 140, mp: 10 },
                skills: vec![Skill {
                    id: "bash".into(),
                    title: "Bash".into(),
                    cost: 2,
                }],
                nickname: None,
            },
        ],
    })
    .unwrap()
    .bind_ui_resource::<PartyHud>(ui, "")
    .unwrap();

    let mut rejections = app
        .world()
        .resource::<Messages<UiProjectionRejection>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();
    let rejected: Vec<_> = rejections
        .read(app.world().resource::<Messages<UiProjectionRejection>>())
        .cloned()
        .collect();
    assert_eq!(rejected, []);
    {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = host.document_mut(ui).unwrap();
        document
            .prepare(ViewportMetrics::new([300.0, 200.0]), 1.0, 0.0)
            .unwrap();
        assert_eq!(
            collect_tree_texts(document.tree(), document.root()),
            [
                "aria:100/30",
                "Pyro",
                "Fire:5",
                "Ice:4",
                "bran:140/10",
                "none",
                "Bash:2",
            ]
        );
    }

    // Create row projections for:
    // 1. Nested struct field inside row: `party[id="aria"].stats.hp`
    // 2. Chained nested list hop: `party[id="aria"].skills[id="fire"].cost`
    let (surface, hp_path, skill_cost_path) = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = host.document_mut(ui).unwrap();
        let store = doc.data_mut();
        let party_list = store.find_path("party").unwrap();
        let hp_path = store
            .project_row(
                party_list,
                "id",
                &ValueKey::Str("aria".into()),
                0,
                "stats.hp",
            )
            .unwrap();
        let skills_list = store
            .project_row(party_list, "id", &ValueKey::Str("aria".into()), 0, "skills")
            .unwrap();
        let skill_cost_path = store
            .project_row(skills_list, "id", &ValueKey::Str("fire".into()), 0, "cost")
            .unwrap();
        assert_eq!(
            UiEditTarget::resolve(store, skill_cost_path),
            Ok(UiEditTarget::Row {
                list_path: "party".into(),
                hops: vec![
                    UiRowHop {
                        key_field: "id".into(),
                        row_key: ValueKey::Str("aria".into()),
                        field: "skills".into(),
                    },
                    UiRowHop {
                        key_field: "id".into(),
                        row_key: ValueKey::Str("fire".into()),
                        field: "cost".into(),
                    },
                ],
            })
        );
        (
            doc.tree().surface_origin(doc.root()),
            hp_path,
            skill_cost_path,
        )
    };

    // Reorder `party` in ECS before committing to prove keyed lookup updates `aria` in place.
    app.world_mut()
        .unwrap()
        .resource_mut::<PartyHud>()
        .party
        .reverse();

    let mut results = app
        .world()
        .resource::<Messages<UiBindingResult>>()
        .get_cursor_current();
    {
        let world = app.world_mut().unwrap();
        world
            .write_message(UiActionEvent {
                ui,
                name: Some("party".into()),
                action: edit_action(
                    surface,
                    hp_path,
                    EditPhase::Commit,
                    EditMode::Absolute(UiValue::I64(85)),
                ),
            })
            .unwrap();
        world
            .write_message(UiActionEvent {
                ui,
                name: Some("party".into()),
                action: edit_action(
                    surface,
                    skill_cost_path,
                    EditPhase::Commit,
                    EditMode::Absolute(UiValue::I64(9)),
                ),
            })
            .unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let outcomes: Vec<_> = results
        .read(app.world().resource::<Messages<UiBindingResult>>())
        .map(|entry| entry.outcome.clone())
        .collect();
    assert_eq!(outcomes, [Ok(true), Ok(true)]);
    {
        let party = &app.world().resource::<PartyHud>().party;
        assert_eq!(party[0].id, "bran");
        assert_eq!(party[0].stats, Stats { hp: 140, mp: 10 });
        assert_eq!(party[1].id, "aria");
        assert_eq!(party[1].stats, Stats { hp: 85, mp: 30 });
        assert_eq!(party[1].skills[0].cost, 9);
        assert_eq!(party[1].skills[1].cost, 4);
    }

    // Invalid row edit (`cost = 300` overflows `u8`) must reject atomically with zero mutation.
    {
        let world = app.world_mut().unwrap();
        world
            .write_message(UiActionEvent {
                ui,
                name: Some("party".into()),
                action: edit_action(
                    surface,
                    skill_cost_path,
                    EditPhase::Commit,
                    EditMode::Absolute(UiValue::I64(300)),
                ),
            })
            .unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let outcomes: Vec<_> = results
        .read(app.world().resource::<Messages<UiBindingResult>>())
        .map(|entry| entry.outcome.clone())
        .collect();
    assert_eq!(outcomes, [Err(UiCommitError::FieldWriteRejected)]);
    {
        let party = &app.world().resource::<PartyHud>().party;
        assert_eq!(party[1].skills[0].cost, 9);
        assert_eq!(party[1].stats, Stats { hp: 85, mp: 30 });
    }
}

#[test]
fn derived_option_and_record_fields_round_trip_with_fret_while_preserving_dotted_structs() {
    #[derive(Debug, PartialEq, Eq, UiBindable, UiFromValue)]
    struct ChoiceItem {
        id: String,
        title: String,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct HeroRecord {
        name: String,
        hp: i32,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct ScoreHud {
        score: i32,
    }

    #[derive(Resource, UiBindable)]
    struct DialogState {
        prompt: Option<String>,
        countdown: Option<i32>,
        selected: Option<ChoiceItem>,
        #[ui(record)]
        active_hero: HeroRecord,
        hud: ScoreHud,
    }

    assert_eq!(
        DialogState::ui_fields(),
        [
            "prompt",
            "countdown",
            "selected",
            "active_hero",
            "hud.score"
        ]
    );

    let mut app = App::new();
    let ui = mount_source(
        &mut app,
        r#"@fret(1)

export struct ChoiceItem {
    id: String
    title: String
}

export struct HeroRecord {
    name: String
    hp: Int
}

extern prompt: String?
extern countdown: Int?
extern selected: ChoiceItem?
extern active_hero: HeroRecord
extern score: Int = "hud.score"

export component Hud() {
    col(w: 240px, h: 160px) {
        text(prompt ?? "empty")
        text(f"t={countdown ?? -1}")
        text(f"hero={active_hero.name}:{active_hero.hp}")
        text(f"score={score}")
    }
}"#,
    );
    app.insert_resource(DialogState {
        prompt: None,
        countdown: Some(15),
        selected: None,
        active_hero: HeroRecord {
            name: "Kael".into(),
            hp: 90,
        },
        hud: ScoreHud { score: 42 },
    })
    .unwrap()
    .bind_ui_resource::<DialogState>(ui, "")
    .unwrap();

    // Default dotted nested struct still rejects bare path lookup.
    assert_eq!(app.world().resource::<DialogState>().ui_field("hud"), None);
    assert_eq!(
        app.world().resource::<DialogState>().ui_field("hud.score"),
        Some(UiValue::I64(42))
    );
    // `#[ui(record)]` rejects dotted subpaths.
    assert_eq!(
        app.world()
            .resource::<DialogState>()
            .ui_field("active_hero.hp"),
        None
    );

    let mut rejections = app
        .world()
        .resource::<Messages<UiProjectionRejection>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();
    let rejected: Vec<_> = rejections
        .read(app.world().resource::<Messages<UiProjectionRejection>>())
        .cloned()
        .collect();
    assert_eq!(rejected, []);
    assert_eq!(value(&app, ui, "prompt"), Some(UiValue::Null));
    assert_eq!(value(&app, ui, "countdown"), Some(UiValue::I64(15)));
    assert_eq!(value(&app, ui, "selected"), Some(UiValue::Null));
    assert_eq!(value(&app, ui, "hud.score"), Some(UiValue::I64(42)));
    {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = host.document_mut(ui).unwrap();
        document
            .prepare(ViewportMetrics::new([300.0, 200.0]), 1.0, 0.0)
            .unwrap();
        assert_eq!(
            collect_tree_texts(document.tree(), document.root()),
            ["empty", "t=15", "hero=Kael:90", "score=42"]
        );
    }

    // Round-trip `Option<String>` (None -> Some), `Option<i32>` (Some -> Null),
    // `Option<ChoiceItem>` (None -> Some without `Default`), and `#[ui(record)]` whole object.
    let choice_val = build_ui_object([
        ("id", UiValue::from("c1")),
        ("title", UiValue::from("Parley")),
    ]);
    let hero_val = build_ui_object([("name", UiValue::from("Lyra")), ("hp", UiValue::I64(110))]);
    for (path, next) in [
        ("prompt", UiValue::from("Choose wisely")),
        ("countdown", UiValue::Null),
        ("selected", choice_val.clone()),
        ("active_hero", hero_val.clone()),
        ("hud.score", UiValue::I64(99)),
    ] {
        let event = edit_event(&app, ui, path, EditPhase::Commit, next);
        app.world_mut().unwrap().write_message(event).unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let state = app.world().resource::<DialogState>();
        assert_eq!(state.prompt.as_deref(), Some("Choose wisely"));
        assert_eq!(state.countdown, None);
        assert_eq!(
            state.selected,
            Some(ChoiceItem {
                id: "c1".into(),
                title: "Parley".into(),
            })
        );
        assert_eq!(
            state.active_hero,
            HeroRecord {
                name: "Lyra".into(),
                hp: 110,
            }
        );
        assert_eq!(state.hud.score, 99);
    }
    assert_eq!(value(&app, ui, "selected"), Some(choice_val));
    assert_eq!(value(&app, ui, "active_hero"), Some(hero_val));

    // Reset `Option<ChoiceItem>` back to `Null` and reject malformed `active_hero` atomically.
    let bad_hero = build_ui_object([
        ("name", UiValue::from("Corrupted")),
        ("hp", UiValue::from("not_an_int")),
    ]);
    for (path, next) in [("selected", UiValue::Null), ("active_hero", bad_hero)] {
        let event = edit_event(&app, ui, path, EditPhase::Commit, next);
        app.world_mut().unwrap().write_message(event).unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let state = app.world().resource::<DialogState>();
        assert_eq!(state.selected, None);
        assert_eq!(
            state.active_hero,
            HeroRecord {
                name: "Lyra".into(),
                hp: 110,
            }
        );
    }
    assert_eq!(value(&app, ui, "selected"), Some(UiValue::Null));
}

#[test]
fn live_preview_cancel_restores_option_and_preserves_skipped_rows() {
    #[derive(Debug, PartialEq, Eq, UiBindable, UiFromValue)]
    struct ChoiceItem {
        id: String,
        title: String,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct RowWithSkip {
        id: String,
        cost: u8,
        #[ui(skip)]
        secret_tag: u64,
    }

    #[derive(Resource, UiBindable)]
    struct LiveDialog {
        selected: Option<ChoiceItem>,
        rows: Vec<RowWithSkip>,
    }

    let mut app = App::new();
    let ui = mount(&mut app);
    for path in ["selected", "rows"] {
        declare_path(&mut app, ui, path, PathOrigin::Host);
    }
    app.insert_resource(LiveDialog {
        selected: Some(ChoiceItem {
            id: "c1".into(),
            title: "Parley".into(),
        }),
        rows: vec![RowWithSkip {
            id: "r1".into(),
            cost: 3,
            secret_tag: 0xDEAD,
        }],
    })
    .unwrap()
    .bind_ui_resource_with_mode::<LiveDialog>(ui, "", UiLivePreviewMode::Live)
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    // `Option<ChoiceItem>`: Begin -> Live(Null) -> Cancel restores the full struct.
    let mut outcomes = app
        .world()
        .resource::<Messages<UiTransactionOutcome>>()
        .get_cursor_current();
    let opt_tx = TransactionId::allocate();
    send_edit(
        &mut app,
        ui,
        "selected",
        opt_tx,
        EditPhase::Begin,
        EditMode::Absolute(UiValue::Null),
    );
    send_edit(
        &mut app,
        ui,
        "selected",
        opt_tx,
        EditPhase::Live,
        EditMode::Absolute(UiValue::Null),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<LiveDialog>().selected, None);
    let preview_outcomes: Vec<_> = outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|entry| (entry.transaction, entry.phase, entry.outcome.clone()))
        .collect();
    assert_eq!(preview_outcomes, [(opt_tx, UiEditPhase::Preview, Ok(true))]);

    send_edit(
        &mut app,
        ui,
        "selected",
        opt_tx,
        EditPhase::Cancel,
        EditMode::Absolute(UiValue::Null),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<LiveDialog>().selected,
        Some(ChoiceItem {
            id: "c1".into(),
            title: "Parley".into(),
        })
    );
    let cancel_outcomes: Vec<_> = outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|entry| (entry.transaction, entry.phase, entry.outcome.clone()))
        .collect();
    assert_eq!(cancel_outcomes, [(opt_tx, UiEditPhase::Cancel, Ok(true))]);

    // `Vec<RowWithSkip>`: Live(empty_list) is rejected without dropping skipped fields.
    let clear_tx = TransactionId::allocate();
    send_edit(
        &mut app,
        ui,
        "rows",
        clear_tx,
        EditPhase::Begin,
        EditMode::Absolute(UiValue::empty_list()),
    );
    send_edit(
        &mut app,
        ui,
        "rows",
        clear_tx,
        EditPhase::Live,
        EditMode::Absolute(UiValue::empty_list()),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<LiveDialog>().rows.len(), 1);
    assert_eq!(
        app.world().resource::<LiveDialog>().rows[0].secret_tag,
        0xDEAD
    );
    let clear_outcomes: Vec<_> = outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|entry| (entry.transaction, entry.phase, entry.outcome.clone()))
        .collect();
    assert_eq!(
        clear_outcomes,
        [(
            clear_tx,
            UiEditPhase::Preview,
            Err(UiCommitError::FieldWriteRejected)
        )]
    );
    send_edit(
        &mut app,
        ui,
        "rows",
        clear_tx,
        EditPhase::Cancel,
        EditMode::Absolute(UiValue::empty_list()),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .for_each(drop);

    // Projected row edit on `Vec<RowWithSkip>` previews and cancels in place with skipped field intact.
    let (surface, cost_path) = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = host.document_mut(ui).unwrap();
        let store = doc.data_mut();
        let rows_list = store.find_path("rows").unwrap();
        let cost_path = store
            .project_row(rows_list, "id", &ValueKey::Str("r1".into()), 0, "cost")
            .unwrap();
        (doc.tree().surface_origin(doc.root()), cost_path)
    };
    let row_tx = TransactionId::allocate();
    let send_row = |app: &mut App, phase: EditPhase, cost: i64| {
        let mut action = edit_action(
            surface,
            cost_path,
            phase,
            EditMode::Absolute(UiValue::I64(cost)),
        );
        if let UiAction::SetPath { tx, .. } = &mut action {
            *tx = row_tx;
        }
        app.world_mut()
            .unwrap()
            .write_message(UiActionEvent {
                ui,
                name: Some("rows".into()),
                action,
            })
            .unwrap();
    };
    send_row(&mut app, EditPhase::Begin, 3);
    send_row(&mut app, EditPhase::Live, 99);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<LiveDialog>().rows[0].cost, 99);
    assert_eq!(
        app.world().resource::<LiveDialog>().rows[0].secret_tag,
        0xDEAD
    );
    let row_preview_outcomes: Vec<_> = outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|entry| (entry.transaction, entry.phase, entry.outcome.clone()))
        .collect();
    assert_eq!(
        row_preview_outcomes,
        [(row_tx, UiEditPhase::Preview, Ok(true))]
    );

    send_row(&mut app, EditPhase::Cancel, 99);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<LiveDialog>().rows[0].cost, 3);
    assert_eq!(
        app.world().resource::<LiveDialog>().rows[0].secret_tag,
        0xDEAD
    );
    let row_outcomes: Vec<_> = outcomes
        .read(app.world().resource::<Messages<UiTransactionOutcome>>())
        .map(|entry| (entry.transaction, entry.phase, entry.outcome.clone()))
        .collect();
    assert_eq!(row_outcomes, [(row_tx, UiEditPhase::Cancel, Ok(true))]);
}

#[test]
fn row_edit_preserves_nested_option_some_none_and_recursive_tree_projects() {
    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct OptionalRow {
        id: String,
        score: i32,
        nested: Option<Option<i32>>,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct TreeNode {
        label: String,
        children: Vec<TreeNode>,
    }

    #[derive(Resource, UiBindable)]
    struct AuditHud {
        rows: Vec<OptionalRow>,
        #[ui(record)]
        tree: TreeNode,
    }

    let mut app = App::new();
    let ui = mount(&mut app);
    for path in ["rows", "tree"] {
        declare_path(&mut app, ui, path, PathOrigin::Host);
    }
    app.insert_resource(AuditHud {
        rows: vec![OptionalRow {
            id: "a".into(),
            score: 1,
            nested: Some(None),
        }],
        tree: TreeNode {
            label: "root".into(),
            children: vec![TreeNode {
                label: "child".into(),
                children: vec![],
            }],
        },
    })
    .unwrap()
    .bind_ui_resource::<AuditHud>(ui, "")
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let (surface, score_path) = {
        let mut host = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = host.document_mut(ui).unwrap();
        let store = doc.data_mut();
        let rows_list = store.find_path("rows").unwrap();
        let score_path = store
            .project_row(rows_list, "id", &ValueKey::Str("a".into()), 0, "score")
            .unwrap();
        (doc.tree().surface_origin(doc.root()), score_path)
    };
    app.world_mut()
        .unwrap()
        .write_message(UiActionEvent {
            ui,
            name: Some("rows".into()),
            action: edit_action(
                surface,
                score_path,
                EditPhase::Commit,
                EditMode::Absolute(UiValue::I64(42)),
            ),
        })
        .unwrap();
    let updated_tree = build_ui_object([
        ("label", UiValue::from("root_2")),
        (
            "children",
            UiValue::from(vec![build_ui_object([
                ("label", UiValue::from("child_2")),
                ("children", UiValue::empty_list()),
            ])]),
        ),
    ]);
    let tree_event = edit_event(&app, ui, "tree", EditPhase::Commit, updated_tree.clone());
    app.world_mut().unwrap().write_message(tree_event).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let hud = app.world().resource::<AuditHud>();
    assert_eq!(hud.rows[0].score, 42);
    assert_eq!(hud.rows[0].nested, Some(None));
    assert_eq!(hud.tree.label, "root_2");
    assert_eq!(hud.tree.children[0].label, "child_2");
    assert_eq!(value(&app, ui, "tree"), Some(updated_tree));
}
