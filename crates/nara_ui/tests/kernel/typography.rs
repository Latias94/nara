use nara_ui::kernel::{
    UiAlign, UiAuthoringSnapshotBuilder, UiColorRole, UiCompileError, UiCompiler, UiDimension,
    UiEdges, UiEnvironment, UiLayer, UiLimits, UiLocalKey, UiNode, UiOverflow, UiPaintPrimitive,
    UiPoint, UiPreparedText, UiRect, UiResolvedBrush, UiRoot, UiRootKey, UiStyle, UiSurfaceId,
    UiText, UiTextOverflow, UiTheme,
};
use nara_ui::text::{
    TextEditor, TextEngine, TextLimits, TextRect, TextTypography, bundled_font_face,
};

#[test]
fn ordinary_and_prepared_text_share_typography_measurement_baselines_and_request_identity() {
    let body = TextTypography::new(14.0)
        .unwrap()
        .with_line_height(20.0)
        .unwrap();
    let taller = body.with_line_height(30.0).unwrap();
    let title = TextTypography::new(16.0)
        .unwrap()
        .with_line_height(24.0)
        .unwrap();
    let content = "A q\u{301}\u{327} abc אבג";
    let mut engine = TextEngine::new(bundled_font_face().unwrap(), TextLimits::default()).unwrap();
    let mut nodes = Vec::new();
    let mut expected = Vec::new();
    for (index, typography) in [body, taller, title].into_iter().enumerate() {
        let editor = TextEditor::with_typography(&mut engine, content, typography).unwrap();
        let snapshot = editor.paint_snapshot();
        let prepared = UiPreparedText::new(snapshot.clone());
        assert_eq!(prepared.typography(), typography);
        let text = UiText::new("old content", 12.0)
            .unwrap()
            .with_typography(typography)
            .with_content(content)
            .with_overflow(UiTextOverflow::Clip);
        assert_eq!(text.typography(), typography);
        assert_eq!(text.logical_size(), typography.logical_size());
        for (kind, plain) in [("plain", true), ("prepared", false)] {
            let key = UiLocalKey::runtime("typography", format!("{index}-{kind}")).unwrap();
            let node = UiNode::new(
                UiStyle::flex()
                    .with_width(UiDimension::px(280.0).unwrap())
                    .with_flex_shrink(0.0)
                    .with_padding(UiEdges::all(3.0).unwrap()),
            )
            .with_key(key.clone());
            nodes.push(if plain {
                node.with_text(text.clone())
            } else {
                node.with_prepared_text(prepared.clone())
            });
            expected.push((key, typography, editor.layout().clone()));
        }
    }
    let authoring = UiAuthoringSnapshotBuilder::new(1)
        .with_root(
            UiRoot::new(
                UiRootKey::runtime("typography", "shared").unwrap(),
                UiLayer::Base,
                UiStyle::fill().with_align_items(UiAlign::Start),
            )
            .with_children(nodes),
        )
        .build()
        .unwrap();
    let frame = UiCompiler::new(bundled_font_face().unwrap(), Default::default())
        .unwrap()
        .compile(
            &authoring,
            UiEnvironment::new(
                UiSurfaceId::new(701).unwrap(),
                320.0,
                320.0,
                1.25,
                1,
                1,
                1,
                1,
            )
            .unwrap(),
            UiTheme::default(),
        )
        .unwrap();
    assert!(frame.diagnostics().is_empty(), "{:?}", frame.diagnostics());
    for (key, typography, original) in expected {
        let measured = frame
            .layouts()
            .iter()
            .find(|fact| {
                fact.key()
                    .is_some_and(|key_value| key_value.local_key() == Some(&key))
            })
            .unwrap()
            .rect();
        assert!((measured.size().height() - original.height() - 6.0).abs() < 0.001);
        let (rect, layout) = frame
            .paint()
            .iter()
            .find_map(|paint| match paint {
                UiPaintPrimitive::Text {
                    key: Some(key_value),
                    rect,
                    layout,
                    ..
                } if key_value.local_key() == Some(&key) => Some((rect, layout)),
                _ => None,
            })
            .unwrap();
        assert_eq!(layout.typography(), typography);
        assert_eq!(layout.lines(), original.lines());
        assert_eq!(layout.height(), original.height());
        assert!((rect.size().height() - original.height()).abs() < 0.001);
        let mut remaining = original.glyphs().iter();
        for painted in layout.glyphs() {
            remaining
                .find(|shaped| {
                    painted.x() == shaped.x()
                        && painted.y() == shaped.y()
                        && painted.key().face_id() == shaped.key().face_id()
                        && painted.key().glyph_id() == shaped.key().glyph_id()
                })
                .expect("paint must retain the original positioned glyph order");
            assert_eq!(
                painted.key().physical_size(),
                typography.logical_size() * 1.25
            );
        }
    }
}

