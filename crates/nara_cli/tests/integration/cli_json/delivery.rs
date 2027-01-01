use super::*;

#[test]
fn delivery_json_preserves_missing_product_and_owner_coordinates() {
    use nara_asset::AssetProductRef;

    const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
    const SOURCE: &str = "0193f300-657f-7000-8000-000000000102";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, &format!("[delivery]\nscenes = ['{SCENE}']\n"));
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = 'cli-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let reference = AssetProductRef::named(SOURCE.parse().unwrap(), "missing-mesh").unwrap();
    let asset = |path, id, importer, data: &str| {
        fs::write(root.join("assets").join(path), data).unwrap();
        fs::write(
            root.join("assets").join(format!("{path}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    };
    asset("mesh.bin", SOURCE, "nara.raw", "primary product only");
    asset(
        "entry.scene.ron",
        SCENE,
        "nara.scene",
        &format!(
            r#"Scene(version: 1, id: "{SCENE}", entities: [(
                id: "0193f300-657f-7000-8000-000000000103", name: "Mesh",
                components: {{"nara.Mesh3d": "product:{reference}"}},
            )])"#
        ),
    );

    for options in [
        &["build", "--json"][..],
        &["export", "--out", "dist", "--trusted", "--json"],
    ] {
        let output = cli(root).args(options).bounded_output();
        let failed = payload(&output, false);
        assert_eq!(failed["ok"], false);
        let diagnostic = &failed["diagnostics"][0];
        assert_eq!(diagnostic["code"], "nara.delivery.missing_product");
        assert_eq!(diagnostic["severity"], "error");
        assert_eq!(diagnostic["asset_id"], SOURCE);
        assert_eq!(diagnostic["path"], "assets/mesh.bin");
        assert_eq!(diagnostic["owner_path"], "assets/entry.scene.ron");
        assert_eq!(
            diagnostic["product_ref"],
            serde_json::to_value(reference).unwrap()
        );
        let owner = AssetProductRef::primary(SCENE.parse().unwrap());
        assert_eq!(
            diagnostic["owner_ref"],
            serde_json::to_value(owner).unwrap()
        );
    }
}

#[test]
fn inspect_export_profile_matches_library_and_reports_invalid_selections() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(
        root,
        r#"[delivery]
default_preset = "site"
[delivery.presets.site]
target = "web"
features = ["gpu", "web"]
feature_tags = ["low", "gpu.etc2"]
texture_profile = "etc2"
audio_profile = "opus"
max_segment_mib = 4
[delivery.presets.phone]
target = "android"
"#,
    );
    let expected =
        nara_project::workflow::resolve_export_profile(root, Some("site"), None).unwrap();
    let run = |args: &[&str]| {
        cli(root)
            .env("CARGO", root.join("no-cargo"))
            .args(["inspect", "export-profile", "--json"])
            .args(args)
            .bounded_output()
    };
    for args in [&[][..], &["--preset=site", "--target", "web"]] {
        let output = run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = payload(&output, true);
        for (key, value) in serde_json::to_value(&expected)
            .unwrap()
            .as_object()
            .unwrap()
        {
            assert_eq!(&actual[key], value);
        }
    }
    for (arg, message) in [
        ("--preset=missing", "unknown export preset"),
        ("--preset=phone", "unsupported export target"),
        ("--target=host", "conflicting"),
    ] {
        let report = payload(&run(&[arg]), false);
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.delivery.export_profile"
        );
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(message)
        );
    }
    assert!(!root.join(".nara").exists());
}

