use nara_asset_formats::font::FontFace;
use nara_cook::font_subset::*;
use std::sync::Arc;
mod coverage;
#[cfg(feature = "web-export")]
mod project;
use nara_asset_formats::font::FontInstance;
use std::collections::BTreeSet;

fn latin() -> FontFace {
    FontFace::from_bytes(
        std::fs::read("../nara_ui/assets/FiraSans-Regular.ttf").unwrap(),
        0,
    )
    .unwrap()
}

fn run(text: &str) -> FontRunSpec {
    FontRunSpec {
        text: text.into(),
        ..Default::default()
    }
}

#[test]
fn ligatures_features_positions_and_subset_bytes_are_reproducible() {
    let faces = [latin()];
    let liga = |value| FontRunSpec {
        language: Some("en".into()),
        script: Some(*b"Latn"),
        direction: FontRunDirection::Ltr,
        features: vec![FontFeatureSetting {
            tag: *b"liga",
            value,
        }],
        ..run("office affluent fi fl")
    };
    let runs = [liga(1), liga(0), run("e\u{0301} a\u{0308} x\u{0301} AV")];
    let cook = || cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    let result = cook();
    let repeated = cook();
    let artifact = result.artifacts.values().next().unwrap();
    assert_eq!(result.runs, repeated.runs);
    assert!(result.runs[0].glyphs.len() < result.runs[1].glyphs.len());
    assert_eq!(result.runs[1].glyphs.len(), runs[1].text.len());
    assert!(
        result.runs[2]
            .glyphs
            .iter()
            .any(|g| g.x_offset != 0 || g.y_offset != 0)
    );
    assert!(
        result
            .runs
            .iter()
            .flat_map(|r| &r.glyphs)
            .all(|g| g.glyph_id != 0)
    );
    assert_eq!(
        artifact.subset_digest,
        repeated.artifacts.values().next().unwrap().subset_digest
    );
    assert_eq!(
        artifact.subset_digest,
        *blake3::hash(&artifact.subset_bytes).as_bytes()
    );
    assert_eq!(artifact.source_face_id, faces[0].id());
    assert_eq!(artifact.telemetry.corpus_runs, runs.len());
    assert!(artifact.telemetry.missing_scalars.is_empty());
    assert!(artifact.telemetry.subset_bytes < artifact.telemetry.original_bytes);
    assert!(artifact.glyph_remap.iter().any(|(a, b)| a != b));
    verify_subset_shaping_parity(&faces, &runs, &result.runs, &result.artifacts).unwrap();
}

#[test]
fn fallback_keeps_byte_clusters_marks_and_sparse_stack_indices() {
    let cjk =
        FontFace::from_slice(include_bytes!("../../fixtures/NotoSansSC-Callsign.otf"), 0).unwrap();
    let faces = [latin(), cjk];
    let runs = [
        run("A航B星"),
        run("航\u{301}"),
        run("\u{10ffff}A"),
        run("B\u{10fffe}\u{10ffff}"),
    ];
    let cooked = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    let mixed = &cooked.runs[0].glyphs;
    assert!(mixed.iter().all(|g| g.glyph_id != 0));
    assert_eq!(
        mixed
            .iter()
            .map(|g| (g.face_index, g.cluster))
            .collect::<Vec<_>>(),
        [(0, 0), (1, 1), (0, 4), (1, 5)]
    );
    assert!(
        cooked.runs[1]
            .glyphs
            .iter()
            .all(|g| g.face_index == 1 && g.cluster == 0)
    );
    assert_eq!(cooked.runs[1].unrendered_clusters, [0]);
    let fallback = cooked.artifacts.values().last().unwrap();
    assert_eq!(fallback.telemetry.fallback_selections, 3);
    assert_eq!(
        *fallback.telemetry.missing_scalars,
        ['\u{10fffe}', '\u{10ffff}']
    );
    let sparse = cook_font_subsets(&faces, &[run("航")], Default::default()).unwrap();
    assert_eq!(sparse.artifacts.len(), 1);
    assert_eq!(sparse.runs[0].glyphs[0].face_index, 1);
}

#[test]
fn joining_forms_are_shaped_in_visual_order() {
    // A five-glyph fixture with one nominal beh and three GSUB forms (init, medi, fina).
    let faces = [FontFace::from_slice(include_bytes!("../../fixtures/joining.ttf"), 0).unwrap()];
    let spec = FontRunSpec {
        language: Some("ar".into()),
        script: Some(*b"Arab"),
        ..run("ببب")
    };
    let explicit = FontRunSpec {
        direction: FontRunDirection::Rtl,
        ..spec.clone()
    };
    let result = cook_font_subsets(&faces, &[spec, explicit], Default::default()).unwrap();
    for record in result.runs {
        assert_eq!(
            record
                .glyphs
                .iter()
                .map(|g| (g.glyph_id, g.cluster))
                .collect::<Vec<_>>(),
            [(4, 4), (3, 2), (2, 0)]
        );
    }
}

