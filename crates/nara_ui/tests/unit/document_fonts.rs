use super::*;
use crate::{FontFace, FontFaceError, Ui};

#[test]
fn font_admission_distinguishes_bad_indices_missing_names_and_malformed_tables() {
    use FontFaceError::{FaceIndexOutOfBounds, Malformed, MissingFamilyName};

    assert_eq!(
        FontFace::validate_bytes(frame::FIRA_SANS, 1),
        Err(FaceIndexOutOfBounds {
            requested: 1,
            faces: 1
        })
    );
    let mut collection = b"ttcf\0\x01\0\0\0\0\0\x02".to_vec();
    assert_eq!(FontFace::validate_bytes(&collection, 2), Err(Malformed));
    collection.extend_from_slice(&[0; 8]);
    assert_eq!(
        FontFace::validate_bytes(&collection, 2),
        Err(FaceIndexOutOfBounds {
            requested: 2,
            faces: 2
        })
    );

    for (tag, error) in [
        (b"name", MissingFamilyName),
        (b"cmap", Malformed),
        (b"head", Malformed),
        (b"hhea", Malformed),
        (b"maxp", Malformed),
    ] {
        let mut font = frame::FIRA_SANS.to_vec();
        let record = font[12..]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .find(|r| &r[..4] == tag)
            .unwrap();
        record[12..16].fill(0); // Truncate just this table in the SFNT directory.
        assert_eq!(FontFace::validate_bytes(&font, 0), Err(error), "{tag:?}");
    }
}

#[test]
fn global_and_document_font_ids_survive_ten_remounts_and_snapshots() {
    let mut ui = Ui::default();
    let mut document =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let local = FontFace::from_bytes(frame::FIRA_SANS.to_vec(), 0).unwrap();
    let global = FontFace::from_bytes(
        include_bytes!("../../assets/fret-ui-app/fonts/JetBrainsMonoVariable.ttf").to_vec(),
        0,
    )
    .unwrap();
    document.register_font_face(&local);
    document.register_font(Blob::new(local.shared_bytes()));
    ui.register_fallback_font(global.clone());
    let expected = [local.id(), global.id()];
    for _ in 0..10 {
        let id = ui.mount_overlay(document);
        document = ui.unmount(id).unwrap();
        for doc in [&document, &document.detached().unwrap()] {
            let ids: Vec<_> = doc
                .inner
                .registered_fonts
                .iter()
                .map(|(id, ..)| *id)
                .collect();
            assert_eq!(ids, expected);
        }
    }
}

