use std::collections::{BTreeMap, BTreeSet};

use nara_content::loc::{
    FormatError, LocArg, LocEntry, LocaleId, Localization, LocalizationCatalog,
    MAX_FORMATTED_OUTPUT_BYTES, PlaceholderCheck, PluralCategory, TemplateValidationError,
    extract_placeholders, validate_placeholders, validate_template,
};

fn locale(tag: &str) -> LocaleId {
    LocaleId::parse(tag).unwrap()
}

fn catalog(tag: &str, fallbacks: &[&str], entries: &[(&str, LocEntry)]) -> LocalizationCatalog {
    LocalizationCatalog::new(
        locale(tag),
        fallbacks.iter().map(|t| locale(t)).collect(),
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    )
    .unwrap()
}

#[test]
fn template_syntax_and_placeholder_extraction_work() {
    assert!(validate_template("Hello {{world}}, {player} has {0} coins").is_ok());
    assert!(matches!(
        validate_template("Broken {unclosed"),
        Err(FormatError::InvalidTemplate { .. })
    ));
    let names = extract_placeholders("{{escaped}} {hero} -> {count} ({0})").unwrap();
    assert_eq!(
        names,
        BTreeSet::from(["0".to_owned(), "count".to_owned(), "hero".to_owned()])
    );

    let check = validate_placeholders(
        "Hello {hero}, {count} batteries left",
        &BTreeSet::from(["hero", "extra"]),
        true,
    )
    .unwrap();
    assert_eq!(
        check,
        PlaceholderCheck {
            missing: BTreeSet::new(),
            unexpected: BTreeSet::from(["extra".to_owned()]),
        }
    );
    assert!(!check.is_ok());
}

#[test]
fn catalog_validate_template_call_catches_missing_keys_args_plurals_and_budget() {
    let en = catalog(
        "en",
        &[],
        &[
            ("greet", LocEntry::Text("Welcome, {player}!".to_owned())),
            (
                "batteries",
                LocEntry::Plural(BTreeMap::from([
                    (PluralCategory::One, "{actor} found a battery".to_owned()),
                    (
                        PluralCategory::Other,
                        "{actor} found {count} batteries".to_owned(),
                    ),
                ])),
            ),
            ("plain_count", LocEntry::Text("{count} items".to_owned())),
        ],
    );

    assert_eq!(
        en.validate_template_call("greet", &[("player", LocArg::Str("Ada"))], None)
            .unwrap(),
        "Welcome, Ada!"
    );

    // Missing key
    assert!(matches!(
        en.validate_template_call("missing", &[], None),
        Err(TemplateValidationError::MissingKey { key, .. }) if key == "missing"
    ));

    // Missing argument and unexpected argument even when key exists
    assert_eq!(
        en.validate_template_call("greet", &[("playre", LocArg::Str("Ada"))], None),
        Err(TemplateValidationError::PlaceholderMismatch {
            locale: locale("en"),
            key: "greet".to_owned(),
            category: None,
            missing: BTreeSet::from(["player".to_owned()]),
            unexpected: BTreeSet::from(["playre".to_owned()]),
        })
    );

    // Plural requires count
    assert!(matches!(
        en.validate_template_call("batteries", &[("actor", LocArg::Str("Sam"))], None),
        Err(TemplateValidationError::MissingPluralCount { key, .. }) if key == "batteries"
    ));

    // Plural succeeds for One (without referencing {count}) and Other (referencing implicit {count})
    assert_eq!(
        en.validate_template_call("batteries", &[("actor", LocArg::Str("Sam"))], Some(1))
            .unwrap(),
        "Sam found a battery"
    );
    assert_eq!(
        en.validate_template_call("batteries", &[("actor", LocArg::Str("Sam"))], Some(3))
            .unwrap(),
        "Sam found 3 batteries"
    );

    // Plain text accepts optional plural count when translated into non-plural languages
    assert_eq!(
        en.validate_template_call("plain_count", &[], Some(5))
            .unwrap(),
        "5 items"
    );

    // Output budget exceeded
    let huge = "x".repeat(MAX_FORMATTED_OUTPUT_BYTES + 16);
    assert!(matches!(
        en.validate_template_call("greet", &[("player", LocArg::Str(&huge))], None),
        Err(TemplateValidationError::Format {
            source: FormatError::OutputTooLarge { .. },
            ..
        })
    ));
}

#[test]
fn validate_key_signature_inspects_all_plural_forms_and_fallback_chain() {
    let en = catalog(
        "en",
        &[],
        &[(
            "fallback_only",
            LocEntry::Text("Door {door_id} unlocked".to_owned()),
        )],
    );
    let ru = catalog(
        "ru",
        &["en"],
        &[(
            "cells",
            LocEntry::Plural(BTreeMap::from([
                (PluralCategory::One, "{count} cell".to_owned()),
                (PluralCategory::Few, "{count} cells ({bonus})".to_owned()),
                (PluralCategory::Other, "{count} cells".to_owned()),
            ])),
        )],
    );

    // Even if a single call with count=1 would pass, validate_key_signature inspects Few too!
    let errors = ru.validate_key_signature("cells", &[], true).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0],
        TemplateValidationError::PlaceholderMismatch {
            locale: locale("ru"),
            key: "cells".to_owned(),
            category: Some(PluralCategory::Few),
            missing: BTreeSet::from(["bonus".to_owned()]),
            unexpected: BTreeSet::new(),
        }
    );

    let mut loc = Localization::new(locale("ru"), locale("en"));
    loc.register_catalog(en);
    loc.register_catalog(ru);

    // Resolves fallback_only from en via fallback chain
    let (resolved_locale, rendered) = loc
        .validate_template_call("fallback_only", &[("door_id", LocArg::Str("B2"))], None)
        .unwrap();
    assert_eq!(resolved_locale, locale("en"));
    assert_eq!(rendered, "Door B2 unlocked");
    assert_eq!(
        loc.validate_key_signature("fallback_only", &["door_id"], false)
            .unwrap(),
        locale("en")
    );
}
