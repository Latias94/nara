use super::*;

#[test]
fn only_ui_shader_suffixes_are_fret_resources() {
    for path in ["effects/pulse.ui.wgsl", "effects/pulse.UI.WESL"] {
        assert_eq!(
            referenced_kind(path).unwrap(),
            Some(NpakEntryKind::FretShader)
        );
    }
    for path in ["effects/pulse.wgsl", "effects/pulse.wesl"] {
        assert!(referenced_kind(path).is_err());
    }
}

#[test]
fn cook_validates_material_parameters_and_shader_dependencies() {
    use nara_asset::{AssetPathScope, ProjectAssetDatabase, source::ProjectAssetSource};
    use nara_core::vfs::DirAssetSource;
    use std::fs;

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let write = |name: &str, body: &str, id: &str, importer: &str| {
        fs::write(assets.join(name), body).unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    };
    write(
        "shader.ui.wgsl",
        "shader bytes",
        "0193a100-1111-7000-8000-000000000201",
        FRET_SHADER_IMPORTER,
    );
    write(
        "wrong.ui.wgsl",
        "raw bytes",
        "0193a100-1111-7000-8000-000000000202",
        nara_asset::RAW_IMPORTER,
    );
    let root = AssetSourcePath::new("assets").unwrap();
    let dir = DirAssetSource::new(project.path()).unwrap();
    for (name, params, expected) in [
        (
            "shader.ui.wgsl",
            ", params: { radius: 4px }",
            Some("has parameters"),
        ),
        (
            "sprite.png",
            "",
            Some("must name a .ui.wgsl or .ui.wesl shader"),
        ),
        (
            "unknown",
            "",
            Some("must name a .ui.wgsl or .ui.wesl shader"),
        ),
        (
            "missing.ui.wgsl",
            "",
            Some("could not resolve a FretShader asset"),
        ),
        (
            "wrong.ui.wgsl",
            "",
            Some("requires importer 'nara.fret-shader'"),
        ),
        ("shader.ui.wgsl", ", params: {}", None),
    ] {
        let source = format!(
            "@fret(1)\nexport component Panel() {{\n    frame(w: 20px) @material(\"{name}\"{params})\n}}\n"
        );
        write(
            "panel.fret",
            &source,
            "0193a100-1111-7000-8000-000000000203",
            FRET_DOCUMENT_IMPORTER,
        );
        let scan = ProjectAssetDatabase::scan_read_only(&dir, std::slice::from_ref(&root)).unwrap();
        let indexed = ProjectAssetSource::new(&dir, &scan.database);
        let meta = scan
            .database
            .record_for_path(&AssetSourcePath::new("assets/panel.fret").unwrap())
            .unwrap()
            .meta()
            .unwrap();
        let context = ImportContext::new(meta, "development")
            .with_project_source(&indexed, AssetPathScope::under(root.clone()));
        let result = DocumentImporter.import(source.as_bytes(), &context);
        if let Some(expected) = expected {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("panel.fret:3:20"), "{error}");
            assert!(error.contains(name) && error.contains(expected), "{error}");
        } else {
            let product = result.unwrap();
            let document = FretDocumentAsset::from_cooked(&product.primary().bytes).unwrap();
            assert_eq!(
                document.resource(name).unwrap().kind,
                NpakEntryKind::FretShader
            );
        }
    }
}
