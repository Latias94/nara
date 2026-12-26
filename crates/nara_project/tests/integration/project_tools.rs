use nara_project::workflow::{
    ProjectTrust::{Trusted, Untrusted},
    diagnostics::Diagnostic,
    project_tools::*,
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::{Duration, Instant},
};

fn compiled_helper() -> &'static Path {
    static HELPER: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &HELPER
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(binary());
            let built = Command::new("rustc")
                .args([
                    "--edition=2024",
                    "tests/integration/project_tools/helper.rs",
                    "-o",
                ])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                built.status.success(),
                "{}",
                String::from_utf8_lossy(&built.stderr)
            );
            (dir, path)
        })
        .1
}

struct Fixture(tempfile::TempDir);
impl Fixture {
    fn new(mode: &str) -> Self {
        let project = Self(tempfile::tempdir().unwrap());
        let root = project.root();
        fs::copy(compiled_helper(), root.join(binary())).unwrap();
        project.mode(mode);
        let manifest = json!({"host":"desktop","target":"web-wasm","purpose":"runtime","source":"test","schema_providers":[],"products":[],"tools":[{"owner":"sample","tool_id":"loot"}]});
        fs::write(root.join("descriptor"), manifest.to_string()).unwrap();
        let diagnostics = [Diagnostic::error(
            "sample.invalid",
            "tools",
            "invalid entry",
        )];
        fs::write(
            root.join("diagnostics"),
            serde_json::to_vec(&diagnostics).unwrap(),
        )
        .unwrap();
        project
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn mode(&self, mode: &str) {
        fs::write(self.root().join("mode"), mode).unwrap()
    }
    fn session(&self) -> ProjectToolSession {
        ProjectToolSession::new(
            self.root(),
            "game",
            Path::new(&binary()),
            &[],
            Duration::from_secs(3),
        )
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.root().join("calls")).unwrap()
    }
    fn reaped(&self) {
        fs::File::open(self.root().join("active.lock"))
            .unwrap()
            .try_lock()
            .unwrap()
    }
}
fn binary() -> String {
    format!("nara_tools{}", std::env::consts::EXE_SUFFIX)
}
fn query(text: &str) -> ToolRequest {
    ToolRequest::Query { query: text.into() }
}
fn plan() -> ToolRequest {
    ToolRequest::Plan {
        scope: PlanScope {
            document_stamp: "v1".into(),
            targets: vec!["vault".into()],
            permissions: vec!["write".into()],
        },
    }
}
fn available(session: &mut ProjectToolSession) {
    let id = session.begin(query("available")).unwrap();
    let ToolReply::Query { view } = session.finish(id).unwrap() else {
        panic!()
    };
    assert_eq!(view, true);
}

#[test]
fn untrusted_discovery_is_cache_only_and_fails_closed() {
    let project = Fixture::new("ok");
    let root = project.root();
    let mut session = project.session();
    let mut missing =
        ProjectToolSession::new(root, "game", Path::new("missing"), &[], Duration::ZERO);
    assert!(matches!(
        missing.start(Untrusted),
        Err(ProjectToolsError::UntrustedProject)
    ));
    let empty = session.describe(Untrusted).unwrap();
    assert!(empty.trust_required && !empty.from_cache && empty.manifest.is_none());
    assert!(!root.join("calls").exists());
    let active = session.describe(Trusted).unwrap();
    session.retire().unwrap();
    let calls = project.calls();
    let report = session.describe(Untrusted).unwrap();
    assert!(report.trust_required && report.from_cache);
    assert_eq!(report.manifest, active.manifest);
    assert!(ToolDescriptorCache::read(root, "wrong").is_err());
    let cache = root.join(TOOL_DESCRIPTOR_CACHE_PATH);
    fs::write(&cache, b"{").unwrap();
    assert!(session.describe(Untrusted).is_err());
    fs::write(&cache, vec![b' '; MAX_FRAME_BYTES + 1]).unwrap();
    assert!(session.describe(Untrusted).is_err());
    assert_eq!(project.calls(), calls);
}

