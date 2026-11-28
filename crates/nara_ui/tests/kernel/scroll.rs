use nara_ui::{
    kernel::{
        UiAuthoringSnapshot, UiAuthoringSnapshotBuilder, UiBorder, UiBrush, UiColorRole,
        UiCompiler, UiEnvironment, UiFrame, UiInteraction, UiKey, UiLayer, UiLayoutFact,
        UiLocalKey, UiNode, UiOverflow, UiPaintPrimitive, UiPoint, UiRect, UiRoot, UiRootKey,
        UiRootStatus, UiScrollOptions, UiSemanticRole, UiSemantics, UiStyle, UiSurfaceId, UiTheme,
        UiVisual,
    },
    text::bundled_font_face,
};

fn compiler() -> UiCompiler {
    UiCompiler::new(bundled_font_face().unwrap(), Default::default()).unwrap()
}

fn environment() -> UiEnvironment {
    UiEnvironment::new(UiSurfaceId::new(4).unwrap(), 120.0, 96.0, 1.25, 1, 1, 1, 1).unwrap()
}

fn root_key() -> UiRootKey {
    UiRootKey::runtime("test", "scroll").unwrap()
}

fn key(name: &str) -> UiLocalKey {
    UiLocalKey::runtime("test", name).unwrap()
}

fn layout<'a>(frame: &'a UiFrame, name: &str) -> &'a UiLayoutFact {
    let key = UiKey::scoped(root_key(), key(name)).unwrap();
    frame
        .layouts()
        .iter()
        .find(|fact| fact.key() == Some(&key))
        .unwrap()
}

fn rect(left: f32, top: f32, width: f32, height: f32) -> UiRect {
    UiRect::from_origin_size(left, top, width, height).unwrap()
}

fn control(name: &str, style: UiStyle) -> UiNode {
    UiNode::new(style)
        .with_key(key(name))
        .with_visual(UiVisual::role(UiColorRole::Panel))
        .with_interaction(UiInteraction::focus_target())
        .with_semantics(UiSemantics::new(UiSemanticRole::Button, name).unwrap())
}

fn snapshot(source: u64, root: UiRoot) -> UiAuthoringSnapshot {
    UiAuthoringSnapshotBuilder::new(source)
        .with_root(root)
        .build()
        .unwrap()
}

