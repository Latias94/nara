use std::collections::BTreeSet;

use nara_content::loc::{
    FormatError, LocArg, LocEntry, LocaleId, Localization, LocalizationCatalog,
    MAX_FORMATTED_OUTPUT_BYTES, PluralCategory,
};
use nara_content::{PlaceholderMismatch, validate_localization_coverage};

fn locale(tag: &str) -> LocaleId {
    tag.parse().unwrap()
}

fn text(value: &str) -> LocEntry {
    LocEntry::Text(value.to_owned())
}

fn catalog(tag: &str, fallbacks: &[&str], entries: &[(&str, LocEntry)]) -> LocalizationCatalog {
    LocalizationCatalog::new(
        locale(tag),
        fallbacks.iter().map(|tag| locale(tag)).collect(),
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect(),
    )
    .unwrap()
}

#[test]
fn split_packs_overlay_by_key_and_unload_to_the_default() {
    let mut loc = Localization::new(locale("fr-CA"), locale("en"));
    loc.register_catalog(catalog("en", &[], &[("play", text("Play"))]));
    let base = catalog(
        "fr",
        &["en"],
        &[("play", text("Jouer")), ("exit", text("Quitter"))],
    );
    loc.merge_locale_catalog(base.clone()).unwrap();
    loc.merge_locale_catalog(catalog("fr", &["fr-FR"], &[("play", text("Commencer"))]))
        .unwrap();
    assert_eq!(loc.tr("play"), "Commencer");
    assert_eq!(loc.tr("exit"), "Quitter");
    assert_eq!(base.get("play"), Some(&text("Jouer")));
    assert_eq!(
        loc.catalog("fr").unwrap().fallbacks(),
        &[locale("fr-FR"), locale("en")]
    );
    let revision = loc.revision();
    assert!(loc.unload_locale(&locale("fr")));
    assert!(!loc.unload_locale(&locale("fr")));
    assert_eq!(loc.revision(), revision + 1);
    assert_eq!(loc.tr("play"), "Play");
    assert!(loc.try_tr("exit").is_none());
    loc.merge_locale_catalog(base).unwrap();
    assert_eq!(loc.tr("play"), "Jouer");
}

#[test]
fn rejected_overlay_preserves_the_original_pack_and_revision() {
    use nara_content::loc::{LocalizationCatalogError, MAX_FALLBACKS};
    let mut loc = Localization::default();
    loc.register_catalog(catalog("en", &["de"], &[("play", text("Play"))]));
    let revision = loc.revision();
    let pack = catalog("en", &["fr"; MAX_FALLBACKS], &[("play", text("New"))]);
    assert_eq!(
        loc.merge_locale_catalog(pack),
        Err(LocalizationCatalogError::TooManyFallbacks)
    );
    assert_eq!(loc.revision(), revision);
    assert_eq!(loc.tr("play"), "Play");
}

#[test]
fn locale_tags_validate_casing_and_parent_lookup() {
    let tag = locale("ZH-hANS-cn");
    assert_eq!(tag.as_str(), "zh-Hans-CN");
    let parent = tag.parent().unwrap();
    assert_eq!(parent.as_str(), "zh-Hans");
    let parent = parent.parent().unwrap();
    assert_eq!(parent.as_str(), "zh");
    assert_eq!(parent.parent(), None);
    assert_eq!(locale("es-419").as_str(), "es-419");
    assert_eq!(
        locale("EN-GB-OED01-u-NU-LATN").as_str(),
        "en-GB-oed01-u-nu-latn"
    );
    assert_eq!(locale("en-u-ca").parent().unwrap().as_str(), "en");
    assert_eq!(locale("en-x-a-b").parent().unwrap().as_str(), "en-x-a");
    assert_eq!(locale("x-FOO").parent(), None);
    for invalid in [
        "",
        "e",
        "12",
        "英",
        "en_US",
        "en--US",
        "en-",
        "en-01",
        "en-US-GB",
        "en-abcdefghj",
        "de-1901-1901",
        "en-u-ca-u-nu",
        "en-u",
        "en-x",
    ] {
        assert!(LocaleId::parse(invalid).is_err(), "{invalid}");
    }
    assert!(LocaleId::parse(&format!("en-x-{}", "aaaaaaa-".repeat(8) + "a")).is_err());
}

#[test]
fn locale_extension_blocks_are_canonicalized_in_singleton_order() {
    let canonical = locale("en-t-en-u-ca-gregory");
    assert_eq!(locale("en-u-ca-gregory-t-en"), canonical);
    assert_eq!(
        locale("ZH-hans-cn-u-NU-latn-t-EN-0-AA-x-u-CA").as_str(),
        "zh-Hans-CN-0-aa-t-en-u-nu-latn-x-u-ca"
    );
    assert_eq!(
        locale("en-u-nu-latn-ca-gregory-t-en").as_str(),
        "en-t-en-u-nu-latn-ca-gregory"
    );
}

