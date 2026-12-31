use super::*;
use nara_animation::{
    PropertyPlaybackMode,
    graph::{
        AnimNotifyStateEvent,
        AnimNotifyStatePhase::{self, Begin, End},
        AnimNotifyStateWindow, SyncGroupRole,
    },
};
use nara_app::{FixedEventLog, FixedMessage};

fn step(app: &mut App, tick: u64, delta: Duration) -> Vec<AnimNotifyStateEvent> {
    app.step_fixed_simulation(delta).unwrap();
    app.world()
        .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
        .at(tick)
        .iter()
        .map(|event| event.0.clone())
        .collect()
}

fn phases(events: &[AnimNotifyStateEvent]) -> Vec<(AnimNotifyStatePhase, Duration)> {
    events.iter().map(|e| (e.phase, e.clip_time)).collect()
}

fn window_player(
    app: &mut App,
    clip: PropertyAnimationClip,
    speed: f32,
    start: u64,
    end: u64,
) -> (Entity, Handle<PropertyAnimationClip>) {
    let w = app.world_mut().unwrap();
    let h = add_asset(w, clip).unwrap();
    let g = graph(w, ClipNode::new(h).with_speed(speed).into(), []);
    let mut p = AnimationGraphPlayer::new(g);
    p.set_notify_windows(
        h,
        vec![AnimNotifyStateWindow::new("hit", ms(start), ms(end))],
    )
    .unwrap();
    (w.spawn(p).id(), h)
}

#[test]
fn overlong_windows_end_at_the_clip_boundary() {
    for mode in [Loop, Once] {
        let mut app = app();
        let (e, _) = window_player(&mut app, clip(100, mode, [], &[]), 1., 80, 120);
        assert_eq!(phases(&step(&mut app, 1, ms(90))), [(Begin, ms(80))]);
        let end = step(&mut app, 2, ms(10));
        assert_eq!(phases(&end), [(End, ms(100))]);
        assert_eq!(end[0].normalized_time, 1.);
        assert!(step(&mut app, 3, ms(10)).is_empty());
        assert!(player(&app, e).error().is_none());
    }
}

#[test]
fn replacing_clip_ends_previous_play_before_beginning_the_next() {
    let mut app = app();
    let clip = clip(100, Loop, [], &[]);
    let (_, h) = window_player(&mut app, clip.clone(), 1., 0, 80);
    let old = step(&mut app, 1, ms(10))[0].play_id;
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(h, clip);
    let events = step(&mut app, 2, ms(10));
    assert_eq!(phases(&events), [(End, ms(10)), (Begin, ms(0))]);
    assert_eq!(events[0].play_id, old);
    assert_ne!(events[1].play_id, old);
}

#[test]
fn sync_group_jump_ends_a_window_left_behind_on_the_same_play() {
    let mut app = app();
    let (e, h) = window_player(&mut app, clip(1000, Loop, [], &[]), 1., 400, 600);
    let old = step(&mut app, 1, ms(500))[0].play_id;
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(e)
        .unwrap()
        .bind_root_sync_group("new", SyncGroupRole::Leader)
        .unwrap();
    let events = step(&mut app, 2, ms(10));
    assert_eq!(phases(&events), [(End, ms(500))]);
    assert_eq!(events[0].play_id, old);
    assert_eq!(player(&app, e).clip_play_ids(h).next(), Some(old));
    assert!(step(&mut app, 3, ms(10)).is_empty());
}

#[test]
fn stationary_reverse_ping_pong_does_not_reenter_at_start() {
    let mut app = app();
    window_player(
        &mut app,
        clip(100, PropertyPlaybackMode::PingPong, [], &[]),
        0.25,
        30,
        60,
    );
    // Reach 50 on the reverse leg, then advance to 30, 30, and 29 ms.
    assert_eq!(
        phases(&step(&mut app, 1, ms(600))),
        [(Begin, ms(30)), (End, ms(60)), (Begin, ms(60))]
    );
    assert_eq!(phases(&step(&mut app, 2, ms(80))), [(End, ms(30))]);
    // A positive fixed step with a sub-nanosecond scaled delta leaves the clip stationary.
    assert!(step(&mut app, 3, Duration::from_nanos(1)).is_empty());
    assert!(step(&mut app, 4, ms(4)).is_empty());
}

