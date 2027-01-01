use super::*;
use nara_asset::{AssetPathScope, ProjectAssetDatabase, source::ProjectAssetSource};
use nara_core::vfs::DirAssetSource;
use std::{fs, path::Path};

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

fn write_asset(root: &Path, name: &str, bytes: &[u8], id: &str, importer: &str) {
    let path = root.join("assets").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    fs::write(
        root.join("assets").join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn import_document(root: &Path, source: &str) -> Result<ImportedBundle, ImportError> {
    write_asset(
        root,
        "hud.fret",
        source.as_bytes(),
        "0193a100-1111-7000-8000-000000000203",
        FRET_DOCUMENT_IMPORTER,
    );
    let directory = DirAssetSource::new(root).unwrap();
    let asset_root = AssetSourcePath::new("assets").unwrap();
    let scan = ProjectAssetDatabase::scan_read_only(&directory, std::slice::from_ref(&asset_root))
        .unwrap();
    let indexed = ProjectAssetSource::new(&directory, &scan.database);
    let meta = scan
        .database
        .record_for_path(&AssetSourcePath::new("assets/hud.fret").unwrap())
        .unwrap()
        .meta()
        .unwrap();
    DocumentImporter.import(
        source.as_bytes(),
        &ImportContext::new(meta, "development")
            .with_project_source(&indexed, AssetPathScope::under(asset_root)),
    )
}

#[test]
fn cook_resolves_nested_atlas_directories_and_sprite_keys() {
    let project = tempfile::tempdir().unwrap();
    let descriptor = "theme.atlas.json/hud.atlas.json";
    let id = "0193a100-1111-7000-8000-000000000204";
    write_asset(
        project.path(),
        descriptor,
        br#"{"frames":{"badges.atlas.json/alert":{"frame":{"x":0,"y":0,"w":8,"h":8}}},"meta":{"image":"hud.png","size":{"w":8,"h":8}}}"#,
        id,
        FRET_ATLAS_IMPORTER,
    );
    let product = import_document(project.path(), r#"@fret(1)
export component Hud() {
    sprite(w: 8px, h: 8px, texture: asset("theme.atlas.json/hud.atlas.json/badges.atlas.json/alert"))
}"#).unwrap();
    let document = FretDocumentAsset::from_cooked(&product.primary().bytes).unwrap();
    let link = document.resource(descriptor).unwrap();
    assert_eq!(link.kind, NpakEntryKind::FretAtlas);
    assert_eq!(link.product, AssetProductRef::primary(id.parse().unwrap()));
}

#[test]
fn cook_rejects_two_audio_resources_with_the_same_cue_name() {
    let project = tempfile::tempdir().unwrap();
    // The Fret compiler checks audio signatures. The importer must detect the
    // name collision before delivery decodes the linked audio products.
    for (name, bytes, id) in [
        (
            "click.wav",
            b"RIFF\0\0\0\0WAVE".as_slice(),
            "0193a100-1111-7000-8000-000000000205",
        ),
        (
            "click.ogg",
            b"OggS".as_slice(),
            "0193a100-1111-7000-8000-000000000206",
        ),
    ] {
        write_asset(project.path(), name, bytes, id, nara_asset::AUDIO_IMPORTER);
    }
    let error = import_document(
        project.path(),
        r#"@fret(1)
const wave: AssetRef<Cue> = "click.wav"
const vorbis: AssetRef<Cue> = "click.ogg"
export component Hud() {
    row {
        button(label: "First", cue_asset: wave)
        button(label: "Second", cue_asset: vorbis)
    }
}"#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("audio cue 'click'"), "{error}");
    assert!(
        error.contains("click.ogg") && error.contains("click.wav"),
        "{error}"
    );
}

#[test]
fn preview_and_check_share_child_diagnostics_and_io_errors() {
    let entry = b"@fret(1)\nimport \"./panel.fret\" as child\nexport component Hud() {\n    child::Panel()\n}\n";
    let read = |path: &str| {
        Ok(match path {
            "ui/hud.fret" => Some(entry.to_vec()),
            "ui/panel.fret" => {
                Some(b"@fret(1)\r\nexport component Panel() {\r\n    frame(w: )\r\n}".to_vec())
            }
            _ => None,
        })
    };
    let (diagnostics, _) = check_fret_project_source("ui/hud.fret", entry, read);
    let error = compile_fret_project_blueprint("ui/hud.fret", read).unwrap_err();
    assert_eq!(error.diagnostics, diagnostics);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.path == "ui/panel.fret" && d.line.is_some())
    );
    let error = compile_fret_project_blueprint("ui/hud.fret", |_| {
        Err(io::ErrorKind::PermissionDenied.into())
    })
    .unwrap_err();
    assert_eq!(
        error.read_source.unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn package_normalizes_only_utf8_documents_at_entry_and_import() {
    for (raw, expected) in [
        (&b"a\r\nb"[..], &b"a\nb"[..]),
        (&b"a\r\n\xff"[..], &b"a\r\n\xff"[..]),
    ] {
        let package = ProjectPackage::new("entry.fret", Some(raw), |_, _| Ok(Some(raw.to_vec())));
        for path in ["project/src/entry.fret", "project/src/dependency.fret"] {
            assert_eq!(package.read_bytes(path).unwrap(), expected);
        }
        assert_eq!(package.read_bytes("project/asset.png").unwrap(), raw);
    }
}
