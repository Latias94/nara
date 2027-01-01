//! The featureless grid must stay usable without activating any engine graph.
const MANIFEST: &str = include_str!("../Cargo.toml");

#[test]
fn featureless_grid_has_no_normal_or_build_dependencies() {
    assert_eq!(env!("CARGO_PKG_NAME"), "nara_gridmap_3d");
    check_manifest(MANIFEST).unwrap();
}

#[test]
fn required_dependencies_are_rejected_on_every_target() {
    for table in [
        "dependencies",
        "build-dependencies",
        r#"target.'cfg(target_arch = "wasm32")'.dependencies"#,
        r#"target.wasm32-unknown-unknown.build-dependencies"#,
    ] {
        for value in [
            r#""1""#,
            "{ workspace = true } # optional = true",
            "{ optional = false, workspace = true }",
        ] {
            assert!(check_manifest(&format!("{MANIFEST}\n[{table}]\nextra = {value}")).is_err());
        }
    }
    assert!(
        check_manifest(&MANIFEST.replace(
            r#"default = ["runtime"]"#,
            r#"default = ["runtime", "serde"]"#
        ))
        .is_err()
    );
}

// Deliberately accept only the manifest's single-line inline dependency tables.
// Unknown dependency syntax must fail closed, even on targets the runner never builds.
fn check_manifest(source: &str) -> Result<(), &str> {
    let mut table = "";
    let mut runtime_default = false;
    for raw in source.lines() {
        let line = raw.split('#').next().unwrap().trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            table = header.trim();
            if let Some(target) = table.strip_prefix("target.") {
                table = target.rsplit('.').next().unwrap().trim();
                if !matches!(
                    table,
                    "dependencies" | "build-dependencies" | "dev-dependencies"
                ) {
                    return Err(line);
                }
            }
            if !matches!(
                table,
                "package" | "features" | "dev-dependencies" | "dependencies" | "build-dependencies"
            ) {
                return Err(line);
            }
            continue;
        }
        match table {
            "dependencies" | "build-dependencies" => {
                let (name, value) = line.split_once('=').ok_or(line)?;
                let value = value
                    .trim()
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                    .ok_or(line)?;
                // Only commas outside strings can introduce an option. Reject
                // escaped keys and nested tables instead of guessing their meaning.
                let mut quote = None;
                let mut fields = value.split(|c| match c {
                    '\'' | '"' if quote.is_none() => {
                        quote = Some(c);
                        false
                    }
                    c if quote == Some(c) => {
                        quote = None;
                        false
                    }
                    ',' if quote.is_none() => true,
                    _ => false,
                });
                if name.contains('.')
                    || value.contains(['{', '}', '\\'])
                    || !fields.any(|field| {
                        field.split_once('=').is_some_and(|(key, value)| {
                            key.trim() == "optional" && value.trim() == "true"
                        })
                    })
                {
                    return Err(line);
                }
            }
            "features" => {
                if let Some((key, value)) = line.split_once('=')
                    && key.trim() == "default"
                {
                    runtime_default = value.trim() == r#"["runtime"]"#;
                }
            }
            "package" | "dev-dependencies" => (),
            _ => return Err(line),
        }
    }
    runtime_default
        .then_some(())
        .ok_or("expected only runtime by default")
}
