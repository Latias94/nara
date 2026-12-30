use super::*;
use nara_cook::asset_ops::TxError;
use nara_cook::project::AuthoringSession;
use nara_cook::{
    check::{
        CheckFixAction, CheckOptions, SafeFixReport, apply_safe_fixes, apply_safe_fixes_with_hooks,
        check_inventory_interruptible, check_project_interruptible,
        check_project_sources_interruptible, is_scene_or_prefab_path, is_shader_importer,
    },
    source,
};
use nara_project::workflow::codegen::{AuthoringLease, AuthoringLeaseError};
use nara_project::workflow::verify::VerifyOptions;

fn fix_action_diagnostics(actions: &[CheckFixAction]) -> Vec<Diagnostic> {
    actions
        .iter()
        .map(|action| match action {
            CheckFixAction::CreateSidecar { path, asset_id, .. } => {
                let mut diagnostic = Diagnostic::new(
                    "nara.assets.sidecar_created",
                    DiagnosticSeverity::Info,
                    "assets",
                    format!("{path} now records UUID {asset_id}"),
                )
                .at_path(path.clone());
                diagnostic.asset_id = Some(*asset_id);
                diagnostic
            }
            CheckFixAction::RecoverRenamedSidecar {
                new_meta, asset_id, ..
            } => {
                let mut diagnostic = Diagnostic::new(
                    "nara.assets.sidecar_recovered",
                    DiagnosticSeverity::Info,
                    "assets",
                    format!("{new_meta} recovered with UUID {asset_id}"),
                )
                .at_path(new_meta.clone());
                diagnostic.asset_id = Some(*asset_id);
                diagnostic
            }
        })
        .collect()
}

