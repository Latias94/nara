use super::*;

#[test]
fn csv_localization_selects_locale_and_preserves_quoted_text() {
    let csv = "key,text,fr\r\n\
        greeting,Hello,\"Salut, {name}!\"\r\n\
        multiline,Line,\"Première ligne\r\nDeuxième \"\"ligne\"\"\"\r\n\
        missing,Fallback,\r\n\
        empty,Fallback,\"\"\r\n";
    let catalog = parse_csv_localization(csv, "fr").unwrap().into_catalog();
    assert_eq!(catalog.locale().as_str(), "fr");
    assert_eq!(catalog.len(), 3);
    assert_eq!(catalog.get("empty"), Some(&LocEntry::Text(String::new())));
    let mut loc = Localization::new(LocaleId::parse("fr").unwrap(), LocaleId::default());
    loc.register_catalog(catalog);
    assert_eq!(
        loc.tr_args("greeting", &[("name", "Jo")]).unwrap(),
        "Salut, Jo!"
    );
    assert_eq!(loc.tr("multiline"), "Première ligne\r\nDeuxième \"ligne\"");
    assert!(loc.try_tr("missing").is_none());

    let fallback = parse_csv_localization(csv, "en").unwrap().into_catalog();
    assert_eq!(
        fallback.get("greeting"),
        Some(&LocEntry::Text("Hello".into()))
    );
    assert!(matches!(parse_csv_localization("key,text\na,\na,b", "en"),
        Err(LocalizationSourceError::Csv(error)) if error.record == 3));
    assert!(matches!(
        parse_csv_localization("key,text\na,{", "en"),
        Err(LocalizationSourceError::Catalog(
            LocalizationCatalogError::Template { .. }
        ))
    ));
    let canada = parse_csv_localization("key,text,FR-ca\na,Hello,Allô", "fr-CA")
        .unwrap()
        .into_catalog();
    assert_eq!(canada.get("a"), Some(&LocEntry::Text("Allô".into())));
    assert!(matches!(
        parse_csv_localization("key,text,fr-CA,FR-ca\na,Hello,Allô,Bonjour", "en"),
        Err(LocalizationSourceError::Csv(_))
    ));
}

#[test]
fn po_localization_handles_multiline_escapes_context_and_plural_indices() {
    let po = r#"
msgid ""
msgstr ""
"Language: en\n"
"Plural-Forms: nplurals=2; plural=(n != 1);\n"

#. A button
msgctxt "but"
"ton"
msgid "op"
"en"
msgstr ""
"Open, \"{name}\"!\n"
"Path: a\\b\t\xC3\251"
msgid "gem"
msgid_plural "gems"
msgstr[0] "{count} gem"
msgstr[1] ""
"{count} gems"

#, fuzzy, c-format
msgid "fuzzy"
msgstr "Check later"

#, fuzzy
#~ msgid "obsolete"
#~ msgstr "Old"
msgid "active"
msgstr "Keep this"

msgid "untranslated"
msgstr ""
"#;
    let catalog = parse_po_localization(po, "en").unwrap().into_catalog();
    assert_eq!(
        catalog.keys().collect::<Vec<_>>(),
        ["active", "button\x04open", "gem"]
    );
    let mut loc = Localization::default();
    loc.register_catalog(catalog);
    assert_eq!(
        loc.tr_args("button\x04open", &[("name", "Jo")]).unwrap(),
        "Open, \"Jo\"!\nPath: a\\b\té"
    );
    assert_eq!(loc.tr_plural("gem", 1, &[]).unwrap(), "1 gem");
    assert_eq!(loc.tr_plural("gem", 2, &[]).unwrap(), "2 gems");
}

#[test]
fn po_localization_imports_all_locale_forms() {
    let po = r#"
msgid "gem"
msgid_plural "gems"
msgstr[2] "many"
msgstr[0] "one"
msgstr[1] "few"
"#;
    let catalog = parse_po_localization(po, "ru").unwrap().into_catalog();
    let locale = catalog.locale().clone();
    let mut loc = Localization::new(locale.clone(), locale);
    loc.register_catalog(catalog);
    assert_eq!(loc.tr_plural("gem", 1, &[]).unwrap(), "one");
    assert_eq!(loc.tr_plural("gem", 3, &[]).unwrap(), "few");
    assert_eq!(loc.tr_plural("gem", 5, &[]).unwrap(), "many");
    assert_eq!(loc.tr("gem"), "many");
}

