use std::time::Duration;

use nara_core::DocumentId;
use nara_editor_core::{FlipbookCommand, FlipbookEditorSession, PrefabStageStack};
use nara_render_data::{Clip, Frame, PlaybackMode, SpriteAnimationSet, TextureRegion};

#[test]
fn phase_seven_flipbook_edit_history_and_source_round_trip() {
    let frame = |duration_ms| Frame::new(TextureRegion::FULL, Duration::from_millis(duration_ms));
    let set = SpriteAnimationSet::new([(
        "walk".to_owned(),
        Clip::new(
            PlaybackMode::PingPong,
            [frame(100).unwrap(), frame(200).unwrap()],
        )
        .unwrap(),
    )])
    .unwrap();
    let mut editor = FlipbookEditorSession::new("walk.flipbook.ron", set);
    editor
        .apply(FlipbookCommand::SetFrameDurationMs {
            clip: "walk".into(),
            frame: 0,
            duration_ms: 250,
        })
        .unwrap();
    editor
        .apply(FlipbookCommand::SetFrameEvent {
            clip: "walk".into(),
            frame: 0,
            event: "step".into(),
        })
        .unwrap();
    editor
        .apply(FlipbookCommand::MoveFrameEvent {
            clip: "walk".into(),
            from_frame: 0,
            to_frame: 1,
        })
        .unwrap();
    assert_eq!(editor.selected_clip().unwrap().frames()[1].event(), Some("step"));
    assert!(editor.undo());
    assert_eq!(editor.selected_clip().unwrap().frames()[0].event(), Some("step"));
    assert!(editor.redo());
    let source = editor.animation_set().to_ron().unwrap();
    assert_eq!(SpriteAnimationSet::from_ron(&source).unwrap(), *editor.animation_set());
}

#[test]
fn phase_seven_prefab_stage_breadcrumbs_are_bounded_and_returnable() {
    let root = DocumentId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let child = DocumentId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let base = DocumentId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let first = nara_core::AssetId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let second = nara_core::AssetId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut stack = PrefabStageStack::new(root, "Scene");
    stack
        .enter(child, "Variant", first, None)
        .unwrap();
    stack
        .enter(
            base,
            "Base",
            second,
            Some(&nara_scene::authoring::prefab::PrefabVariant {
                base_prefab: first,
                added_children: Vec::new(),
                removed_children: Default::default(),
                overrides: Default::default(),
            }),
        )
        .unwrap();
    let labels = stack
        .breadcrumbs()
        .iter()
        .map(|item| item.label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(labels.as_slice(), ["Scene", "Variant", "Base"].as_slice());
    assert_eq!(stack.active().unwrap().variant.unwrap().base_prefab, first);
    assert!(stack.jump_to(1).is_ok());
    assert_eq!(stack.active().unwrap().label, "Variant");
    assert!(stack.exit());
    assert!(!stack.exit());
}
