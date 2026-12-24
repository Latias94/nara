use nara_animation::graph::{AnimationGraphSource, EditableTransitionSource};
use nara_core::Vec2;
use nara_editor_core::animation_graph_preview::*;
use std::time::Duration;

#[cfg(any(unix, windows))]
#[test]
fn animation_graph_preview_save_preserves_history_and_detects_concurrent_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot.animgraph.ron");
    std::fs::write(&path, source()).unwrap();
    let mut first = AnimationGraphPreviewController::open(&path).unwrap();
    let mut second = AnimationGraphPreviewController::open(&path).unwrap();
    let order = machine(first.graph())
        .states
        .iter()
        .rev()
        .map(|s| s.id)
        .collect();
    first.edit(&[], GraphEdit::Reorder(order)).unwrap();
    first.save().unwrap();
    assert!(second.save().is_err());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        first.export_ron().unwrap()
    );
    first.undo().unwrap();
    first.save().unwrap();
    assert_eq!(first.export_ron().unwrap(), second.export_ron().unwrap());
}
fn source() -> String {
    r#"AnimationGraph(parameters:[(name:"x",default:Float(0.0)),(name:"y",default:Float(0.0)),(name:"jump",default:Trigger)],root:StateMachine((initial:0,states:[
    (name:"idle",node:C_),(name:"run",node:Blend2D((x_parameter:"x",y_parameter:"y",samples:[((0.0,0.0),C_),((1.0,0.0),C_),((0.0,1.0),C_)]))),
    (name:"jump",node:C_),(name:"land",node:C_)],aliases:[(name:"mobile",states:[0,1])],transitions:[
    (from:State(0),to:1,crossfade_ns:3),(from:Alias(0),to:2,conditions:[Trigger(parameter:"jump")]),(from:State(2),to:3)])))"#.replace("C_",r#"Clip((clip:Asset("919617ea-c89c-4f83-9cce-b084de435a83"),mode:Some(Loop),mirror:true,speed:2.0))"#)
}
fn machine(g: &EditableAnimationGraph) -> &EditableStateMachine {
    let EditableNode::StateMachine(m) = &g.root else {
        panic!()
    };
    m
}
#[test]
fn animation_graph_preview_undo_redo_and_cook_preserve_state_ids() {
    let mut controller = AnimationGraphPreviewController::from_ron(&source()).unwrap();
    let original = controller.export_ron().unwrap();
    let ids = machine(controller.graph())
        .states
        .iter()
        .map(|s| s.id)
        .collect::<Vec<_>>();
    let [idle, run, jump, land] = ids[..] else {
        panic!()
    };
    controller
        .edit(&[], GraphEdit::Reorder(vec![jump, idle, run, land]))
        .unwrap();
    controller.undo().unwrap();
    assert_eq!(controller.export_ron().unwrap(), original);
    assert!(
        controller
            .edit(&[], GraphEdit::Reorder(vec![jump, jump, run, land]))
            .is_err()
    );
    assert!(controller.can_redo());
    controller.redo().unwrap();
    let path = [GraphBranch::State(run)];
    assert!(
        controller
            .edit(
                &path,
                GraphEdit::Blend2D {
                    sample: 2,
                    position: Vec2::ZERO
                }
            )
            .is_err()
    );
    controller
        .edit(
            &path,
            GraphEdit::Blend2D {
                sample: 2,
                position: Vec2::Y * 2.,
            },
        )
        .unwrap();
    controller
        .edit(
            &[],
            GraphEdit::Transition {
                index: 2,
                target: idle,
                crossfade: Duration::from_nanos(12345),
            },
        )
        .unwrap();
    controller
        .edit(
            &[],
            GraphEdit::Conditions {
                index: 0,
                conditions: vec![AnimCondition::Trigger {
                    parameter: "jump".into(),
                }],
            },
        )
        .unwrap();
    let text = controller.export_ron().unwrap();
    let graph = EditableAnimationGraph::from_ron(&text).unwrap();
    assert_eq!(graph.to_ron().unwrap(), text);
    let m = machine(&graph);
    assert_eq!(m.initial, idle);
    assert_eq!(m.states[0].id, jump);
    assert_eq!(m.aliases[0].states, [idle, run]);
    assert_eq!(m.transitions[0].from, EditableTransitionSource::State(idle));
    assert_eq!(m.transitions[0].to, run);
    assert_eq!(
        m.transitions[1].from,
        EditableTransitionSource::Alias("mobile".into())
    );
    assert_eq!(m.transitions[1].to, jump);
    assert_eq!(m.transitions[2].from, EditableTransitionSource::State(jump));
    assert_eq!(m.transitions[2].to, idle);
    assert_eq!(m.transitions[2].crossfade, Duration::from_nanos(12345));
    let EditableNode::Blend2D { samples, .. } = &m.state(run).unwrap().node else {
        panic!()
    };
    assert_eq!(samples[2].0, Vec2::Y * 2.);
    let cooked = AnimationGraphSource::from_ron(&text)
        .unwrap()
        .cook()
        .unwrap();
    assert_eq!(
        cooked.encode_cooked().unwrap(),
        controller
            .graph()
            .to_source()
            .unwrap()
            .cook()
            .unwrap()
            .encode_cooked()
            .unwrap()
    );
}
#[test]
fn animation_graph_preview_insert_and_reject_stale_aliases() {
    let mut graph = EditableAnimationGraph::from_ron(&source()).unwrap();
    let EditableNode::StateMachine(m) = &mut graph.root else {
        panic!()
    };
    let idle = m.initial;
    let run = m.transitions[0].to;
    m.insert(0, "start".into(), m.states[0].node.clone())
        .unwrap();
    let copy = EditableAnimationGraph::from_ron(&graph.to_ron().unwrap()).unwrap();
    assert_eq!(machine(&copy).initial, idle);
    assert_eq!(machine(&copy).transitions[0].to, run);
    let EditableNode::StateMachine(m) = &mut graph.root else {
        panic!()
    };
    m.states.retain(|s| s.id != run);
    assert!(graph.to_source().is_err());
}
