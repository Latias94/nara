use std::{fs, path::Path, process::Command};

use serde_json::Value;

use nara_cook::test_fixtures::fixture_target;

fn nara(project: &Path, target: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project)
        .env("CARGO_TARGET_DIR", target)
        .env("NARA_SHARED_CACHE_MODE", "off")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn new_infers_a_package_and_the_generated_project_is_the_default_operand() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = fixture_target("workflow-new");
    let created: Value = serde_json::from_str(&nara(
        root,
        &target,
        &[
            "new",
            "Beacon Relay",
            "--nara-checkout",
            checkout.to_str().unwrap(),
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(created["schema_version"], 1);
    assert_eq!(created["ok"], true);
    assert_eq!(created["diagnostics"], serde_json::json!([]));
    assert_eq!(created["template"], "2d");
    assert_eq!(created["package"], "beacon-relay");
    assert_eq!(created["destination"], "Beacon Relay");
    let project = root.join("Beacon Relay");
    let check: Value =
        serde_json::from_str(&nara(&project, &target, &["check", "--json"])).unwrap();
    assert_eq!(check["ok"], true, "{check}");
    let inspect: Value =
        serde_json::from_str(&nara(&project, &target, &["inspect", "project", "--json"])).unwrap();
    assert_eq!(inspect["cargo_package"], "beacon-relay", "{inspect}");
    let migration: Value = serde_json::from_str(&nara(
        &project,
        &target,
        &["migrate", "spatial", "--out", "migration", "--json"],
    ))
    .unwrap();
    assert_eq!(migration["files"], serde_json::json!([]));
    assert!(!project.join("migration").exists());
    let report: Value = serde_json::from_str(&nara(
        root,
        &target,
        &[
            "migrate",
            "camera",
            "--project",
            "Beacon Relay",
            "--out",
            "camera-migration",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(report["changed"], 0);
    assert_eq!(report["blocked"], 0);
    assert!(report["unchanged"].as_u64().unwrap() >= 2);
    assert!(!root.join("camera-migration").exists());
    for (out, blocked) in [("assets/inside", 0), ("outside", 1)] {
        if blocked == 1 {
            fs::write(project.join("assets/main.scene.ron"), "bad scene").unwrap();
        }
        let output = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(&project)
            .env("CARGO_TARGET_DIR", &target)
            .args(["migrate", "camera", "--out", out, "--json"])
            .output()
            .unwrap();
        let failed: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{failed}");
        assert_eq!(failed["failure_kind"], "domain", "{failed}");
        assert_eq!(failed["blocked"], blocked, "{failed}");
        assert_eq!(failed["changed"], 0);
        assert!(failed["unchanged"].is_null());
        assert!(!project.join(out).exists());
    }
    for command in [
        "new", "check", "clean", "inspect", "run", "verify", "mcp", "build", "migrate", "session",
        "capture", "find", "explain", "asset",
    ] {
        assert!(nara(root, &target, &[command, "--help"]).contains(&format!("nara {command}")));
    }
}

#[test]
fn locked_export_requires_a_lockfile_and_only_unlocked_creates_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\n[package]\nname = 'lock-fixture'\nversion = '0.1.0'\nedition = '2024'\ndefault-run = 'lock-fixture'\n",
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Lock Fixture'\nversion = '0.1.0'\n[delivery]\n",
    )
    .unwrap();
    let target = fixture_target("workflow-locked-export");
    let export = |out, flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_NET_OFFLINE", "true")
            .env("NARA_SHARED_CACHE_MODE", "off")
            .args(["build", "export", "--out", out, "--trusted", "--json"])
            .args(flags)
            .output()
            .unwrap()
    };
    let locked = export("locked", &[]);
    let report: Value = serde_json::from_slice(&locked.stdout).unwrap();
    assert_eq!(locked.status.code(), Some(1), "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.delivery.missing_lockfile"
    );
    assert_eq!(report["failure_kind"], "domain");
    assert!(!root.join("Cargo.lock").exists());
    assert!(!root.join("locked").exists());

    let unlocked = export("unlocked", &["--unlocked"]);
    assert!(
        unlocked.status.success(),
        "{}",
        String::from_utf8_lossy(&unlocked.stderr)
    );
    let report: Value = serde_json::from_slice(&unlocked.stdout).unwrap();
    assert_eq!(report["build"]["lockfile_policy"], "unlocked");
    assert!(root.join("Cargo.lock").is_file());

    // A stale lockfile must be rejected as well, before a schema producer can execute.
    let lockfile = fs::read(root.join("Cargo.lock")).unwrap();
    let manifest = root.join("Cargo.toml");
    let spec = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, spec.replace("0.1.0", "0.1.1")).unwrap();
    let stale = export("stale", &[]);
    let report: Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(stale.status.code(), Some(1), "{report}");
    assert_eq!(report["failure_kind"], "domain");
    assert_eq!(fs::read(root.join("Cargo.lock")).unwrap(), lockfile);
    assert!(!root.join("stale").exists());
}

#[test]
fn web_export_rejects_missing_startup_before_publishing() {
    const VERSION: &str = "wasm-bindgen 0.2.130";
    const TARGET: &str = "wasm32-unknown-unknown";
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let target_ready = Command::new(rustc)
        .args(["--print", "target-libdir", "--target", TARGET])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && fs::read_dir(String::from_utf8_lossy(&output.stdout).trim()).is_ok_and(
                    |mut entries| {
                        entries.any(|entry| {
                            entry.is_ok_and(|entry| {
                                entry.file_name().to_string_lossy().starts_with("libstd-")
                            })
                        })
                    },
                )
        });
    let bindgen_ready = Command::new("wasm-bindgen")
        .arg("--version")
        .output()
        .is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == VERSION
        });
    if !target_ready || !bindgen_ready {
        eprintln!("Web export fixture requires {TARGET} and {VERSION}");
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let target = fixture_target("workflow-web-export");
    fs::create_dir(root.join("assets")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\n[package]\nname = 'web-fixture'\nversion = '0.1.0'\nedition = '2024'\ndefault-run = 'web-fixture'\n[dependencies]\nwasm-bindgen = '=0.2.130'\n").unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Web Fixture'\nversion = '0.1.0'\n[delivery]\n",
    )
    .unwrap();
    let main = root.join("src/main.rs");
    let write_main = |name| {
        fs::write(
            &main,
            format!(
                "#[wasm_bindgen::prelude::wasm_bindgen]\npub fn {name}() {{}}\nfn main() {{}}\n"
            ),
        )
        .unwrap()
    };
    write_main("different_start");
    let lock = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["generate-lockfile", "--offline"])
        .output()
        .unwrap();
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );
    let export = || {
        Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_NET_OFFLINE", "true")
            .env("NARA_SHARED_CACHE_MODE", "off")
            .args([
                "build",
                "export",
                "--target",
                "web",
                "--out",
                "site",
                "--trusted",
                "--json",
            ])
            .output()
            .unwrap()
    };

    let failed = export();
    let report: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(
        failed.status.code(),
        Some(1),
        "{report}\n{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert_eq!(report["failure_kind"], "domain");
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.delivery.missing_web_entry_point",
        "{report}\n{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        report["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("nara_segmented_start")
    );
    assert!(!root.join("site").exists());

    write_main("nara_segmented_start");
    let success = export();
    let report: Value = serde_json::from_slice(&success.stdout).unwrap();
    assert!(
        success.status.success(),
        "{report}\n{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert!(root.join("site/game.js").is_file());
    let wasm = &report["web_wasm"];
    assert_eq!(wasm["optimized"], wasm["wasm_opt_version"].is_string());
    assert!(wasm.get("wasm_opt_version").is_some());
}