#[test]
fn editing_decoration_follows_the_glyph_origin_clip_order_and_paint_budget() {
    let font = bundled_font_face().unwrap();
    let mut engine = TextEngine::new(font.clone(), TextLimits::default()).unwrap();
    let editor = TextEditor::new(&mut engine, "Relay", 14.0).unwrap();
    let segment = |x0, y0, x1, y1| TextRect { x0, y0, x1, y1 };
    let text = UiPreparedText::new(editor.paint_snapshot())
        .with_draw_offset(UiPoint::new(-5.0, 2.0))
        .with_editing_decoration(
            vec![segment(0.0, 0.0, 14.0, 13.0)],
            Some(segment(14.0, 0.0, 15.0, 14.0)),
            vec![
                segment(8.0, 0.0, 14.0, 13.0),
                segment(80.0, 0.0, 90.0, 13.0),
            ],
        );
    let field = UiNode::new(
        UiStyle::absolute(4.0, 3.0, 50.0, 23.0).with_padding(UiEdges::all(2.0).unwrap()),
    )
    .with_key(UiLocalKey::runtime("field", "pilot").unwrap())
    .with_prepared_text(text);
    let group =
        UiNode::new(UiStyle::absolute(10.0, 10.0, 34.0, 32.0).with_overflow(UiOverflow::Clip))
            .with_child(field);
    let root = UiRoot::new(
        UiRootKey::runtime("test", "editor").unwrap(),
        UiLayer::Base,
        UiStyle::fill(),
    )
    .with_child(group)
    .with_visual(nara_ui::kernel::UiVisual::role(UiColorRole::Panel));
    let snapshot = UiAuthoringSnapshotBuilder::new(1)
        .with_root(root)
        .build()
        .unwrap();
    let environment =
        UiEnvironment::new(UiSurfaceId::new(1).unwrap(), 100.0, 60.0, 1.0, 1, 1, 1, 1).unwrap();
    let theme = UiTheme::default();
    let mut compiler = UiCompiler::new(font.clone(), Default::default()).unwrap();
    let frame = compiler.compile(&snapshot, environment, theme).unwrap();
    let [_, selection, glyphs, underline, caret] = frame.paint() else {
        panic!("expected background, selection, glyphs, underline and caret");
    };
    assert!(matches!(glyphs, UiPaintPrimitive::Text { .. }));
    assert_eq!(glyphs.rect().origin(), UiPoint::new(11.0, 17.0));
    let text_clip = UiRect::from_origin_size(16.0, 15.0, 28.0, 19.0).unwrap();
    for primitive in [selection, glyphs, underline, caret] {
        assert_eq!(primitive.clip_rect(), Some(text_clip));
        assert_eq!(primitive.key(), glyphs.key());
    }
    let UiPaintPrimitive::Rect {
        brush: Some(UiResolvedBrush::Solid(color)),
        ..
    } = selection
    else {
        panic!("expected solid selection paint");
    };
    let [red, green, blue, alpha] = theme.palette().accent.components();
    assert_eq!(color.components(), [red, green, blue, alpha * 0.35]);
    assert_eq!(selection.rect().origin(), UiPoint::new(11.0, 17.0));
    assert_eq!(
        underline.rect(),
        UiRect::from_origin_size(19.0, 28.0, 6.0, 2.0).unwrap()
    );
    assert_eq!(caret.rect().origin(), UiPoint::new(25.0, 17.0));

    let limits = UiLimits::default().with_max_paint_primitives(4).unwrap();
    let mut bounded = UiCompiler::new(font, limits).unwrap();
    assert!(matches!(
        bounded.compile(&snapshot, environment, theme),
        Err(UiCompileError::LogicalPaintLimitExceeded {
            actual: 5,
            maximum: 4
        })
    ));
}
