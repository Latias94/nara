use std::{fs, path::Path};

use nara_cook::process::ProjectTrust;
use nara_manifest::BudgetLimits;
use nara_project::workflow::{
    replay::ReplayRunOptions,
    verify::{BudgetOptions, VerifyOptions, VerifyReport, VerifySuite, verify_project},
};

// Valid empty module with no replay export.
const WASM: &[u8] = b"\0asm\x01\0\0\0";

fn options(root: &Path, module: &Path, trace: &Path) -> VerifyOptions {
    let snapshot = root.join("snapshot.json");
    fs::write(&snapshot, br#"{"entity_count":1,"cpu_frame_ms":1.0}"#).unwrap();
    VerifyOptions {
        suite: VerifySuite::Budget,
        trust: ProjectTrust::Trusted,
        replay: ReplayRunOptions {
            wasm: Some(module.to_owned()),
            ..Default::default()
        },
        budget: Some(BudgetOptions {
            limits: BudgetLimits {
                max_entities: Some(2),
                ..Default::default()
            },
            report_file: Some(snapshot),
            trace_out: Some(trace.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn assert_rejected(report: &VerifyReport, trace: &Path) {
    assert!(
        report.diagnostics.iter().any(|d| {
            d.code == "nara.verify.budget_trace_write"
                && d.path.as_deref() == trace.to_str()
                && d.message.contains("verification input")
        }),
        "{:?}",
        report.diagnostics
    );
    assert_eq!(fs::read(trace).unwrap(), WASM);
}

#[test]
fn failed_wasm_replay_still_runs_budget_without_overwriting_its_module() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let module = root.join("replay.wasm");
    let trace = root.join("trace.json");
    fs::write(&module, WASM).unwrap();
    let log = serde_json::json!({"schema_version": 1, "metadata": {}, "ticks": [{
        "tick": 1, "delta": {"secs": 0, "nanos": 16000000},
        "digest": vec![0; 32], "actions": {"held": [], "edges": []}
    }]});
    fs::write(root.join("replay.json"), log.to_string()).unwrap();
    for output in [&module, &trace] {
        let mut request = options(root, &module, output);
        request.suite = VerifySuite::Gameplay;
        let report = verify_project(root, &request, || false, |_| {}, |_| {});
        let replay = report.gameplay.as_ref().unwrap();
        assert!(!replay.ok);
        assert_eq!(replay.diagnostics[0].code, "nara.replay.wasm_runner_failed");
        if output == &module {
            assert_rejected(&report, output);
        } else {
            assert!(report.budget.unwrap().ok);
            assert!(
                fs::read_to_string(output)
                    .unwrap()
                    .contains("nara.verify.budget")
            );
        }
        assert_eq!(fs::read(&module).unwrap(), WASM);
    }
}

#[test]
fn wasm_aliases_are_protected_with_caller_relative_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let module = root.join("replay.wasm");
    let alias = root.join("alias.wasm");
    fs::write(&module, WASM).unwrap();
    fs::hard_link(&module, &alias).unwrap();
    let check = |project: &Path, input: &Path, output: &Path| {
        let request = options(project, input, output);
        let report = verify_project(project, &request, || false, |_| {}, |_| {});
        assert_rejected(&report, output);
        assert_eq!(fs::read(&module).unwrap(), WASM);
    };
    check(root, &module, &alias);
    let canonical = module.canonicalize().unwrap();
    check(root, &root.join("./replay.wasm"), &canonical);

    // A relative path exists only when the caller and temp directory share a volume.
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    if let Some((depth, base)) = cwd
        .ancestors()
        .enumerate()
        .find(|(_, p)| canonical.starts_with(p))
    {
        let relative = Path::new(&"../".repeat(depth)).join(canonical.strip_prefix(base).unwrap());
        assert!(relative.is_relative());
        assert_eq!(relative.canonicalize().unwrap(), canonical);
        // Keep the project deep enough that rebasing the same '..' segments cannot
        // reach the module, even when the common ancestor is the volume root.
        let project = root.join("p/".repeat(depth + 1));
        fs::create_dir_all(&project).unwrap();
        assert!(!project.join(&relative).exists());
        check(&project, &relative, &canonical);
    }
}

#[test]
fn budget_publishes_an_independent_trace_and_rechecks_wasm_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let module = root.join("replay.wasm");
    let trace = root.join("trace.json");
    fs::write(&module, WASM).unwrap();
    let request = options(root, &module, &trace);
    let report = verify_project(root, &request, || false, |_| {}, |_| {});
    assert!(report.ok, "{:?}", report.diagnostics);
    assert_eq!(fs::read(&module).unwrap(), WASM);
    let published: serde_json::Value = serde_json::from_slice(&fs::read(&trace).unwrap()).unwrap();
    assert!(
        published["traceEvents"]
            .as_array()
            .is_some_and(|events| !events.is_empty())
    );

    let saved = root.join("saved.wasm");
    fs::write(&trace, "previous capture").unwrap();
    let mut polls = 0;
    let report = verify_project(
        root,
        &request,
        || {
            polls += 1;
            if polls == 4 {
                fs::rename(&module, &saved).unwrap();
                fs::hard_link(&trace, &module).unwrap();
            }
            false
        },
        |_| {},
        |_| {},
    );
    assert_eq!(report.diagnostics[0].code, "nara.verify.budget_trace_write");
    assert!(
        report.diagnostics[0]
            .message
            .contains("changed before trace publication")
    );
    assert_eq!(fs::read(&saved).unwrap(), WASM);
    assert_eq!(fs::read(&trace).unwrap(), b"previous capture");
}

#[cfg(feature = "delivery")]
#[test]
#[ignore = "requires a native WGPU adapter and NARA_SHOT_BIN"]
fn built_in_shot_samples_health_for_budget_and_standalone_perf() {
    use nara_project::workflow::verify::PerfBudgets;
    use nara_telemetry::HealthBudget;
    let helper = std::env::var_os("NARA_SHOT_BIN")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let exe = std::env::current_exe().ok()?;
            let name = format!("nara-shot{}", std::env::consts::EXE_SUFFIX);
            exe.ancestors()
                .skip(1)
                .take(5)
                .map(|dir| dir.join(&name))
                .find(|candidate| candidate.is_file())
        })
        .expect(
            "set NARA_SHOT_BIN or build `cargo build --locked -p nara_shot --bin nara-shot` in this target dir",
        );
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Probe'\nversion='1.0.0'\n[delivery]\nscenes=['main.scene.ron']\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(root.join("assets/main.scene.ron.meta"),r#"AssetMeta(id:"0193f300-657f-7000-8000-000000000101", importer:"nara.scene",settings:())"#).unwrap();
    fs::write(root.join("assets/main.scene.ron"),r#"Scene(version:1,id:"0193f300-657f-7000-8000-000000000102",entities:[(id:"0193f300-657f-7000-8000-000000000103",name:"Camera",components:{"nara.Transform":(),"nara.Camera":(clear_color:(0.04,0.06,0.1,1.0))})])"#).unwrap();
    nara_cook::delivery::cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    for suite in [VerifySuite::Budget, VerifySuite::Perf] {
        let options = VerifyOptions {
            suite,
            trust: ProjectTrust::Trusted,
            helper: Some(helper.clone()),
            budget: (suite == VerifySuite::Budget).then(BudgetOptions::default),
            budgets: PerfBudgets {
                health: Some(HealthBudget {
                    max_io_queued: Some(4),
                    max_io_rejected: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let report = verify_project(root, &options, || false, |_| {}, |_| {});
        assert!(report.ok, "{:?}", report.diagnostics);
        let b = report.budget.unwrap();
        assert!(b.snapshot_count >= 2);
        assert_eq!(b.health_sample_count, Some(b.snapshot_count));
        assert!(b.capture.is_some());
        assert_eq!(b.checks.len(), 2);
        assert!(
            b.checks
                .iter()
                .all(|c| c.ok && c.valid_samples == Some(b.snapshot_count))
        );
        if suite == VerifySuite::Perf {
            let samples = report.perf.unwrap().health_samples;
            assert_eq!(samples.len(), b.snapshot_count);
            assert!(samples.iter().all(|s| s.io_queued.value().is_some()
                && s.gpu_pressure.value().is_some()
                && s.audio_underruns.is_missing_provider()));
        }
    }
}