#[cfg(feature = "cooked")]
#[test]
fn nloc_verifies_canonical_extension_order() {
    let canonical = catalog("en-t-en-u-ca-gregory", &[], &[("hello", text("Hello"))]);
    let reordered = catalog("en-u-ca-gregory-t-en", &[], &[("hello", text("Hello"))]);
    let bytes = canonical.encode_cooked().unwrap();
    assert_eq!(reordered.encode_cooked().unwrap(), bytes);
    assert_eq!(LocalizationCatalog::from_cooked(&bytes).unwrap(), canonical);

    let mut noncanonical = bytes;
    let tag = b"en-u-ca-gregory-t-en";
    noncanonical[10..10 + tag.len()].copy_from_slice(tag);
    assert!(matches!(
        LocalizationCatalog::from_cooked(&noncanonical),
        Err(nara_content::loc::CookedLocalizationError::Invalid(
            "expected a canonical locale tag"
        ))
    ));
}

#[test]
fn cardinal_plural_rules_cover_integer_language_families() {
    use PluralCategory::*;

    for (tag, cases) in [
        (
            "en-US",
            &[(0, Other), (1, One), (2, Other), (1_000_000, Other)][..],
        ),
        ("de", &[(1, One), (21, Other)]),
        (
            "fr",
            &[
                (0, One),
                (1, One),
                (2, Other),
                (1_000_000, Many),
                (1_000_001, Other),
            ],
        ),
        ("fr-CA", &[(0, One), (2_000_000, Many)]),
        ("es", &[(0, Other), (1, One), (2, Other), (1_000_000, Many)]),
        ("es-MX", &[(1, One), (2_000_000, Many)]),
        ("pt", &[(0, One), (1_000_000, Many)]),
        (
            "pt-BR",
            &[(0, One), (1, One), (2, Other), (1_000_000, Many)],
        ),
        (
            "pt-PT",
            &[(0, Other), (1, One), (2, Other), (1_000_000, Many)],
        ),
        ("pt-Latn-PT-u-nu-latn", &[(0, Other), (1, One)]),
        (
            "ru",
            &[
                (0, Many),
                (1, One),
                (2, Few),
                (11, Many),
                (12, Many),
                (21, One),
                (24, Few),
                (5, Many),
            ],
        ),
        ("uk", &[(0, Many), (1, One), (14, Many), (22, Few)]),
        (
            "sr",
            &[
                (0, Other),
                (1, One),
                (2, Few),
                (5, Other),
                (11, Other),
                (12, Other),
                (21, One),
                (24, Few),
            ],
        ),
        ("bs", &[(1, One), (2, Few), (5, Other)]),
        ("hr", &[(1, One), (2, Few), (5, Other)]),
        (
            "pl",
            &[
                (1, One),
                (2, Few),
                (5, Many),
                (12, Many),
                (21, Many),
                (22, Few),
            ],
        ),
        (
            "ar",
            &[
                (0, Zero),
                (1, One),
                (2, Two),
                (3, Few),
                (10, Few),
                (11, Many),
                (99, Many),
                (100, Other),
                (101, Other),
                (103, Few),
            ],
        ),
        ("cs", &[(1, One), (4, Few), (5, Other), (24, Other)]),
        ("sk", &[(1, One), (3, Few), (5, Other)]),
        ("zh-Hans-CN", &[(0, Other), (1, Other), (99, Other)]),
        ("yue-Hant-HK", &[(0, Other), (1, Other), (1_000_000, Other)]),
        ("ja", &[(0, Other), (1, Other), (2, Other)]),
        ("ko", &[(0, Other), (1, Other), (2, Other)]),
        ("th", &[(1, Other)]),
        ("vi", &[(1, Other)]),
    ] {
        let locale = locale(tag);
        for &(magnitude, expected) in cases {
            for count in [magnitude, -magnitude] {
                assert_eq!(
                    PluralCategory::select(&locale, count),
                    expected,
                    "{tag}, {count}"
                );
            }
        }
    }
    assert_eq!(PluralCategory::select(&locale("ru"), i64::MIN), Many);
    assert_eq!(PluralCategory::select(&locale("sr"), i64::MIN), Other);
}

#[test]
fn lookup_follows_explicit_fallbacks_parents_and_the_default() {
    let mut loc = Localization::new(locale("zh-Hans-CN"), locale("en"));
    loc.register_catalog(catalog(
        "zh-Hans-CN",
        &["es-MX"],
        &[("region", text("China"))],
    ));
    loc.register_catalog(catalog(
        "es-MX",
        &["zh-Hans-CN"],
        &[("shared", text("México"))],
    ));
    loc.register_catalog(catalog(
        "zh-Hans",
        &[],
        &[("script", text("Simplified")), ("shared", text("Chinese"))],
    ));
    loc.register_catalog(catalog("zh", &[], &[("language", text("中文"))]));
    loc.register_catalog(catalog(
        "en",
        &[],
        &[
            ("english", text("English")),
            (
                "coins",
                LocEntry::Plural(
                    [
                        (PluralCategory::One, "{count} coin".to_owned()),
                        (PluralCategory::Other, "{count} coins".to_owned()),
                    ]
                    .into(),
                ),
            ),
        ],
    ));
    for (key, value) in [
        ("region", "China"),
        ("shared", "México"),
        ("script", "Simplified"),
        ("language", "中文"),
        ("english", "English"),
    ] {
        assert_eq!(loc.tr(key), value);
    }
    assert_eq!(loc.tr_plural("coins", 1, &[]).unwrap(), "1 coin");
    assert_eq!(
        loc.tr_plural("coins", 2, &[("count", "two")]).unwrap(),
        "two coins"
    );
    assert_eq!(loc.try_tr("absent"), None);
    assert_eq!(loc.tr("absent"), "[missing:absent]");
    assert_eq!(loc.tr_args("{absent}", &[]).unwrap(), "[missing:{absent}]");
}

