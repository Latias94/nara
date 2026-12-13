use std::{
    error::Error,
    fs,
    path::{self, Path, PathBuf},
    process::Command,
};

use nara_asset::{AssetSourcePath, SuffixClassification, classify_authoring_suffix};
use nara_project::workflow::{StarterTemplate, create_project_with_template};

use super::fixture_target::fixture_target;

const PROBE: &str = include_str!("../fixtures/generated_play_probe.rs");
const CLIP_ID: &str = "0193a102-1111-7000-8000-000000000001";

#[test]
fn two_d_starter_preview_keeps_the_development_graph_2d() -> Result<(), Box<dyn Error>> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let temporary = tempfile::tempdir()?;
    let project = temporary.path().join("starter");
    create_project_with_template(&project, "starter", &checkout, StarterTemplate::TwoD)?;
    fs::copy(checkout.join("Cargo.lock"), project.join("Cargo.lock"))?;
    let output = Command::new(env!("CARGO"))
        .current_dir(&project)
        .args([
            "tree",
            "--features",
            "editor-play",
            "--edges",
            "normal,build,dev",
            "--prefix",
            "none",
            "--color",
            "never",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout)?;
    let packages: std::collections::BTreeSet<_> = tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert!(packages.contains("nara_cook"));
    for forbidden in [
        "rapier3d",
        "rerecast",
        "nara_pbr_shader",
        "nara_bake_lighting",
        "nara_editor_ipc",
        "nara_project",
    ] {
        assert!(
            !packages.contains(forbidden),
            "2D starter pulls in {forbidden}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "builds and runs the generated native games with Cargo"]
fn generated_starters_reload_authored_products() -> Result<(), Box<dyn Error>> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let scratch = PathBuf::from(std::env::var_os("AGENT_SCRATCH").ok_or("set AGENT_SCRATCH")?)
        .canonicalize()?;
    let ephemeral = scratch.join("ephemeral");
    fs::create_dir_all(&ephemeral)?;
    let temporary = tempfile::Builder::new()
        .prefix("generated-play-")
        .tempdir_in(ephemeral)?;
    let target = std::env::var_os("NARA_GENERATED_PLAY_TARGET")
        .map(path::absolute)
        .transpose()?
        .unwrap_or_else(|| fixture_target("generated-play"));
    for (name, template, snapshot) in [
        ("2d", StarterTemplate::TwoD, false),
        ("3d", StarterTemplate::ThreeD, false),
        ("snapshot-2d", StarterTemplate::TwoD, true),
        ("snapshot-3d", StarterTemplate::ThreeD, true),
    ] {
        let project = temporary.path().join(name);
        create_project_with_template(&project, "generated-play", &checkout, template)?;
        fs::copy(checkout.join("Cargo.lock"), project.join("Cargo.lock"))?;
        prepare_edits(&project, template, snapshot)?;
        instrument_runner(&project, template, snapshot)?;
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(&project)
            .env("CARGO_TARGET_DIR", &target)
            .env("NARA_GENERATED_PLAY_PROBE", "1")
            .env_remove("NARA_PROJECT_ROOT")
            .args(["run", "--bin", "game"]);
        if snapshot {
            cargo.args([
                "--no-default-features",
                "--features",
                "editor-play",
                "--",
                "--editor-play",
                "snapshot.scene.ron",
            ]);
        } else {
            cargo.args(["--features", "desktop"]);
        }
        assert!(cargo.status()?.success(), "generated {name} Play failed");
    }
    Ok(())
}

fn instrument_runner(
    project: &Path,
    template: StarterTemplate,
    snapshot: bool,
) -> Result<(), Box<dyn Error>> {
    let main = project.join("src/main.rs");
    let build = match template {
        StarterTemplate::TwoD => "build_app(source, entry)?",
        StarterTemplate::ThreeD => "build_app(source, entry, manifest)?",
    };
    insert_probe(
        &main,
        &format!("{build}.run()?;"),
        &format!("generated_play_probe::run({build}, entry, false)"),
        "\nmod generated_play_probe;\n",
    )?;
    if snapshot {
        let build = match template {
            StarterTemplate::TwoD => "build_app(source, entry)?",
            StarterTemplate::ThreeD => "build_app(source, entry, None)?",
        };
        insert_probe(
            &project.join("src/editor_play.rs"),
            "run_supervised_play(",
            &format!("super::generated_play_probe::run({build}, entry, true)"),
            "",
        )?;
    }
    fs::write(project.join("src/generated_play_probe.rs"), PROBE)?;
    Ok(())
}

fn insert_probe(
    path: &Path,
    runner: &str,
    probe: &str,
    suffix: &str,
) -> Result<(), Box<dyn Error>> {
    let source = fs::read_to_string(path)?;
    let (before, after) = source
        .rsplit_once(runner)
        .ok_or("missing generated Play runner")?;
    fs::write(
        path,
        format!(
            "{before}if std::env::var_os(\"NARA_GENERATED_PLAY_PROBE\").is_some() {{\n\
                return {probe};\n    }}\n    {runner}{after}{suffix}"
        ),
    )?;
    Ok(())
}

fn prepare_edits(
    project: &Path,
    template: StarterTemplate,
    snapshot: bool,
) -> Result<(), Box<dyn Error>> {
    let assets = project.join("assets");
    let edits = project.join("edits");
    fs::create_dir(&edits)?;
    let (entry_name, prefab, original, revised) = match template {
        StarterTemplate::TwoD => ("Spinning sprite", "sprite.prefab.ron", "160.0", "128.0"),
        StarterTemplate::ThreeD => ("Spinning beacon", "beacon.prefab.ron", "8.0", "9.0"),
    };
    let scene = fs::read_to_string(assets.join("main.scene.ron"))?;
    fs::write(
        edits.join("main.scene.ron"),
        scene.replace(entry_name, "Revised entry scene"),
    )?;
    if snapshot {
        fs::write(
            project.join("snapshot.scene.ron"),
            scene.replace(entry_name, "Snapshot-only entry scene"),
        )?;
    }
    fs::write(
        edits.join(prefab),
        fs::read_to_string(assets.join(prefab))?.replace(original, revised),
    )?;
    write_asset(
        &assets,
        "probe.anim.ron",
        CLIP_ID,
        include_str!("../../../../reference-game/assets/cell-breathe.anim.ron"),
    )?;
    for (index, (name, source, old, new)) in [
        (
            "probe.animgraph.ron",
            r#"AnimationGraph(parameters: [(name: "alpha", default: Bool(false))], root: Clip((clip: Asset("{clip}"))))"#,
            "alpha",
            "bravo",
        ),
        (
            "probe.timeline.ron",
            "(version: 1, duration: 1.0, tracks: [])",
            "1.0",
            "2.0",
        ),
        (
            "probe.audiomix.ron",
            r#"(version: 1, snapshots: {"quiet": (buses: {"master": (volume: Some(0.25))})})"#,
            "0.25",
            "0.5",
        ),
        (
            "probe.loc.ron",
            r#"(version: 1, locale: "en", entries: {"hello": Text("hello")})"#,
            "hello",
            "goodbye",
        ),
        (
            "probe.table.ron",
            r#"(version: 1, table_id: "items", primary_key: "id", columns: [(name: "id", kind: String)], rows: [{"id": "alpha"}])"#,
            "alpha",
            "bravo",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("0193a103-1111-7000-8000-{index:012}");
        let source = source.replace("{clip}", CLIP_ID);
        write_asset(&assets, name, &id, &source)?;
        fs::write(edits.join(name), source.replace(old, new))?;
    }
    Ok(())
}

fn write_asset(assets: &Path, name: &str, id: &str, source: &str) -> Result<(), Box<dyn Error>> {
    let path = AssetSourcePath::new(name)?;
    let Some(SuffixClassification::Importer { importer, .. }) = classify_authoring_suffix(&path)
    else {
        return Err(format!("no importer for {name}").into());
    };
    fs::write(assets.join(name), source)?;
    fs::write(
        assets.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )?;
    Ok(())
}