#[test]
fn fully_clipped_focus_targets_keep_their_full_rect_and_can_be_revealed() {
    let root = |offset| {
        let viewport = UiNode::new(UiStyle::absolute(0.0, 0.0, 56.0, 40.0))
            .with_key(key("viewport"))
            .with_scroll(UiScrollOptions::new(offset, false).with_axes(false, true))
            .with_children([
                control("first", UiStyle::absolute(4.0, 5.0, 39.0, 16.0)),
                control("last", UiStyle::absolute(4.0, 57.0, 39.0, 15.0)),
                control(
                    "hidden",
                    UiStyle::absolute(4.0, 24.0, 39.0, 12.0).with_visible(false),
                ),
                UiNode::new(
                    UiStyle::absolute(0.0, 24.0, 45.0, 8.0).with_overflow(UiOverflow::Clip),
                )
                .with_child(control(
                    "not-revealable",
                    UiStyle::absolute(4.0, 10.0, 39.0, 12.0),
                )),
            ]);
        let outer_clip =
            UiNode::new(UiStyle::absolute(10.0, 10.0, 64.0, 38.0).with_overflow(UiOverflow::Clip))
                .with_child(viewport);
        UiRoot::new(root_key(), UiLayer::Base, UiStyle::fill()).with_child(outer_clip)
    };
    let mut compiler = compiler();
    let initial = compiler
        .compile(
            &snapshot(1, root([99.0, f32::NAN])),
            environment(),
            UiTheme::default(),
        )
        .unwrap();
    let viewport = layout(&initial, "viewport").scroll().unwrap();
    assert_eq!(viewport.viewport(), rect(10.0, 10.0, 56.0, 38.0));
    assert_eq!(viewport.offset(), [0.0, 0.0]);
    assert_eq!(viewport.max_offset(), [0.0, 32.0]);
    assert!(viewport.vertical().is_none());
    let [first, last] = initial.focus_order() else {
        panic!("expected the visible control and the focus-revealable control");
    };
    assert!(first.is_visible());
    assert_eq!(first.rect(), rect(14.0, 15.0, 39.0, 16.0));
    assert!(!last.is_visible());
    assert!(last.visible_rect().size().is_empty());
    assert_eq!(last.rect(), rect(14.0, 67.0, 39.0, 15.0));
    assert_eq!(last.scroll_parent(), layout(&initial, "viewport").key());
    assert_eq!(initial.hit_regions().len(), 1);
    assert_eq!(initial.semantics().len(), 1);
    assert_eq!(initial.paint().len(), 1);
    assert!(initial.hit_test(UiPoint::new(20.0, 70.0)).is_none());

    let revealed = compiler
        .compile(
            &snapshot(2, root([-5.0, 900.0])),
            environment(),
            UiTheme::default(),
        )
        .unwrap();
    let scrolled = layout(&revealed, "viewport").scroll().unwrap();
    assert_eq!(scrolled.viewport(), viewport.viewport());
    assert_eq!(scrolled.offset(), [0.0, 32.0]);
    let [first, last] = revealed.focus_order() else {
        panic!("both controls should still be focus candidates");
    };
    assert!(!first.is_visible());
    assert!(last.is_visible());
    assert_eq!(last.rect(), rect(14.0, 35.0, 39.0, 15.0));
    assert_eq!(last.visible_rect(), rect(14.0, 35.0, 39.0, 13.0));
    assert_eq!(last.scroll_parent(), layout(&revealed, "viewport").key());
    assert_eq!(
        layout(&revealed, "last").clip_rect(),
        Some(scrolled.viewport())
    );
    assert_eq!(
        revealed.hit_test(UiPoint::new(20.0, 40.0)).unwrap().key(),
        last.key()
    );
    assert!(revealed.hit_test(UiPoint::new(20.0, 49.0)).is_none());
    assert_eq!(revealed.semantics().len(), 1);
    assert_eq!(revealed.semantics()[0].key(), last.key());
}

#[test]
fn scroll_edges_clip_a_bordered_child_without_moving_its_painted_edges() {
    let viewport = UiNode::new(UiStyle::absolute(0.0, 0.0, 56.0, 40.0))
        .with_key(key("viewport"))
        .with_scroll(UiScrollOptions::new([0.0, 24.0], false))
        .with_child(
            control("child", UiStyle::absolute(4.0, 8.0, 48.0, 72.0)).with_visual(
                UiVisual::role(UiColorRole::Panel)
                    .with_border(UiBorder::new(1.0, UiBrush::Role(UiColorRole::Focus)).unwrap()),
            ),
        );
    let root = UiRoot::new(root_key(), UiLayer::Base, UiStyle::fill()).with_child(viewport);
    let environment = environment();
    let frame = compiler()
        .compile(&snapshot(1, root), environment, UiTheme::default())
        .unwrap();
    let [
        UiPaintPrimitive::Rect {
            physical_rect,
            clip_rect,
            border: Some(_),
            ..
        },
    ] = frame.paint()
    else {
        panic!("expected a bordered scroll child");
    };
    assert_eq!((physical_rect.min_y(), physical_rect.max_y()), (-20, 70));
    assert_eq!(*clip_rect, Some(rect(0.0, 0.0, 56.0, 40.0)));
    let clip = environment.physical_clip_rect(*clip_rect).unwrap();
    assert_eq!((clip.min_y(), clip.max_y()), (0, 50));
    let hit = frame.hit_test(UiPoint::new(20.0, 1.0)).unwrap();
    assert_eq!(Some(hit.key()), layout(&frame, "child").key());
    assert!(frame.hit_test(UiPoint::new(20.0, 41.0)).is_none());
}

