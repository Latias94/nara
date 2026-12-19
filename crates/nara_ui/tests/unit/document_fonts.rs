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
                .map(|(id, _)| *id)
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
        fonts: [("fonts/builtin.ttf".into(), builtin)].into(),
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
        fonts: [("fonts/inter.ttf".into(), resource)].into(),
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
        assert!(doc.font(glyph.key.font_id).unwrap().data == expected);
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