#[test]
fn cached_product_readers_must_be_unique_per_target() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let cache = root.join(TOOL_DESCRIPTOR_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let product = |target: &str, version: u32| {
        json!({
            "kind": "loot",
            "writer_version": version,
            "reader_version": version,
            "supported_targets": [target]
        })
    };
    let mut descriptor = json!({
        "protocol_major": PROJECT_TOOLS_PROTOCOL_VERSION,
        "project_identity": "game",
        "manifest": {
            "host": "desktop",
            "target": "web-wasm",
            "purpose": "runtime",
            "source": "test",
            "schema_providers": [],
            "products": [product("desktop", 1), product("web-wasm", 2)]
        }
    });
    fs::write(&cache, descriptor.to_string()).unwrap();
    ToolDescriptorCache::read(root, "game").unwrap();
    descriptor["manifest"]["products"][0]["supported_targets"] = json!(["web-wasm"]);
    fs::write(&cache, descriptor.to_string()).unwrap();
    assert!(matches!(
        ToolDescriptorCache::read(root, "game"),
        Err(ToolCacheError::InvalidDescriptor)
    ));
}

#[test]
fn single_worker_handshake_query_validate_plan_and_status() {
    let project = Fixture::new("ok");
    let mut session = project.session();
    let report = session.start(Trusted).unwrap();
    assert!(!report.from_cache && !report.trust_required);
    assert!(matches!(
        project.session().start(Trusted),
        Err(ProjectToolsError::Busy)
    ));
    available(&mut session);
    let id = session
        .begin(ToolRequest::Validate {
            document_stamp: "v1".into(),
        })
        .unwrap();
    let ToolReply::Validate { diagnostics } = session.finish(id).unwrap() else {
        panic!()
    };
    assert_eq!(diagnostics[0].code, "sample.invalid");
    let id = session.begin(plan()).unwrap();
    let ToolReply::Plan { edits, .. } = session.finish(id).unwrap() else {
        panic!()
    };
    assert_eq!(edits[0].value, 7);
    for _ in 0..2 {
        assert_eq!(session.status(id).unwrap(), ToolRequestStatus::Committed)
    }
    session.retire().unwrap();
    project.reaped();
    assert_eq!(
        project.calls().lines().collect::<Vec<_>>(),
        [
            "spawn", "hello", "describe", "query", "validate", "plan", "status", "status", "retire"
        ]
    );
}

#[test]
fn rejected_handshakes_leave_no_generation_or_cache() {
    let project = Fixture::new("version");
    let mut session = project.session();
    assert!(matches!(
        session.start(Trusted),
        Err(ProjectToolsError::ProtocolMismatch(2))
    ));
    project.reaped();
    project.mode("identity");
    assert!(matches!(
        session.start(Trusted),
        Err(ProjectToolsError::IdentityMismatch)
    ));
    project.reaped();
    project.mode("ok");
    let path = project.root().join("descriptor");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["tools"][0]["owner"] = json!("");
    fs::write(&path, manifest.to_string()).unwrap();
    assert!(matches!(
        session.start(Trusted),
        Err(ProjectToolsError::InvalidDescriptor)
    ));
    manifest["tools"] = json!(
        (0..=MAX_DESCRIPTOR_ITEMS)
            .map(|i| json!({"owner":"t","tool_id":i.to_string()}))
            .collect::<Vec<_>>()
    );
    fs::write(&path, manifest.to_string()).unwrap();
    assert!(matches!(
        session.start(Trusted),
        Err(ProjectToolsError::Budget)
    ));
    project.reaped();
    assert!(session.active_generation().is_none());
    assert!(!project.root().join(TOOL_DESCRIPTOR_CACHE_PATH).exists());
}

#[test]
fn cancelled_late_duplicate_and_retired_replies_are_fenced() {
    let project = Fixture::new("late");
    let mut session = project.session();
    session.start(Trusted).unwrap();
    let first = session.begin(query("first")).unwrap();
    session.cancel(first).unwrap();
    let next = session.begin(query("next")).unwrap();
    assert!(matches!(
        session.finish(first),
        Err(ProjectToolsError::Fenced)
    ));
    let ToolReply::Query { view } = session.finish(next).unwrap() else {
        panic!()
    };
    assert_eq!(view, true);
    assert!(matches!(
        session.finish(next),
        Err(ProjectToolsError::Fenced)
    ));
    available(&mut session);
    let old = session.begin(query("first")).unwrap();
    session.retire().unwrap();
    session.start(Trusted).unwrap();
    assert_eq!(session.active_generation(), Some(old.generation + 1));
    let fresh = session.begin(query("fresh")).unwrap();
    assert!(matches!(
        session.cancel(old),
        Err(ProjectToolsError::Fenced)
    ));
    session.finish(fresh).unwrap();
    session.retire().unwrap();
    assert_eq!(project.calls().matches("cancel").count(), 1);
    assert_eq!(project.calls().matches("query").count(), 5);
}