#[test]
fn interpolation_escapes_braces_and_copies_arguments_once() {
    let mut loc = Localization::default();
    loc.register_catalog(catalog(
        "en",
        &[],
        &[
            ("dialogue", text("{{literal}} {{{name}}} {other}")),
            ("raw", text("No args")),
        ],
    ));
    assert_eq!(loc.tr("dialogue"), "{literal} {{name}} {other}");
    assert!(matches!(
        loc.tr("raw"),
        std::borrow::Cow::Borrowed("No args")
    ));
    assert_eq!(
        loc.tr_args("dialogue", &[("name", "{other}"), ("other", "tail")])
            .unwrap(),
        "{literal} {{other}} tail"
    );
    assert_eq!(
        loc.tr_args("dialogue", &[]),
        Err(FormatError::MissingArgument("name".to_owned()))
    );
    assert_eq!(
        loc.tr_args_lossy("dialogue", &[("name", LocArg::Int(-12))]),
        "{literal} {-12} {other}"
    );
}

#[test]
fn numeric_interpolation_preserves_integer_extremes_and_lossy_prefixes() {
    let limit = MAX_FORMATTED_OUTPUT_BYTES;
    let prefix = "a".repeat(limit - 4);
    let mut loc = Localization::default();
    loc.register_catalog(catalog(
        "en",
        &[],
        &[
            (
                "numbers",
                text("{unsigned}, {signed}, {small}, {u32}, {size}, {label}"),
            ),
            ("limited", text(&format!("{prefix}{{count}}"))),
        ],
    ));
    let label = String::from("ready");
    assert_eq!(
        loc.tr_args_lossy(
            "numbers",
            &[
                ("unsigned", LocArg::from(u64::MAX)),
                ("signed", i64::MIN.into()),
                ("small", (-3_i32).into()),
                ("u32", u32::MAX.into()),
                ("size", 7_usize.into()),
                ("label", (&label).into()),
            ]
        ),
        "18446744073709551615, -9223372036854775808, -3, 4294967295, 7, ready"
    );
    let args = [("count", LocArg::from(i64::MIN))];
    assert_eq!(
        loc.tr_plural("limited", i64::MIN, &[]),
        Err(FormatError::OutputTooLarge { limit })
    );
    assert_eq!(loc.tr_args_lossy("limited", &args), format!("{prefix}-922"));
}

#[test]
fn interpolation_bounds_expanded_output_at_utf8_boundaries() {
    let limit = MAX_FORMATTED_OUTPUT_BYTES;
    let literal = "a".repeat(limit + 1);
    let mut loc = Localization::default();
    loc.register_catalog(catalog(
        "en",
        &[],
        &[
            ("repeat", text("{{}}{x}{x}")),
            ("single", text("{x}")),
            ("literal", text(&literal)),
            ("escaped", text(&format!("{{{{}}}}{literal}"))),
            (
                "plural",
                LocEntry::Plural([(PluralCategory::Other, "{count} {x}{x}".to_owned())].into()),
            ),
        ],
    ));
    let argument = "🦀".repeat(limit / 8 + 1);
    let expanded = format!("{{}}{argument}{argument}");
    let too_large = Err(FormatError::OutputTooLarge { limit });
    assert_eq!(loc.tr_args("repeat", &[("x", &argument)]), too_large);
    assert_eq!(loc.tr_plural("plural", 2, &[("x", &argument)]), too_large);
    let lossy = loc.tr_args_lossy("repeat", &[("x", LocArg::Str(&argument))]);
    assert_eq!(lossy, expanded[..expanded.floor_char_boundary(limit)]);
    assert!(lossy.len() < limit);
    assert_eq!(
        loc.tr_args("single", &[("x", &literal[..limit])])
            .unwrap()
            .len(),
        limit
    );
    assert_eq!(loc.tr_args("literal", &[]), too_large);
    assert_eq!(loc.tr_args_lossy("literal", &[]), literal[..limit]);
    assert_eq!(loc.tr("escaped"), format!("{{}}{literal}"));

    let missing = "界".repeat(limit / 3 + 1);
    let marker = format!("[missing:{missing}]");
    assert_eq!(loc.tr_args(&missing, &[]), too_large);
    assert_eq!(loc.tr_plural(&missing, 1, &[]), too_large);
    assert_eq!(
        loc.tr_args_lossy(&missing, &[]),
        marker[..marker.floor_char_boundary(limit)]
    );
}