#[test]
fn builtin_fira_is_installed_only_once_across_all_registration_paths() {
    use fret_core::text::GenericFamily;

    let mut document =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let builtin = FontFace::from_bytes(frame::FIRA_SANS.to_vec(), 0).unwrap();
    document.register_font_face(&builtin);
    document.register_font(Blob::new(builtin.shared_bytes()));
    document.replace_resources(Arc::new(UiResources {
        static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
            fonts: [("fonts/builtin.ttf".into(), builtin)].into(),
            ..Default::default()
        }),
        ..Default::default()
    }));

    for doc in [&document, &document.detached().unwrap()] {
        let mut fonts = doc.inner.text.font_collection().clone();
        let families: Vec<_> = fonts.generic_families(GenericFamily::SansSerif).collect();
        assert_eq!(families.len(), 1);
        assert_eq!(fonts.family(families[0]).unwrap().fonts().len(), 1);
        assert_eq!(doc.inner.registered_fonts.len(), 1);
    }
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn overlapping_font_fallback_and_measurement_match_live_and_detached() {
    use crate::test_support::metrics;
    use fret_core::{
        layout::{AvailableSpace, Direction, Length},
        text::TextStyle,
    };

    // Both test faces cover U+203D, which is absent from the builtin face.
    const TEXT: &str = "‽";
    const INTER: &[u8] = include_bytes!("../../assets/fret-ui-app/fonts/InterVariable.ttf");
    const MONO: &[u8] = include_bytes!("../../assets/fret-ui-app/fonts/JetBrainsMonoVariable.ttf");
    let blueprint = crate::parse_blueprint(
        r#"@fret(1)
export component Hud() {
    text("‽", key: "probe", font_size: 36px)
}"#,
    )
    .unwrap();
    let mut document = UiDocument::new(blueprint, "Hud").unwrap();
    let resource = FontFace::from_bytes(INTER.to_vec(), 0).unwrap();
    let explicit = FontFace::from_bytes(MONO.to_vec(), 0).unwrap();
    let resources = Arc::new(UiResources {
        static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
            fonts: [("fonts/inter.ttf".into(), resource)].into(),
            ..Default::default()
        }),
        ..Default::default()
    });
    document.replace_resources(Arc::clone(&resources));
    document.register_font_face(&explicit);

    let measure = |doc: &mut UiDocument, expected: &[u8]| {
        doc.prepare(metrics(), 1.0, 0.0).unwrap();
        let [glyph] = doc.draw_list().glyphs() else {
            panic!("expected one shaped glyph")
        };
        assert_ne!(glyph.key.glyph_id, 0);
        assert!(doc.font(glyph.key.font_id).unwrap().data() == expected);
        let tree = &doc.inner.tree;
        let node = tree.find_by_key(doc.root(), "probe").unwrap();
        let style = TextStyle::default().with(|style| style.font_size = Length::Px(36.0));
        doc.inner.text.measure_intrinsic(
            (tree.id(), node),
            TEXT,
            style.resolve(Direction::Ltr, None, 16.0),
            AvailableSpace::MaxContent,
            1.0,
        )
    };
    let live = measure(&mut document, INTER);
    assert_eq!(measure(&mut document.detached().unwrap(), INTER), live);

    document.replace_resources(Arc::new(UiResources::default()));
    let explicit_only = measure(&mut document, MONO);
    assert_ne!(explicit_only.0, live.0);
    assert_eq!(
        measure(&mut document.detached().unwrap(), MONO),
        explicit_only
    );
    document.replace_resources(resources);
    assert_eq!(measure(&mut document, INTER), live);
}

const INTER_FACE: &[u8] = include_bytes!("../../assets/fret-ui-app/fonts/InterVariable.ttf");
const MONO_FACE: &[u8] = include_bytes!("../../assets/fret-ui-app/fonts/JetBrainsMonoVariable.ttf");

// Rebase the two SFNT directories to offsets from the start of the collection.
fn test_collection() -> Arc<Vec<u8>> {
    let mut bytes = b"ttcf\0\x01\0\0\0\0\0\x02".to_vec();
    bytes.resize(20, 0);
    for (slot, face) in [(12, INTER_FACE), (16, MONO_FACE)] {
        let base = bytes.len();
        bytes[slot..slot + 4].copy_from_slice(&(base as u32).to_be_bytes());
        bytes.extend_from_slice(face);
        let count = u16::from_be_bytes([face[4], face[5]]) as usize;
        for record in bytes[base + 12..]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .take(count)
        {
            let offset = u32::from_be_bytes(record[8..12].try_into().unwrap());
            record[8..12].copy_from_slice(&(offset + base as u32).to_be_bytes());
        }
        bytes.resize(bytes.len().next_multiple_of(4), 0);
    }
    Arc::new(bytes)
}

#[test]
fn ttc_faces_are_selected_individually_and_deduplicated_across_generic_stacks() {
    use fret_core::text::GenericFamily::*;
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let bytes = test_collection();
    let first = FontFace::from_shared_bytes(bytes.clone(), 0).unwrap();
    let second = FontFace::from_shared_bytes(bytes, 1).unwrap();
    doc.register_font_face(&second);
    let scope = doc.inner.text.font_scope();
    let mut fonts = doc.inner.text.font_collection().clone();
    assert!(fonts.family_id(second.family_name()).is_some());
    assert!(fonts.family_id(first.family_name()).is_none());
    doc.register_font_face(&second);
    assert_eq!(scope, doc.inner.text.font_scope());
    doc.register_font_face(&first);
    assert_ne!(scope, doc.inner.text.font_scope());
    let both = doc.inner.text.font_scope();
    doc.register_font(Blob::new(first.shared_bytes()));
    assert_eq!(both, doc.inner.text.font_scope());
    doc.replace_resources(Arc::new(UiResources {
        static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
            fonts: [("pair.ttc".into(), first.clone())].into(),
            ..Default::default()
        }),
        ..Default::default()
    }));
    for document in [&doc, &doc.detached().unwrap()] {
        let mut fonts = document.inner.text.font_collection().clone();
        let mono = fonts.family_id(second.family_name()).unwrap();
        for generic in [Monospace, UiMonospace] {
            assert_eq!(fonts.generic_families(generic).next(), Some(mono));
        }
        for face in [&first, &second] {
            let id = fonts.family_id(face.family_name()).unwrap();
            assert_eq!(fonts.family(id).unwrap().fonts().len(), 1);
            for generic in [SansSerif, SystemUi, UiSansSerif, Monospace, UiMonospace] {
                assert_eq!(
                    fonts.generic_families(generic).filter(|f| *f == id).count(),
                    1
                );
            }
            assert!(!fonts.generic_families(Emoji).any(|f| f == id));
        }
    }
}

