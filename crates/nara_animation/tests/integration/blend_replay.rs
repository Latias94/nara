use nara_animation::{
    AnimationPlugin, build_uncompressed_skeletal_clip,
    graph::{
        AnimNotifyStateEvent, AnimNotifyStateWindow, AnimParam, AnimParameter, AnimationGraph,
        AnimationGraphPlayer, AnimationNode, Blend1DNode, ClipNode,
    },
};
use nara_app::{App, FixedEventLog, FixedMessage};
use nara_asset::{AssetPlugin, add_asset};
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::time::Duration;

#[test]
fn simultaneous_skeletal_windows_and_blends_replay_exactly_across_wraps() {
    let mut app = App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        AssetPlugin,
        nara_scene::ScenePlugin,
        SpatialPlugin,
        AnimationPlugin,
    ))
    .unwrap();
    let w = app.world_mut().unwrap();
    let mut make = |x| {
        add_asset(
            w,
            build_uncompressed_skeletal_clip(
                &[vec![Transform::IDENTITY], vec![Transform::from_xy(x, 0.)]],
                20,
                true,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let (a, b) = (make(1.), make(3.));
    let node = AnimationNode::Blend1D(
        Blend1DNode::new("speed")
            .sample(0., ClipNode::skeletal(a))
            .sample(1., ClipNode::skeletal(b)),
    );
    let graph =
        AnimationGraph::new_skeletal(node, [AnimParameter::new("speed", AnimParam::Float(0.5))])
            .unwrap();
    let mut player = AnimationGraphPlayer::new(add_asset(w, graph).unwrap());
    for (h, name) in [(b, "right"), (a, "left")] {
        player
            .set_skeletal_notify_windows(
                h,
                vec![AnimNotifyStateWindow::new(
                    name,
                    Duration::ZERO,
                    Duration::from_millis(60),
                )],
            )
            .unwrap();
    }
    let owner = w.spawn((player, Transform::IDENTITY)).id();
    let step = Duration::from_millis(25);
    app.step_fixed_simulation(step).unwrap();
    let cp = app.capture_fixed_timeline().unwrap();
    let run = |app: &mut App| {
        (2..=10)
            .map(|tick| {
                app.step_fixed_simulation(step).unwrap();
                let world = app.world();
                let events = world
                    .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
                    .at(tick)
                    .iter()
                    .map(|m| m.0.clone())
                    .collect::<Vec<_>>();
                let locals = world
                    .get::<AnimationGraphPlayer>(owner)
                    .unwrap()
                    .presented_locals()
                    .unwrap();
                (
                    events,
                    locals[0].translation.x.to_bits(),
                    fixed_checkpoint_bytes(app),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = run(&mut app);
    assert_eq!(
        expected[0]
            .0
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["left", "right"]
    );
    assert_eq!(expected[0].1, 2f32.to_bits());
    for _ in 0..2 {
        app.restore_fixed_timeline(&cp).unwrap();
        assert_eq!(run(&mut app), expected);
    }
}

fn fixed_checkpoint_bytes(app: &App) -> Vec<u8> {
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    entities.sort_unstable();
    let mut out = nara_app::FixedBytes::new(&|e| Some(e.to_bits()));
    app.encode_fixed_checkpoints(&entities, &mut out);
    out.finish()
}
