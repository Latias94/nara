use super::projects::fixture;
use nara_editor_core::{
    AnimationTimelineCommand as Anim, AnimationTimelineSession as Timeline,
    FlipbookCommand as Flip, FlipbookEditorSession as Book,
    animation_timeline::PropertyPlaybackMode,
};
use std::fs;

#[test]
fn review_gate_animation_concurrent_save() {
    let (tmp, _ws) = fixture();
    let path = tmp.path().join("assets/cell-breathe.anim.ron");
    let mut a = Timeline::open(&path).unwrap();
    let mut b = Timeline::open(&path).unwrap();
    a.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::Loop))
        .unwrap();
    b.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::Once))
        .unwrap();
    assert!(a.is_dirty() && b.is_dirty());
    a.save().unwrap();
    assert_eq!(
        Timeline::open(&path).unwrap().mode(),
        PropertyPlaybackMode::Loop
    );
    let result = b.save();
    let final_mode = Timeline::open(&path).unwrap().mode();
    use nara_editor_core::AnimationTimelineError::ExternalModification;
    assert!(matches!(result, Err(ExternalModification(_))));
    assert!(b.is_dirty());
    assert_eq!(final_mode, PropertyPlaybackMode::Loop);

    // A same-length edit in place also invalidates the baseline.
    b.revert().unwrap();
    assert_eq!(b.mode(), final_mode);
    b.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::PingPong))
        .unwrap();
    let external = fs::read_to_string(&path).unwrap().replace("Loop", "Once");
    fs::write(&path, &external).unwrap();
    assert!(matches!(b.save(), Err(ExternalModification(_))));
    assert!(b.is_dirty());
    assert_eq!(fs::read_to_string(&path).unwrap(), external);
}

#[test]
fn review_gate_flipbook_concurrent_save() {
    let (tmp, _ws) = fixture();
    let path = tmp.path().join("assets/courier.flipbook.ron");
    let mut a = Book::open(&path).unwrap();
    let mut b = Book::open(&path).unwrap();
    let change = |duration_ms| Flip::SetFrameDurationMs {
        clip: "idle".into(),
        frame: 0,
        duration_ms,
    };
    let read = || {
        Book::open(&path)
            .unwrap()
            .animation_set()
            .get("idle")
            .unwrap()
            .frames()[0]
            .duration()
            .as_millis()
    };

    a.apply(change(220)).unwrap();
    b.apply(change(330)).unwrap();
    assert!(a.is_dirty() && b.is_dirty());
    a.save().unwrap();
    assert_eq!(read(), 220);
    let result = b.save();
    let final_ms = read();
    assert!(
        matches!(
            result,
            Err(nara_editor_core::FlipbookEditorError::ExternalModification(
                _
            ))
        ) && b.is_dirty()
            && final_ms == 220
    );
    b.try_revert().unwrap();
    assert!(!b.is_dirty());
    b.apply(change(340)).unwrap();
    b.save().unwrap();
    assert_eq!(read(), 340);
    // Replacement with byte-identical content must also conflict.
    let old = path.with_extension("previous");
    fs::rename(&path, &old).unwrap();
    fs::copy(old, &path).unwrap();
    b.apply(change(350)).unwrap();
    assert!(matches!(
        b.save(),
        Err(nara_editor_core::FlipbookEditorError::ExternalModification(
            _
        ))
    ));
    assert!(b.is_dirty());
    assert_eq!(read(), 340);
}

#[test]
fn review_gate_seek_does_not_consume_undo() {
    let (tmp, _ws) = fixture();
    let mut a = Timeline::open(tmp.path().join("assets/cell-breathe.anim.ron")).unwrap();
    let first = a.mode();
    a.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::Loop))
        .unwrap();
    a.apply(Anim::SetPlayheadMs(300)).unwrap();
    a.undo().unwrap();
    assert_eq!(a.mode(), first);
    assert_eq!(a.playhead_ms(), 300);
    a.redo().unwrap();
    assert_eq!(a.playhead_ms(), 300);
}