pub(super) fn run(root: &Path, options: args::CheckOptions, deny_warnings: bool) -> Outcome {
    let interrupted = watch_interrupt()?;
    let mut stop = || interrupted.load(Ordering::Relaxed);
    let scope = options.scope.as_deref().unwrap_or("all");
    let mut fixes = vec![];
    let mut safe_fix_report: Option<SafeFixReport> = None;
    if options.fix && !options.dry_run {
        use std::cell::RefCell;
        let lease_slot: RefCell<Option<AuthoringLease>> = RefCell::new(None);
        let lease_error: RefCell<Option<AuthoringLeaseError>> = RefCell::new(None);
        let mut hook = |paths: &[String]| -> Result<(), TxError> {
            match AuthoringLease::acquire(root, None, "check-fix", paths) {
                Ok(lease) => {
                    *lease_slot.borrow_mut() = lease;
                    Ok(())
                }
                Err(err) => {
                    let msg = err.to_string();
                    *lease_error.borrow_mut() = Some(err);
                    Err(TxError::Hook(msg))
                }
            }
        };
        let mut before_publish = || -> Result<(), TxError> {
            if let Some(lease) = lease_slot.borrow().as_ref()
                && let Err(err) = lease.check()
            {
                let msg = err.to_string();
                *lease_error.borrow_mut() = Some(err);
                return Err(TxError::Hook(msg));
            }
            Ok(())
        };
        let applied =
            apply_safe_fixes_with_hooks(root, false, &mut hook, &mut before_publish, &mut stop);
        lease_slot.borrow_mut().take();
        let lease = lease_error.into_inner();
        if let Err(error) = &applied
            && let Some(tx) = nara_cook::check::fix_transaction_error(error)
            && let Some(report) = nara_project::workflow::operation::transaction_failure(
                json!({}),
                tx,
                lease.as_ref().map(ToString::to_string),
            )
        {
            return Ok(report.into());
        }
        if let Some(err) = lease {
            return match err {
                AuthoringLeaseError::Conflict(conflicts) => {
                    let diagnostics = conflicts
                        .iter()
                        .map(|c| {
                            Diagnostic::error(
                                "nara.editor.write_lease_conflict",
                                "assets",
                                &c.detail,
                            )
                            .at_path(c.path.clone())
                        })
                        .collect();
                    Ok(Report::new(json!({
                        "applied": false,
                        "conflicts": conflicts,
                    }))
                    .with(diagnostics)
                    .failed(FailureKind::Domain))
                }
                other => Ok(Report::error(
                    FailureKind::Tool,
                    "nara.editor.lease_failed",
                    other.to_string(),
                )),
            };
        }
        match applied {
            Ok(report) => {
                fixes.extend(fix_action_diagnostics(&report.actions));
                safe_fix_report = Some(report);
                if scope == "all" {
                    match check_project_interruptible(
                        root,
                        CheckOptions {
                            fix_sidecars: false,
                        },
                        &mut stop,
                    ) {
                        Ok(ds) => fixes.extend(ds),
                        Err(error) => fixes.push(Diagnostic::from(&error)),
                    }
                }
            }
            Err(error) => fixes.push(Diagnostic::from(&error)),
        }
    }
    if scope == "assets" && (!options.fix || options.dry_run || safe_fix_report.is_some()) {
        match AuthoringSession::open_metadata_only(root) {
            Ok(session) => match session.inspect() {
                Ok(index) => match check_inventory_interruptible(
                    root,
                    session.manifest(),
                    &index,
                    session.importers(),
                    &mut stop,
                ) {
                    Ok(ds) => fixes.extend(ds),
                    Err(error) => fixes.push(Diagnostic::from(&error)),
                },
                Err(error) => fixes.extend_from_slice(error.diagnostics()),
            },
            Err(error) => fixes.push(Diagnostic::from(&error)),
        }
    }
    let mut r = if matches!(scope, "all" | "scenes") {
        let options = VerifyOptions {
            scene: options.scene,
            ..Default::default()
        };
        let result = verify_project(root, &options, &mut stop, |_| {}, |_| {});
        let mut r = Report::from_output(&result)?;
        r.data.as_object_mut().unwrap().remove("suite");
        if scope == "all" {
            r.diagnostics.retain(|d| d.code != "nara.verify.no_scenes");
        }
        if scope == "scenes" {
            r.diagnostics.retain(|d| {
                matches!(
                    d.stage.as_str(),
                    "scene" | "spatial" | "delivery" | "manifest" | "schema" | "verify"
                ) || d.code.starts_with("nara.scene.")
                    || (d.stage == "assets"
                        && d.path.as_deref().is_some_and(is_scene_or_prefab_path))
            });
        }
        r
    } else {
        Report::new(json!({}))
    };
    r.diagnostics.extend(fixes);
    if scope == "schemas"
        && let Err(error) = AuthoringSession::open_metadata_only(root)
    {
        r.diagnostics.push(Diagnostic::from(&error));
    }
    if scope == "schemas"
        && let Err(error) = source::inspection_catalog(root, &mut r.diagnostics)
    {
        r.diagnostics.extend_from_slice(error.diagnostics());
    }
    if matches!(scope, "all" | "ui" | "shaders") && !stop() {
        match AuthoringSession::open_metadata_only(root) {
            Ok(session) => match session.inspect() {
                Ok(index) => {
                    let include_ui = scope != "shaders";
                    let include_shaders = scope != "ui";
                    for d in index.diagnostics() {
                        let Some(path) = d.path.as_deref() else {
                            continue;
                        };
                        let Ok(asset) =
                            nara_core::source::AssetSourcePath::new(path.trim_end_matches(".meta"))
                        else {
                            continue;
                        };
                        let Some(importer) = session.importers().importer_for_path(&asset) else {
                            continue;
                        };
                        if (scope == "ui" && importer == "nara.fret")
                            || (scope == "shaders" && is_shader_importer(importer))
                        {
                            r.diagnostics.push(d);
                        }
                    }
                    match check_project_sources_interruptible(
                        &session,
                        &index,
                        include_ui,
                        include_shaders,
                        &mut stop,
                    ) {
                        Ok(ds) => r.diagnostics.extend(ds),
                        Err(error) => r.diagnostics.push(Diagnostic::from(&error)),
                    }
                }
                Err(error) => r.diagnostics.extend_from_slice(error.diagnostics()),
            },
            Err(error) => r.diagnostics.push(Diagnostic::from(&error)),
        }
    }
    let mut text = String::new();
    if let Some(report) = safe_fix_report {
        r.data["applied"] = json!(report.applied);
        r.data["transaction_id"] = json!(report.transaction_id);
        r.execution = Some(Execution::transaction(
            report.applied,
            report.transaction_id,
        ));
        r.data["actions"] = json!(report.actions);
        for d in report.diagnostics {
            if !r.diagnostics.contains(&d) {
                r.diagnostics.push(d);
            }
        }
    }
    if options.dry_run {
        let mut would_create = std::collections::BTreeSet::new();
        let mut would_recover = Vec::new();
        match apply_safe_fixes(root, true, &mut |_| Ok(()), &mut stop) {
            Ok(plan) => {
                for action in &plan.actions {
                    match action {
                        CheckFixAction::CreateSidecar { path, .. } => {
                            would_create.insert(path.clone());
                        }
                        CheckFixAction::RecoverRenamedSidecar {
                            old_meta,
                            new_meta,
                            asset_id,
                        } => {
                            would_recover.push(json!({
                                "old_meta": old_meta,
                                "new_meta": new_meta,
                                "asset_id": asset_id,
                            }));
                        }
                    }
                }
                for d in plan.diagnostics {
                    if !r.diagnostics.contains(&d) {
                        r.diagnostics.push(d);
                    }
                }
                r.data["actions"] = json!(plan.actions);
                r.data["applied"] = false.into();
            }
            Err(error) => r.diagnostics.push(Diagnostic::from(&error)),
        }
        for d in &mut r.diagnostics {
            if d.code == "nara.assets.missing_sidecar"
                && let Some(path) = &d.path
                && would_create.contains(&format!("{path}.meta"))
            {
                d.suggested_command = Some("nara check --fix".into());
            }
        }
        for path in &would_create {
            text.push_str(&format!("Would create {path}\n"));
        }
        for item in &would_recover {
            if let (Some(old_meta), Some(new_meta)) =
                (item["old_meta"].as_str(), item["new_meta"].as_str())
            {
                text.push_str(&format!("Would recover {old_meta} -> {new_meta}\n"));
            }
        }
        r.data["would_create"] = json!(would_create);
        if !would_recover.is_empty() {
            r.data["would_recover"] = json!(would_recover);
        }
        r.data["dry_run"] = true.into();
    }
    if nara_cook::diagnostics::diagnostics_ok_with_policy(&r.diagnostics, deny_warnings) {
        text.push_str("Project checks passed.");
    }
    r.limit = options.max;
    Ok(r.text(text))
}