#[test]
fn coverage_accepts_reordered_arguments_and_literal_braces() {
    let en = catalog(
        "en",
        &[],
        &[("hi", text("{{escaped}} {player} {0} {player}"))],
    );
    let fr = catalog("fr", &[], &[("hi", text("{0} {{{player}}} {{texte}}"))]);
    let report = validate_localization_coverage(&locale("en"), &[locale("fr")], &[fr.clone(), en]);
    assert!(report.is_complete());
    assert_eq!(report.locales[0].locale, locale("en"));
    let summary = &report.locales[1];
    assert_eq!(summary.locale, locale("fr"));
    assert_eq!(summary.translated_keys, 1);
    assert_eq!(summary.coverage_ratio, 1.0);
    let mut loc = Localization::new(locale("fr"), locale("en"));
    loc.register_catalog(fr);
    assert_eq!(
        loc.tr_args("hi", &[("0", "7"), ("player", "Ada")]).unwrap(),
        "7 {Ada} {texte}"
    );
}

#[test]
fn coverage_counts_direct_nonblank_reference_keys_and_reports_missing_locales_once() {
    let en = catalog(
        "en",
        &[],
        &[
            ("play", text("Play")),
            ("exit", text("Exit")),
            ("save", text("Save")),
            ("load", text("Load")),
        ],
    );
    let fr = catalog(
        "fr",
        &["en"],
        &[
            ("stale", text("Ancien")),
            ("play", text("Jouer")),
            ("save", text(" \t")),
            (
                "load",
                LocEntry::Plural([(PluralCategory::Other, String::new())].into()),
            ),
        ],
    );
    let report = validate_localization_coverage(
        &locale("en"),
        &[locale("ja"), locale("fr"), locale("de"), locale("ja")],
        &[en, fr],
    );
    assert_eq!(report.missing_locales, [locale("de"), locale("ja")]);
    let summary = &report.locales[1];
    assert_eq!(summary.total_reference_keys, 4);
    assert_eq!(summary.translated_keys, 1);
    assert_eq!(summary.coverage_ratio, 0.25);
    assert_eq!(summary.missing_keys, ["exit"]);
    assert_eq!(summary.empty_values, ["load", "save"]);
    assert_eq!(summary.extra_keys, ["stale"]);
    assert!(!summary.is_complete());
    assert!(!report.is_complete());
    assert!(report.to_string().contains("fr 1/4 (25.0%)"));
}

#[test]
fn coverage_rejects_missing_extra_and_misspelled_placeholders() {
    let en = catalog(
        "en",
        &[],
        &[
            ("a", text("{player} {0}")),
            ("b", text("{{escaped}}")),
            ("c", text("{player}")),
        ],
    );
    let fr = catalog(
        "fr",
        &[],
        &[
            ("c", text("{playre}")),
            ("b", text("{extra}")),
            ("a", text("{0}")),
        ],
    );
    let report = validate_localization_coverage(&locale("en"), &[locale("fr")], &[en, fr]);
    let summary = &report.locales[1];
    assert_eq!(summary.coverage_ratio, 1.0);
    assert!(!report.is_complete());
    assert_eq!(
        summary.placeholder_mismatches,
        [
            PlaceholderMismatch {
                key: "a".into(),
                expected: vec!["0".into(), "player".into()],
                actual: vec!["0".into()]
            },
            PlaceholderMismatch {
                key: "b".into(),
                expected: vec![],
                actual: vec!["extra".into()]
            },
            PlaceholderMismatch {
                key: "c".into(),
                expected: vec!["player".into()],
                actual: vec!["playre".into()]
            },
        ]
    );
}

#[test]
fn coverage_distinguishes_absent_and_empty_reference_catalogs() {
    let missing = validate_localization_coverage(&locale("en"), &[locale("fr")], &[]);
    assert_eq!(missing.missing_locales, [locale("en"), locale("fr")]);
    assert!(!missing.is_complete());
    let empty = validate_localization_coverage(&locale("en"), &[], &[catalog("en", &[], &[])]);
    assert_eq!(empty.locales[0].coverage_ratio, 1.0);
    assert!(empty.is_complete());
}

#[test]
fn audit_checks_direct_coverage_and_plural_placeholders() {
    let mut loc = Localization::default();
    loc.register_catalog(catalog(
        "en",
        &[],
        &[
            ("welcome", text("{{literal}} {player}")),
            ("missing", text("Only in English")),
            (
                "score",
                LocEntry::Plural([(PluralCategory::Other, "{count} points".to_owned())].into()),
            ),
        ],
    ));
    loc.register_catalog(catalog(
        "fr",
        &["en"],
        &[
            ("welcome", text("{user}")),
            ("extra", text("Orphan")),
            (
                "score",
                LocEntry::Plural(
                    [
                        (PluralCategory::One, "{value} point".to_owned()),
                        (PluralCategory::Other, "{count} points".to_owned()),
                    ]
                    .into(),
                ),
            ),
        ],
    ));
    let report = loc.audit(&locale("en"));
    assert!(report.reference_found);
    let french = &report.locales[&locale("fr")];
    assert_eq!(french.missing_keys, ["missing"]);
    assert_eq!(french.extra_keys, ["extra"]);
    assert_eq!(french.placeholder_mismatches.len(), 2);
    let score = &french.placeholder_mismatches[0];
    assert_eq!(score.key, "score");
    assert_eq!(score.category, Some(PluralCategory::One));
    assert_eq!(score.reference_category, Some(PluralCategory::Other));
    assert_eq!(score.representative_count, Some(0));
    assert_eq!(score.expected, BTreeSet::from(["count".to_owned()]));
    assert_eq!(score.actual, BTreeSet::from(["value".to_owned()]));
    let welcome = &french.placeholder_mismatches[1];
    assert_eq!(welcome.expected, BTreeSet::from(["player".to_owned()]));
    assert_eq!(welcome.actual, BTreeSet::from(["user".to_owned()]));
    assert!(!loc.audit(&locale("ja")).reference_found);
}

