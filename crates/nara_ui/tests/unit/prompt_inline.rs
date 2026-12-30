use crate::{PromptCatalog, UiDocument};
use fret_core::text::{RichInlineBinding, RichTokenVisual};
use nara_input::*;
#[test]
fn family_convention_localization_and_rebind_replace_explicit_label() {
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    let mut maps = ActionMaps::default();
    let mut builder = ActionMapBuilder::gameplay();
    builder.default_navigation().unwrap();
    maps.set_primary(builder.build().unwrap()).unwrap();
    let seat = InputSeatId::PRIMARY;
    let active = ActiveInputDevice::default();
    let mut catalog = PromptCatalog::default();
    let mut check =
        |maps: &ActionMaps, catalog: &PromptCatalog, family, action: &str, expected: &str| {
            let content = catalog
                .resolve(
                    &PromptResolver::new(maps, &active),
                    BindingQuery::new(seat, &ActionContext::navigation(), action),
                    Some(family),
                    "Press ",
                    "!",
                )
                .unwrap();
            let label = format!("Press {expected}!");
            assert_eq!(content.accessible_text(), label);
            doc.set_prompt(node, content).unwrap();
            assert_eq!(
                doc.tree()
                    .authored_semantics(node)
                    .unwrap()
                    .label
                    .as_deref(),
                Some(label.as_str())
            );
            assert_eq!(
                doc.tree().semantic_node(node).unwrap().label.as_deref(),
                Some(label.as_str())
            );
            let paints = doc
                .tree()
                .text_style(node)
                .unwrap()
                .inline_token_paints
                .as_ref()
                .unwrap();
            assert!(
                matches!(&paints[0].visual,RichTokenVisual::Keycap{caption,..} if caption==expected)
            );
        };
    use PromptFamily::*;
    for (family, alt) in [(Xbox, "A"), (PlayStation, "Cross"), (Nintendo, "B")] {
        check(&maps, &catalog, family, "ui.confirm", alt);
    }
    maps.set_confirm_convention(seat, ConfirmConvention::EastConfirm)
        .unwrap();
    check(&maps, &catalog, Nintendo, "ui.confirm", "A");
    catalog.register(
        PromptPart::GamepadButton {
            family: Nintendo,
            button: GamepadButton::East,
        },
        RichInlineBinding::new(
            [24., 24.],
            "決定",
            RichTokenVisual::Keycap {
                caption: "決定".into(),
                fill: fret_render::Color::BLACK,
                ink: fret_render::Color::WHITE,
            },
        )
        .unwrap(),
    );
    check(&maps, &catalog, Nintendo, "ui.confirm", "決定");
    let mut profiles = DeviceCalibrations::default();
    let mut edit = InputSettingsModel::from_seat(seat, &maps, &profiles).unwrap();
    edit.begin_rebind_by_id(&BindingId::new("ui.nav_up.keyboard.primary").unwrap())
        .unwrap();
    assert_eq!(
        edit.feed_input(InputBinding::Key(KeyCode::KeyU)),
        RebindResult::Applied
    );
    edit.apply(&mut maps, &mut profiles).unwrap();
    check(&maps, &catalog, KeyboardMouse, "ui.nav_up", "KeyU");
}

#[test]
fn sprite_hold_updates_paint_without_changing_accessible_content() {
    use fret_core::text::HoldAction;
    use fret_render::{Color, TextureId};
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    let mut catalog = PromptCatalog::default();
    let part = PromptPart::GamepadButton {
        family: PromptFamily::Xbox,
        button: GamepadButton::South,
    };
    catalog.register(
        part,
        RichInlineBinding::new(
            [16., 16.],
            "A",
            RichTokenVisual::Sprite {
                texture: TextureId(1),
                uv: Default::default(),
                tint: Color::WHITE,
                mirror: Default::default(),
                hold: None,
            },
        )
        .unwrap(),
    );
    let prompt = ResolvedPrompt {
        revision: Default::default(),
        family: PromptFamily::Xbox,
        parts: vec![part],
        alternatives: vec![],
    };
    doc.set_prompt(node, catalog.assemble(&prompt, "Hold ", "").unwrap())
        .unwrap();
    let hold = HoldAction {
        texture: TextureId(2),
        uv: Default::default(),
        tint: Color::WHITE,
        progress: 0.7,
    };
    assert!(doc.set_prompt_hold(node, 0, Some(hold)));
    assert!(!doc.set_prompt_hold(node, 0, Some(hold)));
    assert_eq!(
        doc.tree()
            .authored_semantics(node)
            .unwrap()
            .label
            .as_deref(),
        Some("Hold A")
    );
}

#[test]
fn keycap_height_scales_only_generated_bindings() {
    let mut catalog = PromptCatalog::default();
    let size = |catalog: &PromptCatalog| {
        catalog
            .binding(PromptPart::Unbound)
            .unwrap()
            .token(0)
            .size()
    };
    assert_eq!(catalog.keycap_height(), 24.);
    assert_eq!(size(&catalog), [82., 24.]);
    assert_eq!(size(&catalog.clone().with_keycap_height(12.)), [41., 12.]);
    let binding = catalog.binding(PromptPart::Unbound).unwrap();
    catalog.register(PromptPart::Unbound, binding);
    catalog.set_keycap_height(36.);
    assert_eq!(size(&catalog), [82., 24.]);
    assert_eq!(
        catalog
            .binding(PromptPart::Separator)
            .unwrap()
            .token(0)
            .size(),
        [33., 36.]
    );
    for (font, height) in [(1., 12.), (14., 19.), (100., 64.)] {
        assert_eq!(
            PromptCatalog::default()
                .with_font_size(font)
                .keycap_height(),
            height
        );
    }
}

#[test]
fn invalid_sizing_preserves_the_catalog_and_extremes_keep_finite_keycaps() {
    let mut catalog = PromptCatalog::default().with_keycap_height(32.);
    for size in [0., -10., f32::NAN, f32::INFINITY] {
        catalog.set_keycap_height(size);
        assert_eq!(catalog.clone().with_font_size(size).keycap_height(), 32.);
    }
    for (input, height, font_height) in [(f32::MAX, 1024., 64.), (f32::from_bits(1), 1., 12.)] {
        catalog.set_keycap_height(input);
        let [width, actual] = catalog
            .binding(PromptPart::Unbound)
            .unwrap()
            .token(0)
            .size();
        assert!(width.is_finite() && width > 0.);
        assert_eq!(height, actual);
        assert_eq!(
            catalog.clone().with_font_size(input).keycap_height(),
            font_height
        );
    }
}
