use crate::prelude::*;
use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
use nara_ecs::{Component, IntoScheduleConfigs, Query, ResMut, Resource, ScheduleLabel};

#[derive(Default, Resource)]
struct Counter(u32);
#[derive(Component)]
struct Position;
#[derive(Debug, Clone, PartialEq, Eq, Hash, ScheduleLabel)]
struct Custom;

fn increment(mut count: ResMut<Counter>) {
    count.0 += 1;
}
fn reset(mut count: ResMut<Counter>) {
    count.0 = 0;
}
fn move_left(_: Query<&mut Position>) {}
fn move_right(_: Query<&mut Position>) {}

#[test]
fn ignore_by_default_still_reports_names_without_running_systems() {
    let mut app = App::new();
    app.insert_resource(Counter(7))
        .unwrap()
        .add_systems(Update, (reset, increment))
        .unwrap()
        .add_systems(Custom, move_right)
        .unwrap()
        .add_systems(Custom, move_left)
        .unwrap();
    assert_eq!(
        ScheduleAmbiguityPolicy::default(),
        ScheduleAmbiguityPolicy::Ignore
    );
    assert_eq!(
        app.get_schedule(Update)
            .unwrap()
            .get_build_settings()
            .ambiguity_detection,
        LogLevel::Ignore
    );
    let reports: Vec<ScheduleAmbiguity> = app.check_schedule_ambiguities();
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert_eq!(reports[0].schedule, "Custom");
    assert!(reports[0].system_a.ends_with("move_left"), "{reports:?}");
    assert!(reports[0].system_b.ends_with("move_right"));
    assert_eq!(reports[0].conflicts, [std::any::type_name::<Position>()]);
    assert_eq!(reports[1].schedule, "Update");
    assert!(reports[1].system_a.ends_with("increment"));
    assert!(reports[1].system_b.ends_with("reset"));
    assert_eq!(reports[1].conflicts, [std::any::type_name::<Counter>()]);
    assert_eq!(app.check_schedule_ambiguities(), reports);
    assert_eq!(app.check_schedule_ambiguities_in(Update), reports[1..]);
    assert_eq!(app.world().resource::<Counter>().0, 7);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert_ne!(app.world().resource::<Counter>().0, 7);
    assert_eq!(app.check_schedule_ambiguities(), reports);
}

#[test]
fn inspection_rebuilds_after_new_systems_and_sorts_conflict_names() {
    #[derive(Default, Resource)]
    struct Score;
    fn first(_: ResMut<Score>, _: ResMut<Counter>) {}
    fn second(_: ResMut<Counter>, _: ResMut<Score>) {}
    let mut app = App::new();
    app.init_resource::<Score>()
        .unwrap()
        .init_resource::<Counter>()
        .unwrap()
        .add_systems(Update, first)
        .unwrap();
    assert!(app.check_schedule_ambiguities_in(Update).is_empty());
    app.add_systems(Update, second).unwrap();
    let reports = app.check_schedule_ambiguities_in(Update);
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].conflicts,
        [
            std::any::type_name::<Counter>(),
            std::any::type_name::<Score>()
        ]
    );
}

#[test]
fn declared_order_and_explicit_exceptions_are_respected() {
    let mut app = App::new();
    app.add_systems(Update, (reset, increment).chain())
        .unwrap()
        .add_systems(Custom, (move_left.before(move_right), move_right))
        .unwrap()
        .add_systems(FixedUpdate, (reset, increment.ambiguous_with(reset)))
        .unwrap();
    assert!(app.check_schedule_ambiguities().is_empty());
}

#[test]
fn changing_policy_after_an_inspection_rechecks_existing_conflicts() {
    let mut app = App::new();
    app.add_systems(Update, (move_left, move_right)).unwrap();
    let reports = app.check_schedule_ambiguities_in(Update);
    assert_eq!(reports.len(), 1);
    app.set_schedule_ambiguity_policy(Update, ScheduleAmbiguityPolicy::Error)
        .unwrap();
    assert_eq!(app.check_schedule_ambiguities_in(Update), reports);
    let error = app
        .update_with_delta(std::time::Duration::ZERO)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Update")
            && error.contains("conflicting")
            && error.contains("move_left")
            && error.contains("Position"),
        "{error}"
    );
}

#[test]
fn global_policy_preserves_other_settings_and_applies_to_later_schedules() {
    let mut app = App::new();
    assert!(app.check_schedule_ambiguities_in(Custom).is_empty());
    assert!(app.get_schedule(Custom).is_none());
    app.set_schedule_build_settings(
        Update,
        ScheduleBuildSettings {
            hierarchy_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap()
    .set_all_schedules_ambiguity_policy(ScheduleAmbiguityPolicy::Warn)
    .unwrap()
    .add_systems(Custom, (move_left, move_right))
    .unwrap();
    for level in [
        app.get_schedule(Update),
        app.get_schedule(Custom),
        app.get_schedule(FixedUpdate),
    ] {
        assert_eq!(
            level.unwrap().get_build_settings().ambiguity_detection,
            LogLevel::Warn
        );
    }
    assert_eq!(
        app.get_schedule(Update)
            .unwrap()
            .get_build_settings()
            .hierarchy_detection,
        LogLevel::Error
    );
    assert_eq!(app.check_schedule_ambiguities_in(Custom).len(), 1);
    app.set_schedule_ambiguity_policy(Custom, ScheduleAmbiguityPolicy::Ignore)
        .unwrap()
        .init_schedule(Custom)
        .unwrap();
    assert_eq!(
        app.get_schedule(Custom)
            .unwrap()
            .get_build_settings()
            .ambiguity_detection,
        LogLevel::Ignore
    );
}
