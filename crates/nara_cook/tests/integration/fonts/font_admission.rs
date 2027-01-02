use super::*;

fn variable(name: &str) -> FontFace {
    FontFace::from_bytes(
        std::fs::read(format!(
            "../nara_ui/assets/fret-ui-app/fonts/{name}Variable.ttf"
        ))
        .unwrap(),
        0,
    )
    .unwrap()
}

#[test]
fn whole_clusters_choose_the_first_complete_face_and_report_missing_bases() {
    let faces = [latin(), variable("Inter")];
    let runs = [
        run("x\u{315}"),
        run("x\u{301}\u{315}"),
        run("a\u{10ffff}\u{315}"),
    ];
    let cooked = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    for record in &cooked.runs[..2] {
        assert!(record.unrendered_clusters.is_empty());
        assert!(
            record
                .glyphs
                .iter()
                .all(|g| g.face_index == 1 && g.glyph_id != 0 && g.cluster == 0)
        );
    }
    assert_eq!(cooked.runs[2].unrendered_clusters, [1]);
    let mut missing = cooked
        .artifacts
        .values()
        .map(|a| &a.telemetry.missing_scalars);
    assert!(Arc::ptr_eq(
        missing.next().unwrap(),
        missing.next().unwrap()
    ));
}

#[test]
fn variation_sequences_and_joined_emoji_require_presentation_support() {
    let faces = [
        FontFace::from_slice(include_bytes!("../../fixtures/nominal.ttf"), 0).unwrap(),
        FontFace::from_slice(include_bytes!("../../fixtures/sequences.ttf"), 0).unwrap(),
    ];
    let runs = [
        run("❤\u{fe0f}"),
        run("航\u{e0100}"),
        run("👩\u{200d}💻"),
        run("👩🏽"),
        run("👩\u{200c}💻"),
    ];
    let cooked = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    for (record, gid) in cooked.runs.iter().zip([10, 10, 8, 9]) {
        assert!(record.unrendered_clusters.is_empty(), "{record:?}");
        assert_eq!(
            record
                .glyphs
                .iter()
                .map(|g| (g.face_index, g.glyph_id))
                .collect::<Vec<_>>(),
            [(1, gid)]
        );
    }
    assert_eq!(
        cooked.runs[4]
            .glyphs
            .iter()
            .map(|g| (g.face_index, g.glyph_id))
            .collect::<Vec<_>>(),
        [(0, 2), (0, 3)]
    );
    let hearts = shape_font_corpus(&faces, &[run("❤\u{200d}❤")]).unwrap();
    assert_eq!(hearts[0].unrendered_clusters, [0]);
    for record in shape_font_corpus(&faces[..1], &runs[..4]).unwrap() {
        assert_eq!(record.unrendered_clusters, [0]);
    }
}

#[test]
fn arabic_joining_respects_zwnj_and_rtl_fallback() {
    let faces = [
        latin(),
        FontFace::from_slice(include_bytes!("../../fixtures/joining.ttf"), 0).unwrap(),
    ];
    let runs = [run("ببب"), run("ب\u{200c}ب"), run("ببA")];
    let cooked = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    let ids = |i: usize| {
        cooked.runs[i]
            .glyphs
            .iter()
            .map(|g| (g.face_index, g.glyph_id))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(0), [(1, 4), (1, 3), (1, 2)]);
    assert_eq!(ids(1), [(1, 1), (1, 1)]);
    assert_eq!(ids(2)[0].0, 0);
}

#[test]
fn selected_axis_range_and_cook_caps_are_enforced() {
    let faces = [variable("JetBrainsMono"), variable("Inter")];
    let heavy = FontRunSpec {
        variations: vec![(*b"wght", 850.)],
        ..run("A")
    };
    assert!(matches!(
        cook_font_subsets(&faces, &[heavy], Default::default()),
        Err(FontSubsetError::InvalidVariation { .. })
    ));
    for limits in [
        FontSubsetLimits {
            max_corpus_bytes: 1,
            ..Default::default()
        },
        FontSubsetLimits {
            max_runs: 0,
            ..Default::default()
        },
        FontSubsetLimits {
            max_instances: 1,
            ..Default::default()
        },
        FontSubsetLimits {
            max_output_bytes: 1,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            cook_font_subsets(
                &faces,
                &[run("AB")],
                FontSubsetSettings {
                    limits,
                    ..Default::default()
                }
            ),
            Err(FontSubsetError::LimitExceeded { .. })
        ));
    }
}