#[test]
fn audit_compares_plural_forms_reached_by_the_same_count() {
    use PluralCategory::{Many, One, Other};

    let mut loc = Localization::default();
    let forms = [(One, "{single}".to_owned()), (Other, "{items}".to_owned())];
    loc.register_catalog(catalog(
        "en",
        &[],
        &[("items", LocEntry::Plural(forms.clone().into()))],
    ));
    let mut french_forms = std::collections::BTreeMap::from(forms);
    french_forms.insert(Many, "{millions}".to_owned());
    loc.register_catalog(catalog(
        "fr",
        &[],
        &[("items", LocEntry::Plural(french_forms))],
    ));

    let report = loc.audit(&locale("en"));
    assert!(
        report.locales[&locale("en")]
            .placeholder_mismatches
            .is_empty()
    );
    let mismatches = &report.locales[&locale("fr")].placeholder_mismatches;
    assert_eq!(mismatches.len(), 2);
    let zero = &mismatches[0];
    assert_eq!(zero.key, "items");
    assert_eq!(zero.representative_count, Some(0));
    assert_eq!(zero.reference_category, Some(Other));
    assert_eq!(zero.category, Some(One));
    assert_eq!(zero.expected, BTreeSet::from(["items".to_owned()]));
    assert_eq!(zero.actual, BTreeSet::from(["single".to_owned()]));
    let million = &mismatches[1];
    assert_eq!(million.representative_count, Some(1_000_000));
    assert_eq!(million.reference_category, Some(Other));
    assert_eq!(million.category, Some(Many));
}

#[cfg(feature = "authoring")]
mod authoring {
    use nara_content::loc::{
        LocalizationCatalogError, LocalizationCatalogSource, LocalizationSourceError,
        MAX_LOCALIZATION_SOURCE_BYTES, MissingPluralOther, audit_source_catalogs,
    };