#[test]
fn run_uses_source_features_and_force_export_bypasses_a_warm_cache() {
    const BOOT: &str = "0193a100-1111-7000-8000-000000000001";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"),
        "[workspace]\n[package]\nname = 'cli-fixture'\nversion = '0.1.0'\nedition = '2024'\ndefault-run = 'cli-fixture'\n\
         [features]\ndefault = ['unexpected']\nunexpected = []\ndesktop = []\nsource = []\nhot-reload = []\n",
    ).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
fn main() {
    if let Some(arg) = std::env::args().nth(1) {
        if arg == "cooked argument" {
            assert!(cfg!(feature = "desktop"));
            assert!(!cfg!(any(feature = "source", feature = "hot-reload", feature = "unexpected")));
            assert!(std::env::var("NARA_DEV_LAUNCH_CONFIG").unwrap().contains("headless"));
            println!("cooked runner started");
            return;
        }
        assert_eq!(arg, "source argument");
        assert!(cfg!(all(feature = "desktop", feature = "source", feature = "hot-reload")));
        assert!(!cfg!(feature = "unexpected"));
        assert!(std::path::Path::new("assets/boot.txt").exists());
        println!("source runner started");
    }
}
"#,
    )
    .unwrap();
    fs::write(root.join("nara.toml"),
        "[project]\nname = 'CLI Fixture'\nversion = '0.1.0'\n[delivery]\nboot_assets = ['boot.txt']\n",
    ).unwrap();
    fs::write(root.join("assets/boot.txt"), "startup data\n").unwrap();
    fs::write(
        root.join("assets/boot.txt.meta"),
        format!(r#"AssetMeta(id: "{BOOT}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();

    let target = fixture_target("workflow-dev-export");
    let dev = nara(
        root,
        &target,
        &["run", "--source", "--trusted", "--", "source argument"],
    );
    assert!(dev.contains("source runner started"), "{dev}");
    let run = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", &target)
        .args([
            "--json",
            "--trusted",
            "run",
            "--mode=headless",
            "--source",
            "--",
            "source argument",
        ])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert!(run.status.success(), "{report}");
    assert_eq!(report["mode"], "headless");
    assert!(String::from_utf8_lossy(&run.stderr).contains("source runner started"));
    let cooked = nara(
        root,
        &target,
        &[
            "run",
            "--trusted",
            "--cooked",
            "--mode",
            "headless",
            "--",
            "cooked argument",
        ],
    );
    assert!(cooked.contains("cooked runner started"), "{cooked}");
    let cook: Value =
        serde_json::from_str(&nara(root, &target, &["build", "cook", "--json"])).unwrap();
    assert_eq!(cook["cache_misses"], 1, "{cook}");
    let warm: Value = serde_json::from_str(&nara(
        root,
        &target,
        &["build", "export", "--out", "warm", "--trusted", "--json"],
    ))
    .unwrap();
    assert_eq!(warm["cache_hits"], 1, "{warm}");
    let force: Value = serde_json::from_str(&nara(
        root,
        &target,
        &[
            "build",
            "export",
            "--force",
            "--out",
            "force",
            "--trusted",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(force["cache_hits"], 0, "{force}");
    assert_eq!(force["cache_misses"], 1, "{force}");
    assert_eq!(
        fs::read(root.join("warm/game.npak")).unwrap(),
        fs::read(root.join("force/game.npak")).unwrap()
    );
}

#[test]
fn export_defaults_to_dist_target_and_cli_wires_shared_ddc() {
    const BOOT: &str = "0193a100-1111-7000-8000-000000000099";
    let setup = |root: &Path| {
        fs::create_dir(root.join("assets")).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n[package]\nname = 'dist-fixture'\nversion = '0.1.0'\nedition = '2024'\ndefault-run = 'dist-fixture'\n",
        )
        .unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname = 'Dist Fixture'\nversion = '0.1.0'\n[delivery]\nboot_assets = ['boot.txt']\n[delivery.presets.release-pc]\ntarget = 'host'\n",
        )
        .unwrap();
        fs::write(root.join("assets/boot.txt"), "shared payload\n").unwrap();
        fs::write(
            root.join("assets/boot.txt.meta"),
            format!(r#"AssetMeta(id: "{BOOT}", importer: "nara.raw", settings: ())"#),
        )
        .unwrap();
    };

    let shared_ddc = tempfile::tempdir().unwrap();
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    setup(project_a.path());
    setup(project_b.path());
    let target = fixture_target("workflow-dist-default");

    let run_with_ddc = |root: &Path, mode: &str, args: &[&str]| -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_NET_OFFLINE", "true")
            .env("NARA_SHARED_CACHE_DIR", shared_ddc.path())
            .env("NARA_SHARED_CACHE_MODE", mode)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    // 1. Default export without --out lands in `dist/host/`, populating L2 Shared DDC.
    let exported_host = run_with_ddc(
        project_a.path(),
        "read-write",
        &["build", "export", "--unlocked", "--trusted", "--json"],
    );
    assert_eq!(exported_host["cache_misses"], 1, "{exported_host}");
    assert!(project_a.path().join("dist/host/game.npak").is_file());

    // 2. Named preset export without --out lands in `dist/<preset>/`.
    let exported_preset = run_with_ddc(
        project_a.path(),
        "read-write",
        &[
            "build",
            "export",
            "--preset",
            "release-pc",
            "--trusted",
            "--json",
        ],
    );
    assert_eq!(exported_preset["cache_hits"], 1, "{exported_preset}");
    assert!(project_a.path().join("dist/release-pc/game.npak").is_file());

    // 3. A brand-new project with cold L1 gets an L2 Shared DDC hit via CLI cook.
    let cooked_b = run_with_ddc(project_b.path(), "read-only", &["build", "cook", "--json"]);
    assert_eq!(cooked_b["cache_hits"], 1, "{cooked_b}");
    assert_eq!(cooked_b["cache_misses"], 0, "{cooked_b}");
    assert!(
        nara_core::ProjectWorkspaceLayout::new(project_b.path())
            .cook_archive()
            .is_file()
    );
}