#[cfg(feature = "delivery")]
pub(super) fn fret(path: &str, text: &str) -> Vec<Diagnostic> {
    use nara_cook::diagnostics::{Applicability, DiagnosticSpan};
    use nara_ui::authoring::{FretDiagnosticSeverity, check_fret_source};
    check_fret_source(path, text)
        .into_iter()
        .map(|entry| {
            let severity = match entry.severity {
                FretDiagnosticSeverity::Warning => DiagnosticSeverity::Warning,
                FretDiagnosticSeverity::Error => DiagnosticSeverity::Error,
            };
            let span_path = if entry.path.is_empty() {
                path.to_owned()
            } else {
                entry.path
            };
            let mut d = Diagnostic::new(
                format!("nara.ui.fret.{}", entry.code),
                severity,
                "ui",
                entry.message,
            )
            .with_primary_span(DiagnosticSpan {
                path: span_path,
                line: entry.line,
                column: entry.column,
                end_line: entry.end_line,
                end_column: entry.end_column,
                label: None,
            })
            .with_doc_ref("nara find fret");
            if let Some(s) = entry.suggestion {
                d = d.with_fix(Applicability::MaybeIncorrect, s);
            }
            d
        })
        .collect()
}

#[cfg(not(feature = "delivery"))]
pub(super) fn fret(path: &str, text: &str) -> Vec<Diagnostic> {
    nara_ui::compile_fretb(text)
        .err()
        .map(|e| Diagnostic::error("nara.ui.compile", "ui", e.to_string()).at_path(path))
        .into_iter()
        .collect()
}