    const SOURCE: &str = r#"(
        version: 1, locale: "EN-us", fallbacks: ["en"],
        entries: {
            "welcome": Text("Hello, {player}!"),
            "score": Plural({Other: "{count} points", One: "{count} point"}),
        },
    )"#;

    #[test]
    fn authoring_rejects_invalid_catalogs_before_lookup_or_cook() {
        let parse = LocalizationCatalogSource::from_ron;
        assert!(matches!(
            parse(&SOURCE.replace("version: 1", "version: 2")),
            Err(LocalizationSourceError::UnsupportedVersion(2))
        ));
        assert!(matches!(
            parse(&SOURCE.replace("EN-us", "en_US")),
            Err(LocalizationSourceError::Locale { .. })
        ));
        assert!(matches!(
            parse(&SOURCE.replace("[\"en\"]", "[\"ja-\"]")),
            Err(LocalizationSourceError::Locale { .. })
        ));
        assert!(matches!(
            parse(&SOURCE.replace("version: 1", "version: 1, unknown: true")),
            Err(LocalizationSourceError::Ron(_))
        ));
        for (original, replacement) in [
            (
                "\"welcome\": Text",
                "\"welcome\": Text(\"another greeting\"), \"welcome\": Text",
            ),
            ("One:", "One: \"another form\", One:"),
        ] {
            assert!(matches!(
                parse(&SOURCE.replace(original, replacement)),
                Err(LocalizationSourceError::Ron(error)) if error.to_string().contains("duplicate map key")
            ));
        }
        assert!(matches!(
            parse(&SOURCE.replace("\"welcome\"", "\"\"")),
            Err(LocalizationSourceError::Catalog(
                LocalizationCatalogError::EmptyKey
            ))
        ));
        assert!(
            matches!(parse(&SOURCE.replace("Other: \"{count} points\",", "")), Err(LocalizationSourceError::Catalog(LocalizationCatalogError::MissingOther { key })) if key == "score")
        );
        for template in [
            "{unclosed",
            "stray}",
            "{}",
            "{9name}",
            "{non-ascii}",
            "{{{}}}",
            "{含}",
        ] {
            let result = parse(&SOURCE.replace("Hello, {player}!", template));
            assert!(
                matches!(result, Err(LocalizationSourceError::Catalog(LocalizationCatalogError::Template { key, .. })) if key == "welcome")
            );
        }
        assert!(matches!(
            parse(&" ".repeat(MAX_LOCALIZATION_SOURCE_BYTES + 1)),
            Err(LocalizationSourceError::SourceTooLarge)
        ));
    }

    #[test]
    fn source_audit_collects_all_missing_other_forms_before_validation() {
        let french = r#"(version: 1, locale: "FR-fr", entries: {
            "z": Plural({One: "{count} point"}),
            "ok": Plural({Other: "{count} points"}),
            "text": Text("Bonjour"),
            "a": Plural({}),
        })"#;
        let japanese = r#"(version: 1, locale: "ja", entries: {
            "count": Plural({One: "{count}"}),
        })"#;
        let missing = audit_source_catalogs([SOURCE, french, japanese]).unwrap();
        assert_eq!(
            missing,
            [
                MissingPluralOther {
                    source_index: 1,
                    locale: super::locale("fr-FR"),
                    key: "a".into()
                },
                MissingPluralOther {
                    source_index: 1,
                    locale: super::locale("fr-FR"),
                    key: "z".into()
                },
                MissingPluralOther {
                    source_index: 2,
                    locale: super::locale("ja"),
                    key: "count".into()
                },
            ]
        );
        assert!(
            matches!(LocalizationCatalogSource::from_ron(french), Err(LocalizationSourceError::Catalog(LocalizationCatalogError::MissingOther { key })) if key == "a")
        );
        assert!(audit_source_catalogs([SOURCE]).unwrap().is_empty());
    }

    #[cfg(feature = "cooked")]
    #[test]
    fn nloc_round_trips_and_uses_canonical_order() {
        use nara_content::loc::LocalizationCatalog;

        let catalog = LocalizationCatalogSource::from_ron(SOURCE)
            .unwrap()
            .into_catalog();
        assert_eq!(catalog.locale().as_str(), "en-US");
        assert_eq!(catalog.keys().collect::<Vec<_>>(), ["score", "welcome"]);
        let bytes = catalog.encode_cooked().unwrap();
        let decoded = LocalizationCatalog::from_cooked(&bytes).unwrap();
        assert_eq!(catalog, decoded);
        assert_eq!(bytes, decoded.encode_cooked().unwrap());
        let reordered = r#"(version: 1, locale: "en-US", fallbacks: ["en"], entries: {
            "score": Plural({One: "{count} point", Other: "{count} points"}),
            "welcome": Text("Hello, {player}!"),
        })"#;
        assert_eq!(
            bytes,
            LocalizationCatalogSource::from_ron(reordered)
                .unwrap()
                .catalog()
                .encode_cooked()
                .unwrap()
        );
    }

    #[cfg(feature = "cook")]
    #[test]
    fn localization_importer_emits_nloc() {
        use nara_asset::{
            AssetMeta, ImportContext, ImporterRegistry, LOCALIZATION_EXTENSIONS,
            LOCALIZATION_IMPORTER, NpakEntryKind,
        };
        use nara_content::loc::{LocalizationCatalog, register_localization_importer};

        let mut importers = ImporterRegistry::new();
        register_localization_importer(&mut importers).unwrap();
        let importer = importers.get(LOCALIZATION_IMPORTER).unwrap();
        assert_eq!(importer.extensions(), LOCALIZATION_EXTENSIONS);
        assert_eq!(importer.version(), "nara.localization.nloc.v1");
        let meta = AssetMeta::from_ron(r#"AssetMeta(id: "10000000-0000-0000-0000-000000000023", importer: "nara.localization", settings: ())"#).unwrap();
        let bundle = importers
            .import(SOURCE.as_bytes(), &ImportContext::new(&meta, "desktop"))
            .unwrap();
        assert_eq!(bundle.primary().kind, NpakEntryKind::LocalizationCatalog);
        assert!(bundle.primary().dependencies.is_empty());
        let catalog = LocalizationCatalog::from_cooked(&bundle.primary().bytes).unwrap();
        assert_eq!(catalog.locale().as_str(), "en-US");
    }
}

