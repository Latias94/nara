use super::diagnostics::{Diagnostic, FailureKind};
use serde::Serialize;
use serde_json::{Value, json};
use std::error::Error;

pub type Outcome = Result<Report, Box<dyn Error>>;

pub struct Report {
    pub data: Value,
    pub execution: Option<Execution>,
    pub sample_counts: std::collections::BTreeMap<String, u32>,
    pub diagnostics: Vec<Diagnostic>,
    pub failure: Option<FailureKind>,
}
impl Report {
    pub fn new(data: Value) -> Self {
        Self {
            data,
            execution: None,
            sample_counts: Default::default(),
            diagnostics: vec![],
            failure: None,
        }
    }
    pub fn from_output(output: &impl Serialize) -> Result<Self, Box<dyn Error>> {
        let mut data = serde_json::to_value(output)?;
        let diagnostics = match data.as_object_mut().and_then(|m| m.remove("diagnostics")) {
            Some(list) => serde_json::from_value(list)?,
            None => Vec::new(),
        };
        Ok(Self::new(data).with(diagnostics))
    }
    pub fn with(mut self, diagnostics: Vec<Diagnostic>) -> Self {
        self.diagnostics = diagnostics;
        self
    }
    pub fn failed(mut self, kind: FailureKind) -> Self {
        self.failure = Some(kind);
        self
    }
    pub fn error(kind: FailureKind, code: &str, msg: impl Into<String>) -> Self {
        Self::new(json!({}))
            .with(vec![Diagnostic::error(code, "cli", msg)])
            .failed(kind)
    }
}

/// Publication is independent of command success (including warning policy).
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Execution {
    pub applied: Option<bool>,
    pub needs_recovery: bool,
    pub transaction_id: Option<String>,
    pub committed_prefix: Option<u64>,
    pub ticks_executed: Option<u64>,
}
impl Execution {
    pub fn known(applied: bool) -> Self {
        Self {
            applied: Some(applied),
            needs_recovery: false,
            transaction_id: None,
            committed_prefix: None,
            ticks_executed: None,
        }
    }
    pub fn unknown() -> Self {
        Self {
            applied: None,
            ..Self::known(false)
        }
    }
    pub fn transaction(applied: bool, id: Option<String>) -> Self {
        Self {
            transaction_id: id,
            ..Self::known(applied)
        }
    }
    pub fn recovery(mut self) -> Self {
        self.needs_recovery = true;
        self
    }
    pub fn attach(&self, data: &mut Value, failed: bool, suggestion: Option<&str>) {
        if !data.is_object() {
            *data = json!({"result":data.take()});
        }
        let unknown = self.applied.is_none();
        let outcome = match (unknown, self.needs_recovery, failed, self.applied) {
            (true, true, ..) => "indeterminate",
            (true, ..) => "unknown",
            (_, true, ..) => "needs_recovery",
            (_, _, true, _) => "failed",
            (_, _, _, Some(false)) => "unchanged",
            _ => "completed",
        };
        let next = if self.needs_recovery {
            Some("nara asset recover")
        } else {
            suggestion
        };
        let mut receipt = json!({"outcome":outcome,"applied":self.applied,"outcome_unknown":unknown,
            "needs_recovery":self.needs_recovery,"retry_safe":!self.needs_recovery && self.applied==Some(false),
            "transaction_id":self.transaction_id,"next_command":next});
        if let Some(count) = self.committed_prefix {
            receipt["committed_prefix"] = count.into();
        }
        if let Some(count) = self.ticks_executed {
            receipt["ticks_executed"] = count.into();
        }
        data["receipt"] = receipt;
    }
}

impl Report {
    pub fn executed(mut self, execution: Execution) -> Self {
        self.execution = Some(execution);
        self
    }
}

