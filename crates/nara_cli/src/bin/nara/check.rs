use super::*;
use nara_cook::project::AuthoringSession;
use nara_cook::{
    check::{
        CheckOptions, check_inventory_interruptible, check_project_interruptible,
        check_project_sources_interruptible, is_scene_or_prefab_path,
    },
    source,
};
use nara_project::workflow::verify::VerifyOptions;

pub(super) fn run(root: &Path, options: args::CheckOptions, deny_warnings: bool) -> Outcome {
    let interrupted = watch_interrupt()?;
    let mut stop = || interrupted.load(Ordering::Relaxed);
    let scope = options.scope.as_deref().unwrap_or("all");
    let mut fixes = vec![];
    if options.fix && !options.dry_run {
        match check_project_interruptible(root, CheckOptions { fix_sidecars: true }, &mut stop) {
            Ok(ds) => fixes = ds,
            Err(error) => fixes.push(Diagnostic::from(&error)),
        }
    } else if scope == "assets" {
        match AuthoringSession::open_metadata_only(root) {
            Ok(session) => match session.inspect() {
                Ok(index) => match check_inventory_interruptible(
                    root,
                    session.manifest(),
                    &index,
                    session.importers(),
                    &mut stop,
                ) {
                    Ok(ds) => fixes = ds,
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
    if options.dry_run {
        let mut paths = std::collections::BTreeSet::new();
        for d in &mut r.diagnostics {
            if d.code == "nara.assets.missing_sidecar"
                && let Some(path) = &d.path
            {
                paths.insert(format!("{path}.meta"));
                d.suggested_command = Some("nara check --fix".into());
            }
        }
        for path in &paths {
            text.push_str(&format!("Would create {path}\n"));
        }
        r.data["would_create"] = json!(paths);
        r.data["dry_run"] = true.into();
    }
    if nara_cook::diagnostics::diagnostics_ok_with_policy(&r.diagnostics, deny_warnings) {
        text.push_str("Project checks passed.");
    }
    r.limit = options.max;
    Ok(r.text(text))
}

fn is_shader_importer(importer: &str) -> bool {
    matches!(
        importer,
        "nara.shader-2d" | "nara.shader-3d" | "nara.post-process-shader" | "nara.fret-shader"
    )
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