#[cfg(feature = "cooked")]
#[test]
fn nloc_checks_version_counts_order_and_exact_consumption() {
    use nara_content::loc::{CookedLocalizationError, MAX_LOC_BYTES};

    let catalog = catalog("en", &[], &[("a", text("first")), ("b", text("other"))]);
    let bytes = catalog.encode_cooked().unwrap();
    assert_eq!(&bytes[..6], b"NLOC\x01\x00");
    for len in 0..bytes.len() {
        assert!(
            LocalizationCatalog::from_cooked(&bytes[..len]).is_err(),
            "accepted prefix length {len}"
        );
    }
    let mut mutated = bytes.clone();
    mutated[4..6].copy_from_slice(&9_u16.to_le_bytes());
    assert!(matches!(
        LocalizationCatalog::from_cooked(&mutated),
        Err(CookedLocalizationError::UnsupportedVersion(9))
    ));
    for offset in [12, 16, 20] {
        let mut mutated = bytes.clone();
        mutated[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(LocalizationCatalog::from_cooked(&mutated).is_err());
    }
    let mut mutated = bytes.clone();
    mutated[10] = b'E';
    assert!(LocalizationCatalog::from_cooked(&mutated).is_err());
    let mut mutated = bytes;
    mutated[24] = b'b';
    assert!(LocalizationCatalog::from_cooked(&mutated).is_err());
    mutated[24] = b'a';
    mutated.push(0);
    assert!(LocalizationCatalog::from_cooked(&mutated).is_err());
    assert!(matches!(
        LocalizationCatalog::from_cooked(&vec![0; MAX_LOC_BYTES + 1]),
        Err(CookedLocalizationError::TooLarge)
    ));
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_hot_switches_and_refreshes_a_mounted_catalog_atomically() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_sync, reload_asset_product_sync, set_runtime_asset_source,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_content::loc::{LocaleChanged, LocalizationPlugin};
    use nara_core::AssetId;
    use nara_ecs::{MessageCursor, Messages};

    let id: AssetId = "10000000-0000-0000-0000-000000000024".parse().unwrap();
    let source = |mode, bytes| {
        let mut files = MemoryAssetSource::new();
        files.insert(&asset_id_path(id), bytes).unwrap();
        RuntimeAssetSource::from_memory_with_kinds(
            mode,
            files,
            [(id, NpakEntryKind::LocalizationCatalog)],
        )
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, LocalizationPlugin)).unwrap();
    app.set_asset_source(source(
        RuntimeAssetMode::Cooked,
        catalog("fr", &[], &[("hello", text("Bonjour"))])
            .encode_cooked()
            .unwrap(),
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<LocalizationCatalog>(world, id).unwrap();
    let mut localization = world.resource_mut::<Localization>();
    localization.register_catalog(catalog("en", &[], &[("hello", text("Hello"))]));
    assert!(localization.mount(handle));
    assert!(!localization.mount(handle));
    assert_eq!(localization.tr("hello"), "Hello");
    assert!(localization.set_locale(locale("fr")));
    assert!(!localization.set_locale(locale("fr")));
    let switch_revision = localization.revision();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut cursor = MessageCursor::<LocaleChanged>::default();
    let world = app.world();
    assert_eq!(world.resource::<Localization>().tr("hello"), "Bonjour");
    assert_eq!(
        cursor
            .read(world.resource::<Messages<LocaleChanged>>())
            .cloned()
            .collect::<Vec<_>>(),
        [LocaleChanged {
            previous_locale: locale("en"),
            locale: locale("fr"),
            revision: switch_revision,
        }]
    );

    let world = app.world_mut().unwrap();
    let revision = world.resource::<Localization>().revision();
    set_runtime_asset_source(world, source(RuntimeAssetMode::Cooked, b"NLOC".to_vec())).unwrap();
    assert!(
        reload_asset_product_sync::<LocalizationCatalog>(world, AssetProductRef::primary(id))
            .is_err()
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Localization>().revision(), revision);
    assert_eq!(
        app.world().resource::<Localization>().tr("hello"),
        "Bonjour"
    );

    let replacement = catalog(
        "fr",
        &[],
        &[("hello", text("Salut")), ("bye", text("Au revoir"))],
    )
    .encode_cooked()
    .unwrap();
    let world = app.world_mut().unwrap();
    set_runtime_asset_source(world, source(RuntimeAssetMode::Cooked, replacement)).unwrap();
    assert_eq!(
        reload_asset_product_sync::<LocalizationCatalog>(world, AssetProductRef::primary(id))
            .unwrap(),
        handle
    );
    assert_eq!(world.resource::<Localization>().try_tr("bye"), None);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let loc = world.resource::<Localization>();
    assert_eq!(loc.revision(), revision + 1);
    assert_eq!(loc.tr("hello"), "Salut");
    assert_eq!(loc.tr("bye"), "Au revoir");
    assert_eq!(
        cursor
            .read(world.resource::<Messages<LocaleChanged>>())
            .count(),
        0
    );
    let mut loc = app.world_mut().unwrap().resource_mut::<Localization>();
    assert!(loc.unmount(handle));
    assert_eq!(loc.tr("hello"), "Hello");
}

#[cfg(feature = "runtime")]
#[test]
fn standalone_locale_switches_do_not_queue_messages() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::AssetPlugin;
    use nara_content::loc::{LocaleChanged, LocalizationPlugin};
    use nara_ecs::{MessageCursor, Messages};

    let mut loc = Localization::default();
    for _ in 0..4096 {
        assert!(loc.set_locale(locale("fr")));
        assert!(loc.set_locale(locale("en")));
    }
    assert_eq!(loc.revision(), 8192);
    assert_eq!(loc.active_locale(), &locale("en"));

    let mut app = App::new();
    app.insert_resource(loc).unwrap();
    app.add_plugins((AssetPlugin, LocalizationPlugin)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut cursor = MessageCursor::<LocaleChanged>::default();
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<LocaleChanged>>())
            .count(),
        0
    );
    let mut loc = app.world_mut().unwrap().resource_mut::<Localization>();
    assert!(loc.set_locale(locale("fr")));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<LocaleChanged>>())
            .cloned()
            .collect::<Vec<_>>(),
        [LocaleChanged {
            previous_locale: locale("en"),
            locale: locale("fr"),
            revision: 8193,
        }]
    );
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_localization_source_mode_respects_authoring_feature() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_content::loc::LocalizationPlugin;
    use nara_core::AssetId;

    let id: AssetId = "10000000-0000-0000-0000-000000000024".parse().unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(id),
            br#"(version:1, locale:"fr", entries:{"hello":Text("Bonjour")})"#.to_vec(),
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, LocalizationPlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Source,
        files,
        [(id, NpakEntryKind::LocalizationCatalog)],
    ))
    .unwrap();
    let result = load_asset_sync::<LocalizationCatalog>(app.world_mut().unwrap(), id);
    #[cfg(feature = "authoring")]
    {
        let handle = result.unwrap();
        let assets = app
            .world()
            .resource::<nara_asset::Assets<LocalizationCatalog>>();
        assert_eq!(
            assets.get(handle).unwrap().get("hello"),
            Some(&text("Bonjour"))
        );
    }
    #[cfg(not(feature = "authoring"))]
    {
        use nara_asset::AssetLoadError;
        use nara_content::loc::LocalizationCatalogLoaderError;

        let Err(AssetLoadError::Decode { source, .. }) = result else {
            panic!("expected a loader decode error");
        };
        assert!(matches!(
            source.downcast_ref::<LocalizationCatalogLoaderError>(),
            Some(LocalizationCatalogLoaderError::SourceDisabled)
        ));
    }
}