#[test]
fn cancelled_replies_preserve_the_active_frame_budget_including_at_the_limit() {
    let project = Fixture::new("sized");
    let mut session = project.session();
    session.start(Trusted).unwrap();
    let generation = session.active_generation().unwrap();
    for (size, cancellations) in [(180 * 1024, 2), (MAX_FRAME_BYTES, 1)] {
        for _ in 0..cancellations {
            let fence = session.begin(query(&format!("cancelled:{size}"))).unwrap();
            session.cancel(fence).unwrap();
        }
        let active = session.begin(query(&format!("active:{size}"))).unwrap();
        let reply = session.finish(active).unwrap();
        let ToolReply::Query { view } = &reply else {
            panic!("expected query reply");
        };
        assert!(view.as_str().unwrap().starts_with("active"));
        let frame = Frame {
            fence: active,
            body: reply,
        };
        assert_eq!(serde_json::to_vec(&frame).unwrap().len(), size);
        assert_eq!(session.active_generation(), Some(generation));
    }
    session.retire().unwrap();
    assert_eq!(project.calls().matches("spawn").count(), 1);
}

#[test]
fn oversized_request_preserves_generation_and_next_request_id() {
    let project = Fixture::new("ok");
    let mut session = project.session();
    session.start(Trusted).unwrap();
    let first = session.begin(query("first")).unwrap();
    session.finish(first).unwrap();
    let oversized = query(&"x".repeat(MAX_FRAME_BYTES));
    assert!(matches!(
        session.begin(oversized),
        Err(ProjectToolsError::Budget)
    ));
    assert_eq!(session.active_generation(), Some(first.generation));

    let next = session.begin(query("next")).unwrap();
    assert_eq!(next.generation, first.generation);
    assert_eq!(next.request_id, first.request_id + 1);
    let ToolReply::Query { view } = session.finish(next).unwrap() else {
        panic!("expected query reply");
    };
    assert_eq!(view, true);
    session.retire().unwrap();
    assert_eq!(project.calls().matches("query").count(), 2);
}

#[test]
fn timeout_reaps_descendants_and_retire_is_bounded() {
    let project = Fixture::new("hang");
    let mut session = project.session();
    session.start(Trusted).unwrap();
    let started = Instant::now();
    let id = session.begin(query("hang")).unwrap();
    assert!(matches!(
        session.finish(id),
        Err(ProjectToolsError::TimedOut)
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(session.active_generation().is_none());
    project.reaped();
    assert!(project.root().join("ready").exists());
    fs::File::open(project.root().join("child.lock"))
        .unwrap()
        .try_lock()
        .unwrap();
    project.mode("ignore");
    session.start(Trusted).unwrap();
    assert!(matches!(session.retire(), Err(ProjectToolsError::TimedOut)));
    project.reaped();
}

#[test]
fn crash_recovery_uses_a_fresh_generation() {
    let project = Fixture::new("crash");
    let mut session = project.session();
    session.start(Trusted).unwrap();
    let id = session.begin(query("crash")).unwrap();
    assert!(matches!(
        session.finish(id),
        Err(ProjectToolsError::Exited { .. })
    ));
    project.reaped();
    assert!(session.active_generation().is_none());
    project.mode("ok");
    session.start(Trusted).unwrap();
    assert_eq!(session.active_generation(), Some(id.generation + 1));
    available(&mut session);
    session.retire().unwrap();
}

#[test]
fn rejects_oversize_results_and_out_of_scope_plans() {
    let project = Fixture::new("oversize");
    let mut session = project.session();
    session.start(Trusted).unwrap();
    let id = session.begin(query("large")).unwrap();
    assert!(matches!(session.finish(id), Err(ProjectToolsError::Budget)));
    project.mode("escape");
    session.start(Trusted).unwrap();
    let id = session.begin(plan()).unwrap();
    assert!(matches!(
        session.finish(id),
        Err(ProjectToolsError::InvalidReply)
    ));
    project.reaped();
}
