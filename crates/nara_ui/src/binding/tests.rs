use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use fret_core::{ActionId, ChangeSource, CommitPolicy, NodeId, UiTree, ValueEdit};
use fret_data::{PathOrigin, UiValueCodec, parse_blueprint, patch::mount_blueprint};
use nara_ecs::bevy_ecs::message::MessageReader;
use nara_input::InputPlugin;
use nara_render_core::RenderTarget;

use crate::{UiDocument, UiSurfaceMode};

use super::*;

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
        if *target == value {
            return false;
        }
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
        let Some(enabled) =
            bool::decode(value).filter(|enabled| field == "enabled" && self.0 != *enabled)
        else {
            return false;
        };
        self.0 = enabled;
        true
    }
}

fn mount(app: &mut App) -> UiId {
    let world = app.world_mut().unwrap();
    if world.get_non_send::<Ui>().is_none() {
        world.insert_non_send(Ui::default());
    }
    let blueprint = parse_blueprint("template Hud { box; }").unwrap();
    let document = UiDocument::new(blueprint, "Hud").unwrap();
    world.non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    )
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
            document.root(),
            document.data().find_path(name).unwrap(),
            phase,
            EditMode::Absolute(value),
        ),
    }
}

fn edit_action(source: NodeId, path: PathId, phase: EditPhase, mode: EditMode) -> UiAction {
    UiAction::SetPath {
        source,
        path,
        mode,
        phase,
        source_kind: ChangeSource::Keyboard,
    }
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
        1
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
        2
    );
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

    let source = app.world().non_send::<Ui>().document(first).unwrap().root();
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
                source,
                action: ActionId(1),
                payload: None,
                source_kind: ChangeSource::Keyboard,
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
    use nara_ecs::bevy_ecs::entity_disabling::Disabled;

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
    let UiAction::SetPath { path, .. } = commit.action else {
        panic!("expected SetPath commit");
    };
    let origin_gen = app.world().non_send::<Ui>().binding_generation(ui);
    {
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<CommitOrigins>()
            .record(ui, path, origin_gen);
        assert!(
            world
                .non_send_mut::<Ui>()
                .set_bound_entity(ui, Some(selected))
        );
        world.write_message(commit).unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(original).unwrap().0);
    assert!(!app.world().get::<Dial>(selected).unwrap().0);

    // Disabling the bound entity must also reject commits until re-enabled.
    let commit = edit_event(&app, ui, field, EditPhase::Commit, UiValue::Bool(true));
    let current_gen = app.world().non_send::<Ui>().binding_generation(ui);
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(selected).insert(Disabled);
        world
            .resource_mut::<CommitOrigins>()
            .record(ui, path, current_gen);
        world.write_message(commit).unwrap();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(selected).unwrap().0);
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
            && self.0 != *rows
        {
            self.0 = Arc::clone(rows);
            return true;
        }
        false
    }
}