#[cfg(all(feature = "runtime", feature = "cooked"))]
#[test]
fn mounted_locale_conflicts_prefer_priority_then_product_ref_deterministically() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, Assets, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        allocate_anonymous_handle, load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_content::loc::LocalizationPlugin;
    use nara_core::AssetId;

    let id_low: AssetId = "20000000-0000-0000-0000-000000000001".parse().unwrap();
    let id_high: AssetId = "20000000-0000-0000-0000-000000000002".parse().unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(id_low),
            catalog("fr", &[], &[("hello", text("Low"))])
                .encode_cooked()
                .unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(id_high),
            catalog("fr", &[], &[("hello", text("High"))])
                .encode_cooked()
                .unwrap(),
        )
        .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, LocalizationPlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [
            (id_low, NpakEntryKind::LocalizationCatalog),
            (id_high, NpakEntryKind::LocalizationCatalog),
        ],
    ))
    .unwrap();

    let anon = allocate_anonymous_handle().unwrap();
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<LocalizationCatalog>>()
            .insert(anon, catalog("fr", &[], &[("hello", text("Anon"))]))
            .is_none()
    );
    let handle_high =
        load_asset_sync::<LocalizationCatalog>(app.world_mut().unwrap(), id_high).unwrap();
    let handle_low =
        load_asset_sync::<LocalizationCatalog>(app.world_mut().unwrap(), id_low).unwrap();
    {
        let mut loc = app.world_mut().unwrap().resource_mut::<Localization>();
        loc.set_locale(locale("fr"));
        assert!(loc.mount(anon));
        assert!(loc.mount(handle_high));
        assert!(loc.mount(handle_low));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    // Product-backed catalogs beat anonymous handles, and lower stable AssetProductRef wins ties.
    assert_eq!(app.world().resource::<Localization>().tr("hello"), "Low");

    // Explicit higher priority overrides product-ref ordering immediately.
    {
        let mut loc = app.world_mut().unwrap().resource_mut::<Localization>();
        assert!(loc.set_mount_priority(handle_high, 10));
        assert_eq!(loc.tr("hello"), "High");
        assert_eq!(loc.format_strict("hello", &[], None).unwrap(), "High");
        assert!(loc.set_mount_priority(anon, 20));
        assert_eq!(loc.tr("hello"), "Anon");
        assert_eq!(loc.format_strict("hello", &[], None).unwrap(), "Anon");
        assert!(loc.unload_locale(&locale("fr")));
        assert!(loc.format_strict("hello", &[], None).is_err());
        assert!(!loc.unmount(anon));
        assert!(!loc.unmount(handle_low));
        assert!(!loc.unmount(handle_high));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<Localization>()
            .catalog("fr")
            .is_none()
    );
}

#[test]
fn uncounted_other_templates_are_checked_even_without_a_representative_integer() {
    use PluralCategory::{Few, Many, One, Other};

    let forms = |other: &str| {
        LocEntry::Plural(
            [
                (One, "{count}".into()),
                (Few, "{count}".into()),
                (Many, "{count}".into()),
                (Other, other.into()),
            ]
            .into(),
        )
    };
    let ru = catalog("ru", &[], &[("items", forms("{name}"))]);
    let pl = catalog("pl", &[], &[("items", forms("{wrong}"))]);
    let report = validate_localization_coverage(&locale("ru"), &[locale("pl")], &[ru, pl]);
    let target = report
        .locales
        .iter()
        .find(|s| s.locale == locale("pl"))
        .unwrap();
    assert_eq!(target.placeholder_mismatches.len(), 1);
    assert_eq!(target.placeholder_mismatches[0].key, "items");
}
