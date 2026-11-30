use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use fret_core::{ActionId, ChangeSource};
use fret_data::{PathOrigin, UiValueCodec, parse_blueprint};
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
                Some(self.volume.encode())
            }
            "preview" => Some(self.preview.encode()),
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
        (field == "enabled").then_some(self.0.encode())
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
    data.set(path, 2_i32.encode());
}

fn edit_event(app: &App, ui: UiId, name: &str, phase: EditPhase, value: UiValue) -> UiActionEvent {
    let document = app.world().non_send::<Ui>().document(ui).unwrap();
    UiActionEvent {
        ui,
        name: Some(name.into()),
        action: UiAction::SetPath {
            source: document.root(),
            path: document.data().find_path(name).unwrap(),
            value,
            phase,
            source_kind: ChangeSource::Keyboard,
        },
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
    assert_eq!(value(&app, ui, "hud.audio.volume"), Some(0_i32.encode()));
    assert_eq!(value(&app, ui, "hud.preview"), Some(2_i32.encode()));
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
        let event = edit_event(&app, ui, "hud.audio.volume", phase, volume.encode());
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
    assert_eq!(value(&app, ui, "hud.audio.volume"), Some(3_i32.encode()));
    assert_eq!(value(&app, ui, "hud.preview"), Some(2_i32.encode()));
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
        edit_event(&app, first, volume, EditPhase::Begin, 1_i32.encode()),
        edit_event(&app, first, volume, EditPhase::Live, 8_i32.encode()),
        edit_event(&app, second, volume, EditPhase::Commit, 4_i32.encode()),
        edit_event(&app, first, volume, EditPhase::Commit, 11_i32.encode()),
        edit_event(&app, first, volume, EditPhase::Cancel, 6_i32.encode()),
        edit_event(&app, first, volume, EditPhase::Commit, false.encode()),
        edit_event(&app, first, unrelated, EditPhase::Commit, 6_i32.encode()),
        edit_event(
            &app,
            first,
            "hud.preview",
            EditPhase::Commit,
            7_i32.encode(),
        ),
        UiActionEvent {
            ui: first,
            name: Some(volume.into()),
            action: UiAction::Trigger {
                source,
                action: ActionId(1),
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
    assert_eq!(value(&app, first, volume), Some(9_i32.encode()));
    assert_eq!(value(&app, second, volume), Some(9_i32.encode()));
    assert_eq!(value(&app, first, unrelated), Some(2_i32.encode()));
    assert_eq!(value(&app, first, "hud.preview"), Some(2_i32.encode()));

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
    assert_eq!(value(&app, ui, "enabled"), Some(false.encode()));

    let commit = edit_event(&app, ui, "enabled", EditPhase::Commit, true.encode());
    app.world_mut().unwrap().write_message(commit).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Dial>(target).unwrap().0);
    assert!(!app.world().get::<Dial>(other).unwrap().0);
    assert_eq!(value(&app, ui, "enabled"), Some(true.encode()));

    let commit = edit_event(&app, ui, "enabled", EditPhase::Commit, true.encode());
    app.world_mut().unwrap().despawn(target);
    app.world_mut().unwrap().write_message(commit).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().get::<Dial>(other).unwrap().0);
}