#[test]
fn po_localization_rejects_malformed_messages() {
    for po in [
        "\"orphan\"",
        "msgid \"missing translation\"",
        "msgid \"a\"\nmsgstr \"bad\\q\"",
        "msgid \"a\"\nmsgstr \"bad\\xff\"",
        "msgid \"a\"\nmsgstr \"b\"\nmsgid \"a\"\nmsgstr \"c\"",
        "msgid \"a\"\nmsgid_plural \"b\"\nmsgstr[0] \"one\"\nmsgstr[2] \"other\"",
        "msgid \"a\"\nmsgid_plural \"b\"\nmsgstr[0] \"one\"\nmsgstr[0] \"duplicate\"",
    ] {
        assert!(
            matches!(
                parse_po_localization(po, "en"),
                Err(LocalizationSourceError::Po { .. })
            ),
            "{po}"
        );
    }
}

#[test]
fn po_rejects_deeply_wrapped_supported_plural_expressions() {
    let po = format!(
        r#"msgid ""
msgstr ""
"Plural-Forms: nplurals=2; plural={}n!=1{};\n"
"#,
        "(".repeat(65_536),
        ")".repeat(65_536),
    );
    let error = parse_po_localization(&po, "en").unwrap_err().to_string();
    assert!(error.contains("unsupported Plural-Forms expression"));
    assert!(error.len() < 512);
}

#[test]
fn po_localization_rejects_plural_headers_that_reorder_the_forms() {
    let po = r#"#, fuzzy
msgid ""
msgstr ""
"Plural-Forms: nplurals=2; plural=(n == 1 ? 1 : 0);\n"

msgid "gem"
msgid_plural "gems"
msgstr[0] "many"
msgstr[1] "one"
"#;
    let error = parse_po_localization(po, "en").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported Plural-Forms expression")
    );
}

#[test]
fn parse_po_entries_shares_exact_lexer_and_validation_rules() {
    let po = "\u{feff}\
msgid \"\"
msgstr \"\"
\"Content-Type: text/plain; charset=UTF-8\\n\"

#, fuzzy
msgid \"draft\"
msgstr \"skip me\"

#, fuzzy
#~ msgid \"old\"
#~ msgstr \"obsolete\"
msgctxt \"ui\"
msgid \"ok\"
msgstr \"\\xC3\\251\\344\\270\\255\"

msgid \"item\"
msgid_plural \"items\"
msgstr[1] \"many\"
msgstr[0] \"one\"
";
    let entries = parse_po_entries(po).unwrap();
    assert_eq!(entries.len(), 3);
    assert!(entries[0].is_header());
    assert_eq!(entries[1].context.as_deref(), Some("ui"));
    assert_eq!(entries[1].id, "ok");
    assert!(!entries[1].fuzzy);
    assert_eq!(
        entries[1].translation,
        PoTranslation::Singular("é中".into())
    );
    assert_eq!(
        entries[2].translation,
        PoTranslation::Plural {
            plural_id: "items".into(),
            forms: std::collections::BTreeMap::from([(0, "one".into()), (1, "many".into())]),
        }
    );

    // Malformed ordering, duplicates, missing msgstr, gaps, and byte overflow all fail cleanly.
    for bad in [
        "msgstr \"before_id\"\nmsgid \"a\"\n",
        "msgid \"a\"\nmsgstr \"x\"\nmsgstr \"y\"\n",
        "msgid \"a\"\nmsgid_plural \"b\"\nmsgstr[0] \"one\"\nmsgstr[2] \"gap\"\n",
        "msgid \"a\"\nmsgid_plural \"b\"\n",
        "msgid \"a\"\nmsgstr \"\\x100\"\n",
    ] {
        assert!(
            matches!(
                parse_po_entries(bad),
                Err(LocalizationSourceError::Po { .. })
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn po_localization_streams_and_fails_fast_on_invalid_plural_header_or_entry_limit() {
    use std::fmt::Write as _;

    // Invalid Plural-Forms header fails immediately before scanning malformed trailing lines.
    let bad_header_then_garbage = r#"msgid ""
msgstr ""
"Plural-Forms: nplurals=2; plural=(n == 1 ? 1 : 0);\n"

"trailing_orphan_would_fail_lexer"
"#;
    let header_err = parse_po_localization(bad_header_then_garbage, "en").unwrap_err();
    assert!(
        header_err
            .to_string()
            .contains("unsupported Plural-Forms expression"),
        "{header_err}"
    );

    // Exceeding MAX_LOC_ENTRIES fails immediately without scanning malformed trailing lines
    // or materializing a full `Vec<PoEntry>` first.
    let mut over_limit = String::with_capacity((MAX_LOC_ENTRIES + 2) * 28);
    for index in 0..=MAX_LOC_ENTRIES {
        let _ = writeln!(over_limit, "msgid \"{index}\"\nmsgstr \"x\"");
    }
    over_limit.push_str("\n\"trailing_orphan_would_fail_lexer\"\n");
    assert!(over_limit.len() <= MAX_LOCALIZATION_SOURCE_BYTES);
    assert!(matches!(
        parse_po_localization(&over_limit, "en"),
        Err(LocalizationSourceError::Catalog(
            LocalizationCatalogError::TooManyEntries
        ))
    ));
}