#[test]
fn color_table_routes_an_explicit_face_to_emoji() {
    use fret_core::text::GenericFamily;
    // Replace two optional layout tables with COLR v0 (one layer) and CPAL v0 (one color).
    let mut bytes = INTER_FACE.to_vec();
    let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    let directory_len = 12 + count * 16;
    let (directory, payload) = bytes.split_at_mut(directory_len);
    let records = directory[12..].as_chunks_mut::<16>().0;
    for (old, new, data) in [
        (
            b"GPOS",
            b"COLR",
            &[0u16, 1, 0, 14, 0, 20, 1, 1, 0, 1, 2, 0][..],
        ),
        (b"GSUB", b"CPAL", &[0u16, 1, 1, 1, 0, 14, 0, 0, 0xffff][..]),
    ] {
        let record = records.iter_mut().find(|r| &r[..4] == old).unwrap();
        let start = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize - directory_len;
        for (slot, word) in payload[start..].as_chunks_mut::<2>().0.iter_mut().zip(data) {
            slot.copy_from_slice(&word.to_be_bytes());
        }
        record[..4].copy_from_slice(new);
        record[12..].copy_from_slice(&((data.len() * 2) as u32).to_be_bytes());
    }
    records.sort_by_key(|r| [r[0], r[1], r[2], r[3]]);
    let face = FontFace::from_bytes(bytes, 0).unwrap();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    doc.register_font_face(&face);
    let mut fonts = doc.inner.text.font_collection().clone();
    let id = fonts.family_id(face.family_name()).unwrap();
    assert_eq!(
        fonts
            .generic_families(GenericFamily::Emoji)
            .collect::<Vec<_>>(),
        [id]
    );
}

