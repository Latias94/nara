use super::*;
use nara_cook::project::AuthoringSession;
use nara_cook::{
    check::{CheckOptions, check_project_interruptible},
    source::{self, IndexedAsset, Inspection, InspectionMode},
};
use nara_core::{
    source::AssetSourcePath,
    vfs::{DirAssetSource, VfsPath, read_bounded},
};
use nara_project::workflow::verify::VerifyOptions;

pub(super) fn run(root: &Path, options: args::CheckOptions, deny_warnings: bool) -> Outcome {
    let interrupted = watch_interrupt()?;
    let mut stop = || interrupted.load(Ordering::Relaxed);
    let scope = options.scope.as_deref().unwrap_or("all");
    let mut fixes = vec![];
    if options.fix && !options.dry_run || scope == "assets" {
        match check_project_interruptible(
            root,
            CheckOptions {
                fix_sidecars: options.fix && !options.dry_run,
            },
            &mut stop,
        ) {
            Ok(ds) => fixes = ds,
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
                Ok(index) => sources(&session, &index, scope, &mut r.diagnostics, &mut stop)?,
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
fn shader(importer: &str) -> bool {
    matches!(
        importer,
        "nara.shader-2d" | "nara.shader-3d" | "nara.post-process-shader" | "nara.fret-shader"
    )
}
fn sources(
    session: &AuthoringSession,
    index: &Inspection,
    scope: &str,
    diagnostics: &mut Vec<Diagnostic>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), Box<dyn Error>> {
    // A missing sidecar excludes the source from the index. The registry can still
    // identify its role, so independent Fret errors remain visible on the first run.
    let directory = DirAssetSource::new(session.project())?;
    for d in index.diagnostics() {
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "check interrupted").into());
        }
        let Some(path) = d.path.as_deref() else {
            continue;
        };
        let Ok(asset) = AssetSourcePath::new(path.trim_end_matches(".meta")) else {
            continue;
        };
        let Some(importer) = session.importers().importer_for_path(&asset) else {
            continue;
        };
        if importer == "nara.fret" && scope != "shaders" && d.code == "nara.assets.missing_sidecar"
        {
            let bytes = directory
                .open(&VfsPath::new(path)?)
                .and_then(|mut f| read_bounded(&mut f, 16 * 1024 * 1024));
            match bytes.and_then(|b| String::from_utf8(b).map_err(io::Error::other)) {
                Ok(text) => diagnostics.extend(fret(path, &text)),
                Err(e) => diagnostics
                    .push(Diagnostic::error("nara.ui.read", "ui", e.to_string()).at_path(path)),
            }
        }
        if scope == "ui" && importer == "nara.fret" || scope == "shaders" && shader(importer) {
            diagnostics.push(d);
        }
    }
    let source = index.source();
    let mut shaders = vec![];
    for a in index
        .scan_report()
        .database
        .records()
        .filter_map(IndexedAsset::new)
    {
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "check interrupted").into());
        }
        match a.meta().importer() {
            "nara.fret" if scope != "shaders" => {
                let bytes = a.read(&source, 16 * 1024 * 1024).and_then(|v| {
                    String::from_utf8(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
                });
                match bytes {
                    Ok(text) => {
                        diagnostics.extend(fret(a.path(), &text).into_iter().map(|d| a.locate(d)))
                    }
                    Err(e) => diagnostics.push(a.locate(Diagnostic::error(
                        "nara.ui.read",
                        "ui",
                        e.to_string(),
                    ))),
                }
            }
            id if scope != "ui" && shader(id) => shaders.push(a),
            _ => {}
        }
    }
    if !shaders.is_empty() {
        let catalog = source::inspection_catalog_with_cache(None)?;
        diagnostics.extend(
            index
                .inspect_dependencies(
                    None,
                    &shaders,
                    Some(&catalog),
                    InspectionMode::Validate,
                    stop,
                )?
                .diagnostics,
        );
    }
    Ok(())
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
            let mut d = Diagnostic::new(
                format!("nara.ui.fret.{}", entry.code),
                severity,
                "ui",
                entry.message,
            )
            .with_primary_span(DiagnosticSpan {
                path: path.to_owned(),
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
