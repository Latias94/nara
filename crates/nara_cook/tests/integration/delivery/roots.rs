use nara_asset::{
    AssetSourcePath,
    cooked::{AssetBuildManifest, SegmentId},
};
use nara_content::{
    loc::{LocEntry, LocalizationCatalog},
    table::DataTableAsset,
};

use nara_cook::{
    check::{CheckOptions, check_project, check_project_with_options},
    project::read_project_manifest,
};

use super::*;

#[test]
fn delivery_resolves_paths_and_uuids_and_honors_both_ignore_sources() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("content");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(project.join(".naraignore"), "*.po\n").unwrap();
    fs::write(assets.join("ignored.po"), "invalid catalog").unwrap();
    fs::write(assets.join("ignored.po.meta"), "invalid meta").unwrap();
    fs::write(assets.join("ignored.csv"), "invalid table").unwrap();
    fs::write(assets.join("ignored.csv.meta"), "invalid meta").unwrap();
    fs::write(
        assets.join("entry.scene.ron"),
        format!(r#"Scene(version: 1, id: "{ENTRY}", entities: [])"#),
    )
    .unwrap();
    for (name, id, importer) in [
        ("entry.scene.ron", ENTRY, "nara.scene"),
        ("manual.txt", UNUSED, "nara.raw"),
        ("boot.txt", PNG, "nara.raw"),
    ] {
        if importer == "nara.raw" {
            fs::write(assets.join(name), name).unwrap();
        }
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let manifest_path = project.join("nara.toml");
    let manifest = format!(
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[paths]\nassets = 'content'\nignore = ['ignored.csv']\n\
         [delivery]\nscenes = ['content/entry.scene.ron']\nassets = ['{UNUSED}']\nboot_assets = ['boot.txt']\n",
    );
    fs::write(&manifest_path, &manifest).unwrap();
    assert!(check_project(project).unwrap().is_empty());
    let delivery = read_project_manifest(project).unwrap().delivery.unwrap();
    assert_eq!(delivery.scenes, [ENTRY.parse::<AssetId>().unwrap()]);
    let boot = AssetProductRef::primary(PNG.parse().unwrap());
    assert_eq!(delivery.boot_assets, [boot.source_id()]);

    fs::write(assets.join("unrelated.txt"), "text").unwrap();
    fs::write(assets.join("unrelated.txt.meta"), "invalid meta").unwrap();
    assert!(read_project_manifest(project).is_ok());
    assert!(!check_project(project).unwrap().is_empty());
    fs::remove_file(assets.join("unrelated.txt.meta")).unwrap();
    fs::remove_file(assets.join("unrelated.txt")).unwrap();
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = NpakArchive::open(report.archive).unwrap();
    assert_eq!(
        archive.resolve_path(&AssetSourcePath::new("boot.txt").unwrap()),
        Some(boot.source_id())
    );
    let index =
        AssetBuildManifest::decode(&fs::read(report.segmented.unwrap().manifest).unwrap()).unwrap();
    assert_eq!(index.index().get(&boot).unwrap().segment, SegmentId::BOOT);
    assert_ne!(
        index
            .index()
            .get(&AssetProductRef::primary(UNUSED.parse().unwrap()))
            .unwrap()
            .segment,
        SegmentId::BOOT
    );

    fs::write(&manifest_path, manifest.replace("boot.txt", "unknown.txt")).unwrap();
    let diagnostics = check_project(project).unwrap();
    assert_eq!(diagnostics[0].code, "nara.manifest.unknown_delivery_asset");
    for error in [
        read_project_manifest(project).unwrap_err().to_string(),
        cook().unwrap_err().to_string(),
    ] {
        assert!(
            error.contains("boot_assets") && error.contains("unknown.txt"),
            "{error}"
        );
    }
}

#[test]
fn stock_importers_cook_standalone_materials_and_explicit_csv_and_po_roles() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let root = project.join("assets");
    fs::create_dir(&root).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(project.join("nara.toml"),
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['surface.mat3d.ron', 'items.csv', 'keys.csv', 'menu.csv', 'menu.po']\n",
    ).unwrap();
    fs::write(
        root.join("surface.mat3d.ron"),
        "(shading_model: Unlit, roughness: 0.75)",
    )
    .unwrap();
    for (path, id, importer, settings, content) in [
        (
            "items.csv",
            PNG,
            "nara.csv-table",
            r#"(table_id: "items", primary_key: "id")"#,
            "id,cost\n1,35\n",
        ),
        (
            "menu.csv",
            MATERIAL,
            "nara.csv-loc",
            r#"(locale: "fr")"#,
            "key,text,fr\nopen,Open,Ouvrir\n",
        ),
        (
            "menu.po",
            SHADER,
            "nara.po-loc",
            r#"(locale: "es")"#,
            "msgid \"open\"\nmsgstr \"Abrir\"\n",
        ),
    ] {
        fs::write(root.join(path), content).unwrap();
        fs::write(
            root.join(format!("{path}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
        )
        .unwrap();
    }
    let keys_meta = format!(
        r#"AssetMeta(id: "{UNUSED}", importer: "nara.csv-table", settings: (
        table_id: "keys", primary_key: "id",
        columns: Some([(name: "id", kind: String), (name: "item", kind: AssetRef, required: true)]),
    ))"#
    );
    fs::write(
        root.join("keys.csv"),
        format!("id,item\n001,{PNG}\n1,{PNG}\n"),
    )
    .unwrap();
    fs::write(root.join("keys.csv.meta"), &keys_meta).unwrap();
    let diagnostics =
        check_project_with_options(project, CheckOptions { fix_sidecars: true }).unwrap();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, "nara.assets.sidecar_created");
    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(report.archive).unwrap();
    let material_id = archive
        .resolve_path(&AssetSourcePath::new("surface.mat3d.ron").unwrap())
        .unwrap();
    assert_eq!(diagnostics[0].asset_id, Some(material_id));
    let material = nara_asset::model::Material3dAsset::from_cooked(
        &archive
            .read_kind(material_id, NpakEntryKind::Material3d)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        material.descriptor().shading_model,
        nara_asset::model::ShadingModel3d::Unlit
    );
    assert_eq!(material.descriptor().roughness, 0.75);
    let table = DataTableAsset::from_cooked(
        &archive
            .read_kind(PNG.parse().unwrap(), NpakEntryKind::DataTable)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(table.get_u64(1).unwrap().decode::<u64>("cost").unwrap(), 35);
    assert!(table.columns().iter().all(|column| column.required));
    let keys = DataTableAsset::from_cooked(
        &archive
            .read_kind(UNUSED.parse().unwrap(), NpakEntryKind::DataTable)
            .unwrap(),
    )
    .unwrap();
    for id in ["001", "1"] {
        assert_eq!(
            keys.get_str(id)
                .unwrap()
                .decode::<AssetProductRef>("item")
                .unwrap(),
            AssetProductRef::primary(PNG.parse().unwrap())
        );
    }
    for (id, label) in [(MATERIAL, "Ouvrir"), (SHADER, "Abrir")] {
        let catalog = LocalizationCatalog::from_cooked(
            &archive
                .read_kind(id.parse().unwrap(), NpakEntryKind::LocalizationCatalog)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(catalog.get("open"), Some(&LocEntry::Text(label.into())));
    }

    fs::write(
        root.join("keys.csv.meta"),
        keys_meta.replace("primary_key: \"id\"", "primary_key: \"absent\""),
    )
    .unwrap();
    fs::write(
        project.join("nara.toml"),
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['items.csv']\n",
    )
    .unwrap();
    let diagnostics = check_project(project).unwrap();
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.code == "nara.import.tabular")
    );
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.code == "nara.manifest.wrong_scene_kind")
    );
}