fn table_record<'a>(bytes: &'a mut [u8], tag: &[u8; 4]) -> &'a mut [u8] {
    let n = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    bytes[12..]
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .take(n)
        .find(|r| &r[..4] == tag)
        .unwrap()
}

#[test]
fn out_of_bounds_cmap_is_rejected_before_planning() {
    let mut bytes = include_bytes!("../../fixtures/joining.ttf").to_vec();
    let offset = |b: &[u8]| u32::from_be_bytes(b[8..12].try_into().unwrap()) as usize;
    let start = offset(table_record(&mut bytes, b"cmap"));
    let sub = start + offset(&bytes[start..]);
    let fmt = &mut bytes[sub..];
    let delta = 16 + 2 * u16::from_be_bytes([fmt[6], fmt[7]]) as usize;
    fmt[delta..delta + 2].fill(0);
    let face = FontFace::from_bytes(bytes, 0).unwrap();
    assert!(matches!(
        cook_font_subsets(&[face], &[run("ب")], Default::default()),
        Err(FontSubsetError::InvalidSource { .. })
    ));
}

#[test]
fn monospace_candidates_cannot_spoof_notdef_remaps_digest_or_variable_geometry() {
    let faces = [variable("JetBrainsMono")];
    let runs = [FontRunSpec {
        variations: vec![(*b"wght", 700.)],
        ..run("ABC")
    }];
    let mut cooked = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    let a = cooked.runs[0].glyphs[0].glyph_id;
    let b = cooked.runs[0].glyphs[1].glyph_id;
    let check = |artifacts: &FontSubsets| {
        verify_subset_shaping_parity(&faces, &runs, &cooked.runs, artifacts).unwrap_err()
    };
    // Omit A and forge its mapping to the equal-advance .notdef glyph.
    let mut partial = cook_font_subsets(
        &faces,
        &[FontRunSpec {
            text: "BC".into(),
            ..runs[0].clone()
        }],
        Default::default(),
    )
    .unwrap();
    partial
        .artifacts
        .values_mut()
        .next()
        .unwrap()
        .glyph_remap
        .insert(a, 0);
    assert!(
        matches!(check(&partial.artifacts),FontSubsetError::ParityMismatch{detail,..} if detail.contains("remapping"))
    );
    let map = cooked
        .artifacts
        .values()
        .next()
        .unwrap()
        .glyph_remap
        .clone();
    for (old, new) in [(a, 0), (a, map[&b]), (a, u32::MAX), (u32::MAX, 1), (0, 1)] {
        let artifact = cooked.artifacts.values_mut().next().unwrap();
        artifact.glyph_remap = map.clone();
        artifact.glyph_remap.insert(old, new);
        assert!(matches!(
            check(&cooked.artifacts),
            FontSubsetError::ParityMismatch { .. }
        ));
    }
    let artifact = cooked.artifacts.values_mut().next().unwrap();
    artifact.glyph_remap = map.clone();
    artifact.glyph_remap.insert(a, map[&b]);
    artifact.glyph_remap.insert(b, map[&a]);
    assert!(
        matches!(check(&cooked.artifacts),FontSubsetError::ParityMismatch{detail,..} if detail.contains("geometry"))
    );
    let artifact = cooked.artifacts.values_mut().next().unwrap();
    artifact.glyph_remap = map;
    artifact.subset_digest[0] ^= 1;
    assert!(matches!(
        check(&cooked.artifacts),
        FontSubsetError::InvalidSubsetOutput { .. }
    ));
    let artifact = cooked.artifacts.values_mut().next().unwrap();
    table_record(Arc::make_mut(&mut artifact.subset_bytes), b"gvar")[..4].copy_from_slice(b"gone");
    artifact.subset_digest = *blake3::hash(&artifact.subset_bytes).as_bytes();
    assert!(
        matches!(check(&cooked.artifacts),FontSubsetError::ParityMismatch{detail,..} if detail.contains("outline"))
    );
}