/// Final journal state takes precedence over a hook or lease that triggered rollback.
pub fn transaction_failure(
    mut data: Value,
    error: &nara_cook::asset_ops::TxError,
    lease: Option<String>,
) -> Option<Report> {
    use nara_cook::asset_ops::TxError;
    let (execution, code, durability_uncertain) = match error {
        TxError::CommittedCleanup { id, .. } => (
            Execution::transaction(true, Some(id.clone())),
            "nara.asset.committed_cleanup_failed",
            false,
        ),
        TxError::CommittedSyncUncertain { id, .. } => (
            Execution::transaction(true, Some(id.clone())),
            "nara.asset.committed_sync_uncertain",
            true,
        ),
        TxError::Rollback { .. } => (Execution::unknown(), "nara.asset.rollback_failed", false),
        error if error.is_pending_recovery() => (
            Execution::known(false),
            "nara.asset.recovery_required",
            false,
        ),
        _ => return None,
    };
    data["applied"] = json!(execution.applied);
    data["transaction_id"] = json!(execution.transaction_id);
    data["needs_recovery"] = true.into();
    if durability_uncertain {
        data["durability_uncertain"] = true.into();
    }
    if execution.applied.is_none() {
        data["outcome"] = "indeterminate".into();
    }
    if let Some(lease) = lease {
        data["lease_error"] = lease.into();
    }
    Some(
        Report::new(data)
            .executed(execution.recovery())
            .with(vec![Diagnostic::error(
                code,
                "asset",
                format!("{error}. Run 'nara asset recover'"),
            )])
            .failed(FailureKind::Tool),
    )
}

#[test]
fn lease_failures_cannot_mask_rollback_or_committed_cleanup() {
    use nara_cook::asset_ops::TxError;
    for (error, applied, id, code, durability_uncertain) in [
        (
            TxError::Rollback {
                operation: "publish".into(),
                source: Box::new(TxError::Conflict("changed".into())),
            },
            None,
            None,
            "nara.asset.rollback_failed",
            false,
        ),
        (
            TxError::CommittedCleanup {
                id: "journal".into(),
                source: Box::new(TxError::Io(std::io::Error::other("cleanup"))),
            },
            Some(true),
            Some("journal"),
            "nara.asset.committed_cleanup_failed",
            false,
        ),
        (
            TxError::CommittedSyncUncertain {
                id: "journal-sync".into(),
                source: Box::new(TxError::Io(std::io::Error::other("fsync"))),
            },
            Some(true),
            Some("journal-sync"),
            "nara.asset.committed_sync_uncertain",
            true,
        ),
    ] {
        let mut report = transaction_failure(json!({}), &error, Some("expired".into())).unwrap();
        report
            .execution
            .unwrap()
            .attach(&mut report.data, true, None);
        let receipt = &report.data["receipt"];
        assert_eq!(report.data["lease_error"], "expired");
        assert_eq!(report.diagnostics[0].code, code);
        assert_eq!(
            report.data["durability_uncertain"] == json!(true),
            durability_uncertain
        );
        assert_eq!(receipt["applied"], json!(applied));
        assert_eq!(receipt["transaction_id"], json!(id));
        assert_eq!(receipt["retry_safe"], false);
        assert_eq!(receipt["next_command"], "nara asset recover");
    }
}

#[test]
fn failed_second_publish_rolls_back_and_cleanup_failure_keeps_commit_id() {
    use nara_cook::asset_ops::{AssetCpRequest, AssetOpError, TxError, asset_cp_with_hooks};
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets/source.png"), b"png").unwrap();
    fs::write(root.join("assets/source.png.meta"),r#"AssetMeta(id:"0193f100-2222-7000-8000-000000000042", importer:"nara.image",settings:(color_space:Srgb))"#).unwrap();
    let request = AssetCpRequest {
        src: "assets/source.png".into(),
        dst: "assets/copy.png".into(),
        overwrite: false,
        dry_run: false,
    };
    let mut publishes = 0;
    let result = asset_cp_with_hooks(root, &request, &mut |_| Ok(()), &mut || {
        publishes += 1;
        if publishes == 2 {
            Err(TxError::Hook("expired".into()))
        } else {
            Ok(())
        }
    });
    assert!(result.is_err() && publishes == 2, "{result:?}");
    assert!(!root.join("assets/copy.png").exists());
    let result = asset_cp_with_hooks(root, &request, &mut |_| Ok(()), &mut || {
        let dir = fs::read_dir(root.join(".nara/local/tx"))?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_dir())
            .unwrap();
        fs::write(dir.join("unexpected"), b"block cleanup")?;
        Ok(())
    });
    let Err(AssetOpError::Transaction(error @ TxError::CommittedCleanup { .. })) = result else {
        panic!("{result:?}")
    };
    let report = transaction_failure(json!({}), &error, None).unwrap();
    let execution = report.execution.unwrap();
    assert_eq!(execution.applied, Some(true));
    assert!(execution.needs_recovery);
    assert!(execution.transaction_id.is_some_and(|id| !id.is_empty()));
    assert!(root.join("assets/copy.png.meta").exists());
}