pub(super) fn exercise_trusted_delivery() {
    use nara_reflect::ComponentSchemaCatalog;

    const RAW: &str = "0193f300-657f-7000-8000-000000000104";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    const PNG: &str = "0193f300-657f-7000-8000-000000000105";
    const MODEL: &str = "0193f300-657f-7000-8000-000000000106";
    let model = if cfg!(feature = "baozi-importer") {
        format!(",'{MODEL}'")
    } else {
        String::new()
    };
    project(
        root,
        &format!(
            "[delivery]\nassets = ['{RAW}','{PNG}'{model}]\nfeatures = ['desktop']\nextra_files = ['deploy/runtime', 'guest.dll']\n[delivery.presets.release]\ntarget='host'\nfeatures=['publish']\nfeature_tags=['hd']\ntexture_profile='bc7'\naudio_profile='pcm'\n[delivery.presets.browser]\ntarget='web'\nfeatures=['publish']\ntexture_profile='etc2'\n"
        ),
    );
    let png = nara_asset::image::encode_rgba8_png(8, 8, &[30, 40, 50, 255].repeat(64)).unwrap();
    fs::write(root.join("assets/color.png"), png).unwrap();
    fs::write(
        root.join("assets/color.png.meta"),
        format!(r#"AssetMeta(id:"{PNG}",importer:"nara.image",settings:())"#),
    )
    .unwrap();
    #[cfg(feature = "baozi-importer")]
    {
        let mtl = "0193f300-657f-7000-8000-000000000107";
        for (file, id, importer, contents) in [
            (
                "mesh.obj",
                MODEL,
                "nara.baozi",
                "mtllib mesh.mtl\no Mesh\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nusemtl Paint\nf 1/1 2/2 3/3\n",
            ),
            (
                "mesh.mtl",
                mtl,
                "nara.raw",
                "newmtl Paint\nKd 1 1 1\nmap_Kd color.png\n",
            ),
        ] {
            fs::write(root.join("assets").join(file), contents).unwrap();
            fs::write(
                root.join(format!("assets/{file}.meta")),
                format!(r#"AssetMeta(id:"{id}",importer:"{importer}",settings:())"#),
            )
            .unwrap();
        }
    }
    fs::create_dir_all(root.join("deploy/runtime/data")).unwrap();
    fs::write(
        root.join("deploy/runtime/data/settings.bin"),
        b"runtime data",
    )
    .unwrap();
    fs::write(root.join("deploy/private.bin"), b"not part of the bundle").unwrap();
    fs::write(root.join("guest.dll"), b"guest library").unwrap();
    fs::write(root.join("assets/data.bin"), b"abcd").unwrap();
    fs::write(root.join("assets/unused.bin"), b"unused and unregistered").unwrap();
    let cargo = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&cargo).unwrap();
    fs::write(
        cargo,
        format!("{manifest}\n[features]\ndesktop = []\npublish = ['nested']\nnested = []\n"),
    )
    .unwrap();
    fs::write(
        root.join("assets/data.bin.meta"),
        format!(r#"AssetMeta(id: "{RAW}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    fs::create_dir_all(root.join("src/bin")).unwrap();
    let catalog = ComponentSchemaCatalog::default().to_json_string().unwrap();
    fs::write(
        root.join("src/bin/nara_schema.rs"),
        format!(
            r#"fn main() {{
                eprintln!("schema exporter log");
                if std::env::var_os("NARA_TEST_NOISY_SCHEMA").is_some() {{
                    let log_line = "schema exporter log ".repeat(400);
                    for _ in 0..512 {{ eprintln!("{{log_line}}"); }}
                }}
                println!("{{}}", {catalog:?});
            }}"#
        ),
    )
    .unwrap();
    let game = root.join("src/bin/game.rs");
    fs::write(&game, "fn main() { let inspection_warning = 42; }").unwrap();
    let target = FixtureTarget::new("cli-trusted-delivery");
    let run = |options: &[&str]| {
        cli(root)
            .env("CARGO_TARGET_DIR", target.as_ref())
            .args(options)
            .bounded_output()
    };

    let shared = root.join(nara_cook::schema::SCHEMA_CACHE_PATH);
    for preset in ["browser", "release"] {
        let result = run(&["build", "--trusted", "--preset", preset, "--json"]);
        payload(&result, true);
        assert!(String::from_utf8_lossy(&result.stderr).contains("schema exporter log"));
        assert!(!shared.exists(), "{preset} seeded authoring.json");
        payload(&run(&["build", "--json"]), true);
        assert!(!shared.exists());
    }
    let cooked = run(&["build", "--trusted", "--json"]);
    assert!(shared.exists());
    let report = payload(&cooked, true);
    assert_eq!(report["ok"], true);
    assert!(report["assets"].as_u64().unwrap() >= 2);
    assert!(String::from_utf8_lossy(&cooked.stderr).contains("schema exporter log"));
    let lockfile = fs::read(root.join("Cargo.lock")).unwrap();

    let targeted = payload(
        &run(&["build", "--preset", "release", "--trusted", "--json"]),
        true,
    );
    let exported = run(&[
        "export",
        "--preset",
        "release",
        "--trusted",
        "--out",
        "dist",
        "--json",
    ]);
    let report = payload(&exported, true);
    assert_eq!(report["ok"], true);
    assert_eq!(targeted["export_profile"], report["export_profile"]);
    for data in [&targeted, &report] {
        use nara_asset::{
            NpakEntryKind,
            cooked::NpakArchive,
            image::{ImageAsset, ImageFormat},
        };
        let descriptor = &data["texture_package"];
        assert_eq!(descriptor["kind"], "NpakArchive");
        assert_eq!(
            descriptor["required"],
            serde_json::json!({"bc":true,"astc":false,"etc2":false})
        );
        assert_eq!(descriptor["source"], data["archive"]);
        let path = Path::new(descriptor["source"].as_str().unwrap());
        assert_eq!(
            descriptor["archive_digest"],
            blake3::hash(&fs::read(path).unwrap()).to_hex().as_str()
        );
        let archive = NpakArchive::open(path).unwrap();
        let images = archive
            .entries()
            .iter()
            .filter(|e| e.kind == NpakEntryKind::Image)
            .map(|e| e.reference())
            .collect::<Vec<_>>();
        assert!(
            images
                .iter()
                .any(|r| r.is_primary() && r.source_id().to_string() == PNG)
        );
        #[cfg(feature = "baozi-importer")]
        assert!(
            images
                .iter()
                .any(|r| !r.is_primary() && r.source_id().to_string() == MODEL)
        );
        for &image in &images {
            assert_eq!(
                ImageAsset::from_cooked(&archive.read_product(image).unwrap())
                    .unwrap()
                    .format(),
                ImageFormat::Bc7
            );
        }
        if let Some(manifest_path) = data["asset_manifest"].as_str() {
            let path = Path::new(manifest_path);
            let manifest =
                nara_asset::cooked::AssetBuildManifest::decode(&fs::read(path).unwrap()).unwrap();
            let mut packed = std::collections::BTreeSet::new();
            for (index, segment) in std::iter::once(manifest.boot())
                .chain(manifest.segments())
                .enumerate()
            {
                let file = path.parent().unwrap().join(segment.relative_url());
                assert_eq!(segment.digest, blake3::hash(&fs::read(&file).unwrap()));
                let part = NpakArchive::open(file).unwrap();
                for entry in part
                    .entries()
                    .iter()
                    .filter(|e| e.kind == NpakEntryKind::Image)
                {
                    assert_ne!(index, 0);
                    let id = entry.reference();
                    assert!(packed.insert(id));
                    assert_eq!(
                        archive.read_product(id).unwrap(),
                        part.read_product(id).unwrap()
                    );
                }
            }
            assert_eq!(packed, images.into_iter().collect());
        } else {
            assert!(data["executable"].is_string());
        }
    }
    assert_eq!(
        targeted["texture_package"]["required"],
        report["texture_package"]["required"]
    );
    let inspected = run(&["inspect", "export-profile", "--preset=release", "--json"]);
    assert!(inspected.status.success());
    let profile = payload(&inspected, true);
    for (key, value) in report["export_profile"].as_object().unwrap() {
        assert_eq!(&profile[key], value);
    }
    assert_eq!(report["build"]["lockfile_policy"], "locked");
    assert_eq!(
        report["build"]["features"],
        serde_json::json!(["nested", "publish"])
    );
    assert_eq!(
        report["build"]["lockfile_blake3"],
        blake3::hash(&lockfile).to_hex().as_str()
    );
    assert!(
        report["build"]["toolchain"]
            .as_str()
            .unwrap()
            .starts_with("rustc ")
    );
    assert_eq!(fs::read(root.join("Cargo.lock")).unwrap(), lockfile);
    assert!(!root.join("assets/unused.bin.meta").exists());
    assert!(report["executable"].is_string());
    assert!(root.join("dist/game.npak").is_file());
    assert_eq!(
        fs::read(root.join("dist/guest.dll")).unwrap(),
        b"guest library"
    );
    assert_eq!(
        fs::read(root.join("dist/deploy/runtime/data/settings.bin")).unwrap(),
        b"runtime data"
    );
    assert!(!root.join("dist/deploy/private.bin").exists());
    assert!(String::from_utf8_lossy(&exported.stderr).contains("inspection_warning"));
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["code"] == "nara.build.compiler_warning" && diagnostic["line"] == 1
            })
    );

    for args in [
        &["asset", "schema-refresh", "--trusted", "--json"][..],
        &["build", "--trusted", "--json"],
        &["export", "--trusted", "--json", "--out", "noisy-dist"],
    ] {
        let output = Process::backpressure(
            cli(root)
                .env("CARGO_TARGET_DIR", target.as_ref())
                .env("NARA_TEST_NOISY_SCHEMA", "1")
                .args(args),
        )
        .finish(Duration::from_secs(30));
        assert_eq!(payload(&output, true)["ok"], true);
        assert!(String::from_utf8_lossy(&output.stderr).contains("schema exporter log"));
    }

    fs::write(
        &game,
        "compile_error!(\"delivery compiler marker\"); fn main() {}",
    )
    .unwrap();
    // Force Cargo to compile the edited source even on filesystems with coarse timestamps.
    let failed_target = FixtureTarget::new("cli-failed-delivery");
    let failed = cli(root)
        .env("CARGO_TARGET_DIR", failed_target.as_ref())
        .args(["export", "--trusted", "--out", "failed-dist", "--json"])
        .bounded_output();
    let report = payload(&failed, false);
    assert_eq!(report["ok"], false);
    assert!(String::from_utf8_lossy(&failed.stderr).contains("delivery compiler marker"));
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["code"] == "nara.build.compiler_error" && diagnostic["line"] == 1
            })
    );
}

// macOS APFS/HFS+ reject non-UTF-8 filenames with EILSEQ at the VFS layer.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn delivery_rejects_non_unicode_canonical_roots_before_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(invalid_path());
    fs::create_dir(&root).unwrap();
    project(
        &root,
        "[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n",
    );
    std::os::unix::fs::symlink(&root, tmp.path().join("alias")).unwrap();
    let before = directory_contents(&root);
    for args in [
        &["-p", "alias", "build"][..],
        &["-p", "alias", "export", "--trusted"],
        &["-p", ".", "export", "--trusted", "--out", "alias/dist"],
    ] {
        let output = cli(tmp.path()).args(args).arg("--json").bounded_output();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let report = payload(&output, false);
        assert_eq!(report["receipt"]["applied"], false);
        assert_eq!(report["receipt"]["retry_safe"], true);
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("UTF-8")
        );
        assert_eq!(directory_contents(&root), before);
    }
}