#[test]
fn variable_instances_survive_and_invalid_axes_fail() {
    let faces = [FontFace::from_bytes(
        std::fs::read("../nara_ui/assets/fret-ui-app/fonts/InterVariable.ttf").unwrap(),
        0,
    )
    .unwrap()];
    let weight = |value| FontRunSpec {
        variations: vec![(*b"wght", value)],
        ..run("Advance")
    };
    let runs = [weight(200.), weight(850.)];
    let cooked = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    assert_eq!(cooked.artifacts.len(), 2);
    let cjk =
        FontFace::from_slice(include_bytes!("../../fixtures/NotoSansSC-Callsign.otf"), 0).unwrap();
    let fallback_only = FontRunSpec {
        text: "航".into(),
        ..weight(600.)
    };
    let mixed = cook_font_subsets(
        &[faces[0].clone(), cjk],
        &[fallback_only],
        Default::default(),
    )
    .unwrap();
    assert_eq!(mixed.artifacts.len(), 1);
    assert_eq!(mixed.runs[0].glyphs[0].face_index, 1);
    assert_ne!(
        cooked.runs[0].glyphs[0].x_advance,
        cooked.runs[1].glyphs[0].x_advance
    );
    for run in runs {
        let id = FontInstance::new(faces[0].clone(), run.variations)
            .unwrap()
            .id();
        assert_eq!(cooked.artifacts[&(0, id)].instance_id, id);
    }
    let mut duplicate = weight(400.);
    duplicate.variations.push((*b"wght", 600.));
    for spec in [
        weight(f32::NAN),
        weight(f32::INFINITY),
        weight(9999.),
        duplicate,
    ] {
        assert!(matches!(
            cook_font_subsets(&faces, &[spec], Default::default()),
            Err(FontSubsetError::InvalidVariation { .. })
        ));
    }
    assert!(matches!(
        shape_font_corpus(&[], &[]),
        Err(FontSubsetError::EmptyFaceStack)
    ));
}

#[test]
fn parity_rejects_omitted_glyphs_and_each_changed_placement_field() {
    let faces = [latin()];
    let runs = [run("office")];
    let mut records = shape_font_corpus(&faces, &runs).unwrap();
    let partial = cook_font_subsets(&faces, &[run("abc")], Default::default()).unwrap();
    let failed = |records: &[ShapedRunRecord], artifacts: &FontSubsets| {
        assert!(matches!(
            verify_subset_shaping_parity(&faces, &runs, records, artifacts),
            Err(FontSubsetError::ParityMismatch { run_index: 0, .. })
        ))
    };
    failed(&records, &partial.artifacts);
    let complete = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    let original = records[0].glyphs[0];
    for changed in [
        ShapedGlyphPlacement {
            face_index: 1,
            ..original
        },
        ShapedGlyphPlacement {
            glyph_id: 0,
            ..original
        },
        ShapedGlyphPlacement {
            cluster: 1,
            ..original
        },
        ShapedGlyphPlacement {
            x_advance: original.x_advance + 1,
            ..original
        },
        ShapedGlyphPlacement {
            y_advance: 1,
            ..original
        },
        ShapedGlyphPlacement {
            x_offset: 1,
            ..original
        },
        ShapedGlyphPlacement {
            y_offset: 1,
            ..original
        },
    ] {
        records[0].glyphs[0] = changed;
        failed(&records, &complete.artifacts);
    }
    let mut candidates = complete.artifacts;
    candidates.values_mut().next().unwrap().subset_bytes = Arc::from([0u8; 16]);
    assert!(matches!(
        verify_subset_shaping_parity(&faces, &runs, &complete.runs, &candidates),
        Err(FontSubsetError::InvalidSubsetOutput { face_index: 0 })
    ));
}

#[test]
fn settings_digest_covers_every_policy_and_retention_is_applied() {
    let options: BTreeSet<_> = (0..8)
        .map(|bits| {
            FontSubsetSettings {
                limits: Default::default(),
                retain_glyph_ids: bits & 1 != 0,
                drop_hints: bits & 2 != 0,
                keep_layout_closure: bits & 4 != 0,
            }
            .settings_digest()
        })
        .collect();
    assert_eq!(options.len(), 8);
    let settings = FontSubsetSettings {
        limits: Default::default(),
        retain_glyph_ids: true,
        drop_hints: true,
        keep_layout_closure: false,
    };
    let result = cook_font_subsets(&[latin()], &[run("abc")], settings).unwrap();
    let artifact = result.artifacts.values().next().unwrap();
    assert_eq!(artifact.settings_digest, settings.settings_digest());
    assert!(artifact.glyph_remap.iter().all(|(a, b)| a == b));
}

#[path = "font_admission.rs"]
mod admission;