fn row(id: &str, field: &str, value: impl Into<UiValue>) -> UiValue {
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

    let (source, path) = {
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
        (doc.root(), path)
    };
    let edit = |mode| UiActionEvent {
        ui,
        name: Some("hud.rows".into()),
        action: UiAction::SetPath {
            source,
            path,
            mode,
            phase: EditPhase::Commit,
            source_kind: ChangeSource::Keyboard,
        },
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

    let (source, path) = {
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
        (doc.root(), path)
    };
    let world = app.world_mut().unwrap();
    world
        .write_message(UiActionEvent {
            ui,
            name: None,
            action: edit_action(
                source,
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

#[test]
fn live_projections_report_duplicate_and_missing_rows_then_retire() {
    let mut tree = UiTree::new();
    let mut store = DataStore::new();
    let list = store.path("rows");
    let edited = row("7", "name", "old");
    let peer = row("8", "name", "peer");
    assert!(store.set(list, UiValue::List([edited.clone(), peer.clone()].into())));
    let blueprint = parse_blueprint(
        r#"
        template Hud {
            for item="row" in="{rows}" key="id" {
                text-input bind:value="{row.name}"
            }
        }
    "#,
    )
    .unwrap();
    let mut mount = mount_blueprint(&mut tree, &mut store, blueprint, "Hud", None).unwrap();
    let source = tree.children(mount.root())[0];
    let edit = ValueEdit {
        mode: EditMode::Absolute("updated".into()),
        phase: EditPhase::Commit,
        trigger: CommitPolicy::Change,
        source_kind: ChangeSource::Keyboard,
    };
    assert!(tree.edit_bound_value(source, "value", edit));
    let action = tree.drain_actions().next().unwrap();
    let UiAction::SetPath { path, .. } = action else {
        panic!("expected projected edit")
    };
    assert!(UiEditTarget::resolve(&store, path).is_ok());

    assert!(store.set(
        list,
        UiValue::List([edited.clone(), edited, peer.clone()].into())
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

    mount.flush(&mut tree, &mut store).unwrap();
    assert!(store.row_projection(path).is_none());
    assert_eq!(
        UiEditTarget::resolve(&store, path),
        Err(UiCommitError::UnknownPath(path))
    );
}

#[test]
fn rejects_non_finite_edits_at_resolution_and_application() {
    let mut store = DataStore::new();
    let path = store.path("value");
    let source = UiTree::new().spawn(fret_core::NodeKind::Box, Default::default());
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
        let action = edit_action(source, path, EditPhase::Commit, mode.clone());
        let commit = UiCommit {
            target: target.clone(),
            mode,
        };
        assert_eq!(
            UiCommit::resolve(&store, &action).unwrap_err(),
            UiCommitError::NonFiniteValue
        );
        assert_eq!(
            UiCommitBatch::resolve(TransactionId(1), &store, [&action]).unwrap_err(),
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
            apply(world.resource_mut::<Rows>(), "rows", &commit),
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
fn relative_edit_rejects_type_mismatch_and_floating_point_overflow() {
    let edit = UiCommit {
        target: UiEditTarget::Field("value".into()),
        mode: EditMode::RelativeDelta(f64::MAX),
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
fn multi_edit_transaction_validates_every_target_before_publishing_one_undo() {
    struct Selection {
        values: [UiValue; 2],
        second_locked: bool,
        undo: Vec<(TransactionId, [UiValue; 2])>,
    }

    let mut app = App::new();
    let ui = mount(&mut app);
    for name in ["entity.a", "entity.b"] {
        declare_path(&mut app, ui, name, PathOrigin::Host);
    }
    let mut actions = [
        edit_event(&app, ui, "entity.a", EditPhase::Commit, UiValue::I64(10)).action,
        edit_event(&app, ui, "entity.b", EditPhase::Commit, UiValue::I64(0)).action,
    ];
    if let UiAction::SetPath { mode, .. } = &mut actions[1] {
        *mode = EditMode::RelativeDelta(4.0);
    }
    let id = TransactionId(12);
    let host = app.world().non_send::<Ui>();
    let doc = host.document(ui).unwrap();
    let batch = UiCommitBatch::resolve(id, doc.data(), &actions).unwrap();
    let before = [UiValue::I64(2), UiValue::I64(3)];
    let mut selection = Selection {
        values: before.clone(),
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
                        .apply_to(&before[index])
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
    assert_eq!(selection.values, before);
    assert!(selection.undo.is_empty());

    selection.second_locked = false;
    apply(batch, &mut selection).unwrap();
    assert_eq!(selection.values, [UiValue::I64(10), UiValue::I64(7)]);
    assert_eq!(selection.undo, [(id, before)]);
}

#[test]
fn successful_apply_requires_ownership_of_the_batch() {
    let id = TransactionId(3);
    let batch = UiCommitBatch::new(
        id,
        vec![UiCommit {
            target: UiEditTarget::Field("value".into()),
            mode: EditMode::Absolute(UiValue::I64(2)),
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
