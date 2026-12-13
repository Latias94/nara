use super::*;

#[test]
fn a_full_override_mutes_base_markers_while_its_clock_advances() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let base = add_asset(
        world,
        clip(
            100,
            Once,
            [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
            &[(5, "muted"), (15, "unmuted")],
        ),
    )
    .unwrap();
    let overlay = add_asset(
        world,
        clip(
            100,
            Once,
            [translation(None, [(0, Vec3::Y)])],
            &[(5, "override")],
        ),
    )
    .unwrap();
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(ClipNode::new(base).into()),
        layer: Box::new(ClipNode::new(overlay).into()),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Parameter("weight".into()),
    });
    let graph = graph(
        world,
        root,
        [AnimParameter::new("weight", AnimParam::Float(1.0))],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    let mut cursor = messages(&app).get_cursor_current();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, overlay, 5, "override")]
    );
    set_parameter(&mut app, entity, "weight", AnimParam::Float(0.0));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation, Vec3::X * 0.2);
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, base, 15, "unmuted")]
    );
}

#[test]
fn filtered_fade_markers_do_not_spend_the_event_budget() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let muted = once(world, 2000, []);
    let markers: Vec<_> = (1..=1025)
        .map(|time| (time, "quiet"))
        .chain([(1500, "loud")])
        .collect();
    let incoming = add_asset(world, clip(2000, Once, [], &markers)).unwrap();
    let root = machine(
        [
            ("muted", muted),
            ("incoming", ClipNode::new(incoming).into()),
        ],
        vec![StateTransition {
            crossfade: ms(2000),
            ..transition(0, 1)
        }],
    );
    let graph = graph(world, root, []);
    let mut player = AnimationGraphPlayer::new(graph);
    player.set_marker_threshold(0.6).unwrap();
    let entity = world.spawn(player).id();
    let mut cursor = messages(&app).get_cursor_current();
    app.step_fixed(ms(1800)).unwrap();
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, incoming, 1500, "loud")]
    );
}

#[test]
fn capped_graph_markers_are_kept_in_crossing_order_across_branches() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let late: Vec<_> = (500..1524).map(|time| (time, "late")).collect();
    let a = add_asset(world, clip(2000, Loop, [], &late)).unwrap();
    let b = add_asset(world, clip(2000, Once, [], &[(100, "early")])).unwrap();
    let root = AnimationNode::Blend1D(Blend1DNode {
        parameter: "blend".into(),
        time_sync: BlendTimeSync::Independent,
        samples: vec![
            (0.0, ClipNode::new(a).into()),
            (1.0, ClipNode::new(b).into()),
        ],
    });
    let graph = graph(
        world,
        root,
        [AnimParameter::new("blend", AnimParam::Float(0.5))],
    );
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut cursor = messages(&app).get_cursor_current();
    // Uncompetitive markers in the first clip could exhaust the shared scan budget.
    app.step_fixed(ms(150_000)).unwrap();
    let mut emitted = cursor.read(messages(&app));
    assert_eq!(
        emitted.next().map(marker_fields),
        Some(event(entity, b, 100, "early"))
    );
    let late: Vec<_> = emitted.map(|event| event.time).collect();
    assert_eq!(late.len(), 1023);
    assert_eq!(late.first(), Some(&ms(500)));
    assert_eq!(late.last(), Some(&ms(1522)));
}

#[test]
fn loop_markers_keep_their_authored_times_and_fire_once_per_crossing() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(
        world,
        clip(80, Loop, [], &[(0, "start"), (30, "step"), (80, "end")]),
    )
    .unwrap();
    let graph = graph(world, ClipNode::new(clip).into(), []);
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut cursor = messages(&app).get_cursor_current();

    for (delta, crossings) in [
        (30, &[(0, "start"), (30, "step")][..]),
        (50, &[(80, "end"), (0, "start")]),
        (1, &[]),
        (
            159,
            &[
                (30, "step"),
                (80, "end"),
                (0, "start"),
                (30, "step"),
                (80, "end"),
                (0, "start"),
            ],
        ),
        (1, &[]),
    ] {
        app.step_fixed(ms(delta)).unwrap();
        let expected = crossings
            .iter()
            .map(|&(time, name)| event(entity, clip, time, name))
            .collect::<Vec<_>>();
        assert_eq!(
            cursor
                .read(messages(&app))
                .map(marker_fields)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn crossfade_markers_use_the_weight_at_each_crossing_and_skip_zero_weight() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let outgoing = add_asset(
        world,
        clip(160, Once, [], &[(30, "source-early"), (80, "source-late")]),
    )
    .unwrap();
    let incoming = add_asset(
        world,
        clip(
            160,
            Once,
            [],
            &[
                (0, "entry"),
                (20, "dest-early"),
                (40, "dest-half"),
                (70, "dest-late"),
            ],
        ),
    )
    .unwrap();
    let root = machine(
        [
            ("source", ClipNode::new(outgoing).into()),
            ("destination", ClipNode::new(incoming).into()),
        ],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "switch".into(),
            }],
            crossfade: ms(80),
            ..transition(0, 1)
        }],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("switch", AnimParam::Trigger)],
    );
    let default = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut player = AnimationGraphPlayer::new(graph);
    player.set_marker_threshold(0.0).unwrap();
    let any_positive = world.spawn(player).id();
    let mut cursor = messages(&app).get_cursor_current();

    app.step_fixed(ms(20)).unwrap();
    assert_eq!(cursor.read(messages(&app)).count(), 0);
    for entity in [default, any_positive] {
        set_parameter(&mut app, entity, "switch", AnimParam::Trigger);
    }
    app.step_fixed(ms(80)).unwrap();

    let (default_events, any_positive_events): (Vec<_>, Vec<_>) = cursor
        .read(messages(&app))
        .map(marker_fields)
        .partition(|event| event.0 == default);
    assert_eq!(
        default_events,
        [
            event(default, outgoing, 30, "source-early"),
            event(default, incoming, 40, "dest-half"),
            event(default, incoming, 70, "dest-late"),
        ]
    );
    assert_eq!(
        any_positive_events,
        [
            event(any_positive, outgoing, 30, "source-early"),
            event(any_positive, incoming, 20, "dest-early"),
            event(any_positive, incoming, 40, "dest-half"),
            event(any_positive, outgoing, 80, "source-late"),
            event(any_positive, incoming, 70, "dest-late"),
        ]
    );
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(cursor.read(messages(&app)).count(), 0);
}