#[test]
fn language_reorders_in_place_and_restores_all_regional_defaults() {
    use crate::{CjkLocale::*, UiLanguageProfile};
    use fret_core::text::GenericFamily;
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/overlay_text.fretb"), "Hud").unwrap();
    let mono = FontFace::from_bytes(MONO_FACE.to_vec(), 0).unwrap();
    let inter = FontFace::from_bytes(INTER_FACE.to_vec(), 0).unwrap();
    doc.register_font_face(&mono);
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    let original = doc.draw_list().cache_key();
    let profile = UiLanguageProfile::new("ja")
        .font_family(inter.family_name())
        .fallback_font(mono.family_name())
        .cjk_fallback_fonts(Ja, [mono.family_name()])
        .cjk_fallback_fonts(ZhHans, [inter.family_name(), mono.family_name()]);
    doc.set_language_profile(profile).unwrap();
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    assert_ne!(original, doc.draw_list().cache_key());
    assert_eq!(
        doc.draw_list().font_scope().namespace(),
        original.font_scope().namespace()
    );
    let glyph = doc.draw_list().glyphs()[0];
    assert!(doc.font(glyph.key.font_id).unwrap().data() == MONO_FACE);
    doc.replace_resources(Arc::new(UiResources {
        static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
            fonts: [("inter.ttf".into(), inter.clone())].into(),
            ..Default::default()
        }),
        ..Default::default()
    }));
    for document in [&mut doc.detached().unwrap(), &mut doc] {
        let text = &mut document.inner.text;
        let mut fonts = text.font_collection().clone();
        let baseline = fonts
            .generic_families(GenericFamily::UiSansSerif)
            .collect::<Vec<_>>();
        assert_eq!(
            text.default_fallback_families().collect::<Vec<_>>(),
            [inter.family_name(), mono.family_name()]
        );
        assert_eq!(
            fonts
                .generic_families(GenericFamily::SansSerif)
                .collect::<Vec<_>>(),
            baseline
        );
        assert_eq!(
            text.fallback_families(Ja).collect::<Vec<_>>(),
            [mono.family_name()]
        );
        assert_eq!(
            text.fallback_families(ZhHans).collect::<Vec<_>>(),
            [inter.family_name(), mono.family_name()]
        );
        let namespace = text.font_namespace();
        document
            .set_language_profile(
                UiLanguageProfile::new("ko")
                    .cjk_fallback_fonts(Ko, [mono.family_name()])
                    .cjk_fallback_fonts(ZhHant, [inter.family_name()]),
            )
            .unwrap();
        let text = &mut document.inner.text;
        assert_eq!(text.font_namespace(), namespace);
        assert_eq!(text.fallback_families(Ja).len(), 0);
        assert_eq!(text.fallback_families(ZhHans).len(), 0);
        assert_eq!(text.fallback_families(Ko).next(), Some(mono.family_name()));
        assert_eq!(
            text.fallback_families(ZhHant).next(),
            Some(inter.family_name())
        );
        assert_eq!(
            text.font_collection()
                .clone()
                .generic_families(GenericFamily::SansSerif)
                .collect::<Vec<_>>(),
            baseline
        );
        document
            .set_language_profile(UiLanguageProfile::new("en"))
            .unwrap();
        for locale in [Ja, Ko, ZhHans, ZhHant] {
            assert_eq!(document.inner.text.fallback_families(locale).len(), 0);
        }
        let scope = document.inner.text.font_scope();
        document
            .set_language_profile(UiLanguageProfile::new("fr"))
            .unwrap();
        assert_eq!(document.inner.text.font_scope(), scope);
    }
}

#[cfg(feature = "fret-source")]
#[test]
fn preferred_families_shape_all_ui_generics_and_fixed_pitch_leads_monospace() {
    use crate::{CjkLocale, UiLanguageProfile};
    let mono = FontFace::from_bytes(MONO_FACE.to_vec(), 0).unwrap();
    let inter = FontFace::from_bytes(INTER_FACE.to_vec(), 0).unwrap();
    for stack in [
        "sans-serif",
        "system-ui",
        "ui-sans-serif",
        "monospace",
        "ui-monospace",
    ] {
        let blueprint = crate::parse_blueprint(
            r#"@fret(1)
export component Hud() { text("ABC", key: "probe", font_size: 20px) }"#,
        )
        .unwrap();
        let mut doc = UiDocument::new(blueprint, "Hud").unwrap();
        let node = doc.tree().find_by_key(doc.root(), "probe").unwrap();
        let mut style = doc.tree().text_style(node).cloned().unwrap_or_default();
        style.font_family = stack.into();
        doc.inner
            .tree
            .node_mut(node)
            .unwrap()
            .set_text_style(Some(style))
            .unwrap();
        doc.set_language_profile(
            UiLanguageProfile::new("en")
                .font_family(inter.family_name())
                .cjk_fallback_fonts(CjkLocale::Ja, [mono.family_name()]),
        )
        .unwrap();
        doc.register_font_face(&inter);
        doc.register_font_face(&mono);
        doc.prepare_for_inspection(320., 160., 1.).unwrap();
        let expected = if stack.contains("monospace") {
            MONO_FACE
        } else {
            INTER_FACE
        };
        let id = doc.draw_list().glyphs()[0].key.font_id;
        assert!(doc.font(id).unwrap().data() == expected, "{stack}");
        #[cfg(feature = "ui-inspect")]
        {
            let mut cache = doc.inspection_text_cache();
            assert_eq!(
                cache.default_fallback_families().collect::<Vec<_>>(),
                [inter.family_name()]
            );
            assert_eq!(
                cache.fallback_families(CjkLocale::Ja).collect::<Vec<_>>(),
                [mono.family_name()]
            );
        }
    }
}

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
impl UiDocument {
    pub(crate) fn test_draw_list_mut(&mut self) -> &mut fret_render::DrawList {
        &mut self.inner.draw_list
    }
}
