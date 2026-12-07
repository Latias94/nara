#![cfg(any(feature = "authoring", feature = "cooked"))]

use std::collections::BTreeSet;

use nara_scene::loc::{
    FormatError, LocArg, LocEntry, LocaleId, Localization, LocalizationCatalog, PluralCategory,
};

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
fn cardinal_plural_rules_cover_integer_language_families() {
    use PluralCategory::*;

    for (tag, cases) in [
        ("en-US", &[(0, Other), (1, One), (2, Other), (-1, One)][..]),
        ("de", &[(1, One), (21, Other)]),
        ("fr", &[(0, One), (1, One), (2, Other)]),
        ("pt-BR", &[(0, One), (-1, One), (2, Other)]),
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
                (i64::MIN, Many),
            ],
        ),
        ("uk", &[(14, Many), (-22, Few)]),
        ("sr", &[(1, One), (2, Few), (5, Many)]),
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
        ("ja", &[(1, Other)]),
        ("ko", &[(1, Other)]),
        ("th", &[(1, Other)]),
        ("vi", &[(1, Other)]),
    ] {
        let locale = locale(tag);
        for &(count, expected) in cases {
            assert_eq!(
                PluralCategory::select(&locale, count),
                expected,
                "{tag}, {count}"
            );
        }
    }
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
    assert!(french.missing_plural_other.is_empty());
    assert_eq!(french.placeholder_mismatches.len(), 2);
    let score = &french.placeholder_mismatches[0];
    assert_eq!(score.key, "score");
    assert_eq!(score.category, Some(PluralCategory::One));
    assert_eq!(score.expected, BTreeSet::from(["count".to_owned()]));
    assert_eq!(score.actual, BTreeSet::from(["value".to_owned()]));
    let welcome = &french.placeholder_mismatches[1];
    assert_eq!(welcome.expected, BTreeSet::from(["player".to_owned()]));
    assert_eq!(welcome.actual, BTreeSet::from(["user".to_owned()]));
    assert!(!loc.audit(&locale("ja")).reference_found);
}

#[cfg(feature = "authoring")]
mod authoring {
    use nara_scene::loc::{
        LocalizationCatalogError, LocalizationCatalogSource, LocalizationSourceError,
        MAX_LOCALIZATION_SOURCE_BYTES,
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

    #[cfg(feature = "cooked")]
    #[test]
    fn nloc_round_trips_and_uses_canonical_order() {
        use nara_scene::loc::LocalizationCatalog;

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
        use nara_scene::loc::{LocalizationCatalog, register_localization_importer};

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
    use nara_scene::loc::{CookedLocalizationError, MAX_LOC_BYTES};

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

#[cfg(all(feature = "runtime", feature = "authoring"))]
#[test]
fn runtime_hot_switches_and_refreshes_a_mounted_catalog_atomically() {
    use std::time::Duration;

    use bevy_ecs::message::{MessageCursor, Messages};
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_sync, reload_asset_product_sync, set_runtime_asset_source,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_core::AssetId;
    use nara_scene::loc::{LocaleChanged, LocalizationPlugin};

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
        RuntimeAssetMode::Source,
        br#"(version:1, locale:"fr", entries:{"hello":Text("Bonjour")})"#.to_vec(),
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