#[test]
fn linear_fade_visibility_is_independent_of_tick_subdivision() {
    let run = |ticks: &[u64], incoming| {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let a = add_asset(w, clip(100, Once, [], &[])).unwrap();
        let b = add_asset(w, clip(100, Once, [], &[])).unwrap();
        let root = machine(
            [
                ("a", ClipNode::new(a).into()),
                ("b", ClipNode::new(b).into()),
            ],
            vec![StateTransition {
                crossfade: ms(100),
                ..transition(0, 1)
            }],
        );
        let mut p = AnimationGraphPlayer::new(graph(w, root, []));
        p.set_marker_threshold(0.5).unwrap();
        p.set_notify_windows(
            if incoming { b } else { a },
            vec![AnimNotifyStateWindow::new("hit", ms(0), ms(80))],
        )
        .unwrap();
        w.spawn(p);
        ticks
            .iter()
            .enumerate()
            .flat_map(|(i, &dt)| phases(&step(&mut app, i as u64 + 1, ms(dt))))
            .collect::<Vec<_>>()
    };
    for (incoming, expected) in [
        (true, [(Begin, ms(50)), (End, ms(80))]),
        (false, [(Begin, ms(0)), (End, ms(50))]),
    ] {
        assert_eq!(run(&[100], incoming), expected);
        assert_eq!(run(&[50, 50], incoming), expected);
    }
}

#[test]
fn nested_fades_cross_the_notify_threshold_inside_the_window() {
    for ticks in [&[100][..], &[50, 50]] {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let a = add_asset(w, clip(100, Once, [], &[])).unwrap();
        let b = add_asset(w, clip(100, Once, [], &[])).unwrap();
        let fade = |target| {
            machine(
                [("a", ClipNode::new(a).into()), ("b", target)],
                vec![StateTransition {
                    crossfade: ms(100),
                    ..transition(0, 1)
                }],
            )
        };
        let root = fade(fade(ClipNode::new(b).into()));
        let mut p = AnimationGraphPlayer::new(graph(w, root, []));
        p.set_marker_threshold(0.25).unwrap();
        p.set_notify_windows(b, vec![AnimNotifyStateWindow::new("hit", ms(0), ms(80))])
            .unwrap();
        w.spawn(p);
        let events = ticks
            .iter()
            .enumerate()
            .flat_map(|(i, &dt)| phases(&step(&mut app, i as u64 + 1, ms(dt))))
            .collect::<Vec<_>>();
        assert_eq!(events, [(Begin, ms(50)), (End, ms(80))]);
    }
}

#[test]
fn opposite_fades_expose_an_interior_interval_with_both_endpoints_hidden() {
    for ticks in [&[100][..], &[50, 50], &[25, 50, 25]] {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let a = add_asset(w, clip(100, Once, [], &[])).unwrap();
        let b = add_asset(w, clip(100, Once, [], &[])).unwrap();
        let fade = |from, to| {
            machine(
                [("a", from), ("b", to)],
                vec![StateTransition {
                    crossfade: ms(100),
                    ..transition(0, 1)
                }],
            )
        };
        let root = fade(
            ClipNode::new(a).into(),
            fade(ClipNode::new(b).into(), ClipNode::new(a).into()),
        );
        let mut p = AnimationGraphPlayer::new(graph(w, root, []));
        p.set_marker_threshold(0.1875).unwrap();
        p.set_notify_windows(b, vec![AnimNotifyStateWindow::new("hit", ms(0), ms(90))])
            .unwrap();
        w.spawn(p);
        let events = ticks
            .iter()
            .enumerate()
            .flat_map(|(i, &dt)| phases(&step(&mut app, i as u64 + 1, ms(dt))))
            .filter(|(phase, _)| matches!(phase, Begin | End))
            .collect::<Vec<_>>();
        assert_eq!(events, [(Begin, ms(25)), (End, ms(75))]);
    }
}
