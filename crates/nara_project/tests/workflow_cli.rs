#![cfg(all(
    feature = "delivery",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{fs, path::Path, process::Command};

use serde_json::Value;

fn nara(project: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project)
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
    nara(
        root,
        &[
            "new",
            "Beacon Relay",
            "--nara-checkout",
            checkout.to_str().unwrap(),
        ],
    );
    let project = root.join("Beacon Relay");
    let check: Value = serde_json::from_str(&nara(&project, &["check", "--json"])).unwrap();
    assert_eq!(check["ok"], true, "{check}");
    let inspect: Value = serde_json::from_str(&nara(&project, &["inspect", "--json"])).unwrap();
    assert_eq!(inspect["cargo_package"], "beacon-relay", "{inspect}");
    for command in [
        "new",
        "check",
        "inspect",
        "dev",
        "verify",
        "mcp",
        "export",
        "bake-lighting",
    ] {
        assert!(nara(root, &[command, "--help"]).contains("Example: nara"));
    }
}

#[test]
fn dev_runs_with_source_features_and_force_export_bypasses_a_warm_cache() {
    const BOOT: &str = "0193a100-1111-7000-8000-000000000001";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"),
        "[package]\nname = 'cli-fixture'\nversion = '0.1.0'\nedition = '2024'\ndefault-run = 'cli-fixture'\n\
         [features]\ndefault = ['unexpected']\nunexpected = []\ndesktop = []\nsource = []\nhot-reload = []\n",
    ).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
fn main() {
    if let Some(arg) = std::env::args().nth(1) {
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

    let dev = nara(root, &["dev", "--trusted", "--", "source argument"]);
    assert!(dev.contains("source runner started"), "{dev}");
    let cook: Value = serde_json::from_str(&nara(root, &["cook", "--json"])).unwrap();
    assert_eq!(cook["cache_misses"], 1, "{cook}");
    let warm: Value = serde_json::from_str(&nara(
        root,
        &["export", "--out", "warm", "--trusted", "--json"],
    ))
    .unwrap();
    assert_eq!(warm["cache_hits"], 1, "{warm}");
    let force: Value = serde_json::from_str(&nara(
        root,
        &["export", "--force", "--out", "force", "--trusted", "--json"],
    ))
    .unwrap();
    assert_eq!(force["cache_hits"], 0, "{force}");
    assert_eq!(force["cache_misses"], 1, "{force}");
    assert_eq!(
        fs::read(root.join("warm/game.npak")).unwrap(),
        fs::read(root.join("force/game.npak")).unwrap()
    );
}