#[test]
fn scrollbar_geometry_tracks_both_axes_and_paints_over_descendants_only() {
    let root = |offset| {
        let viewport = UiNode::new(UiStyle::absolute(10.0, 10.0, 50.0, 40.0))
            .with_key(key("viewport"))
            .with_scroll(UiScrollOptions::new(offset, true))
            .with_child(control(
                "content",
                UiStyle::absolute(0.0, 0.0, 100.0, 90.0).with_z_index(100),
            ));
        let sibling = UiNode::new(UiStyle::absolute(42.0, 36.0, 20.0, 20.0).with_z_index(1))
            .with_key(key("sibling"))
            .with_visual(UiVisual::role(UiColorRole::Accent));
        UiRoot::new(root_key(), UiLayer::Base, UiStyle::fill()).with_children([viewport, sibling])
    };
    let mut compiler = compiler();
    for (source, offset, end) in [
        (1, [f32::INFINITY, -17.0], false),
        (2, [100.0, 200.0], true),
    ] {
        let frame = compiler
            .compile(
                &snapshot(source, root(offset)),
                environment(),
                UiTheme::default(),
            )
            .unwrap();
        let scroll = layout(&frame, "viewport").scroll().unwrap();
        assert_eq!(scroll.max_offset(), [50.0, 50.0]);
        assert_eq!(scroll.offset(), if end { [50.0, 50.0] } else { [0.0; 2] });
        let horizontal = scroll.horizontal().unwrap();
        let vertical = scroll.vertical().unwrap();
        assert_eq!(horizontal.track(), rect(10.0, 44.0, 44.0, 6.0));
        assert_eq!(vertical.track(), rect(54.0, 10.0, 6.0, 34.0));
        assert!(horizontal.track().intersect(vertical.track()).is_none());
        if end {
            assert!((horizontal.thumb().max().x() - horizontal.track().max().x()).abs() < 0.001);
            assert!((vertical.thumb().max().y() - vertical.track().max().y()).abs() < 0.001);
            assert_eq!(
                layout(&frame, "content").rect().origin(),
                UiPoint::new(-40.0, -40.0)
            );
        } else {
            assert_eq!(horizontal.thumb().origin(), horizontal.track().origin());
            assert_eq!(vertical.thumb().origin(), vertical.track().origin());
        }
        let brushes = frame.paint();
        assert_eq!(brushes.len(), 6);
        assert_eq!(brushes[0].key(), layout(&frame, "content").key());
        assert_eq!(brushes[5].key(), layout(&frame, "sibling").key());
        for bar in [horizontal, vertical] {
            for rect in [bar.track(), bar.thumb()] {
                assert!(brushes[1..5].iter().any(|brush| {
                    brush.key() == layout(&frame, "viewport").key()
                        && brush.rect() == rect
                        && brush.clip_rect() == Some(scroll.viewport())
                }));
            }
        }
    }
}

#[test]
fn rejected_scroll_root_retains_paint_but_no_scroll_authority() {
    let control = control("option", UiStyle::absolute(0.0, 12.0, 70.0, 120.0));
    let root = || {
        UiRoot::new(root_key(), UiLayer::Modal, UiStyle::fill())
            .with_scroll(UiScrollOptions::new([0.0, 0.0], true))
            .with_child(control.clone())
    };
    let mut compiler = compiler();
    let first = compiler
        .compile(&snapshot(1, root()), environment(), UiTheme::default())
        .unwrap();
    assert!(first.layouts()[0].scroll().is_some());
    assert!(first.focus_order()[0].is_visible());
    let retained = compiler
        .compile(
            &snapshot(2, root().with_child(control.clone())),
            environment(),
            UiTheme::default(),
        )
        .unwrap();
    assert_eq!(
        retained.root_outcomes()[0].status(),
        UiRootStatus::RetainedVisual
    );
    assert_eq!(retained.paint(), first.paint());
    assert!(
        retained
            .layouts()
            .iter()
            .all(|layout| layout.scroll().is_none())
    );
    assert!(retained.focus_order().is_empty());
    assert!(retained.hit_regions().is_empty());
    assert!(retained.semantics().is_empty());
    assert!(retained.blocks_unhandled_input());
}
