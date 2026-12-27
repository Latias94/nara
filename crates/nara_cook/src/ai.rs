//! Native offline AI authoring. Only explicit development imports retain names.
mod build;
mod document;
use crate::diagnostics::{Diagnostic, diagnostics_ok};
pub use document::*;
use krisix::prelude::{DeterministicFpGuard, EnvelopeView, SectionKind, WireLimits};
use krisix_cook::prelude::*;
use krisix_spatial::FieldLayoutSkew;
use nara_asset::{
    AI_EXTENSIONS, AI_IMPORTER, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
};

const SOURCE_LIMIT: usize = 1024 * 1024;
const MAX_BUNDLE: usize = 16 * 1024 * 1024;
#[derive(Debug, Default, thiserror::Error)]
#[error("AI compilation failed: {0:?}")]
pub struct AiDiagnostics(pub Vec<Diagnostic>);
impl AiDiagnostics {
    fn error(&mut self, code: &str, message: impl Into<String>) {
        self.0
            .push(Diagnostic::error(&format!("nara.ai.{code}"), "ai", message));
    }
    fn extend(&mut self, report: CookDiagnostics) {
        self.0.extend(report.entries().iter().map(|entry| {
            let code = format!("nara.ai.{:?}", entry.code);
            let message = format!("{}: {}", entry.subject, entry.message);
            if entry.severity == DiagnosticSeverity::Warning {
                Diagnostic::warning(&code, "ai", message)
            } else {
                Diagnostic::error(&code, "ai", message)
            }
        }));
    }
    fn build<T>(
        &mut self,
        report: CookDiagnostics,
        build: impl FnOnce() -> Result<T, CookError>,
    ) -> Option<T> {
        let invalid = report.has_errors();
        self.extend(report);
        if invalid {
            return None;
        }
        match build() {
            Ok(v) => Some(v),
            Err(e) => {
                self.error("build", e.to_string());
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AiCookMode {
    #[default]
    Shipping,
    DevelopmentWithSymbols,
}
impl AiCookMode {
    fn version(self) -> &'static str {
        match self {
            Self::Shipping => "nara.ai.krisixbn.v1.include_symbols=false",
            Self::DevelopmentWithSymbols => "nara.ai.krisixbn.v1.include_symbols=true",
        }
    }
}

struct Prepared {
    brain: BuiltBrain,
    spatial: Option<krisix_spatial::grid::GridConfig>,
    htn: Option<BuiltHtnDomain>,
    crowd: Option<BuiltCrowdConfig>,
}
impl Prepared {
    fn extras(&self) -> BundleExtras<'_> {
        let mut extras = BundleExtras::new().with_symbols(false);
        if let Some(g) = &self.spatial {
            extras = extras.with_spatial_grid(g);
        }
        if let Some(h) = &self.htn {
            extras = extras.with_htn_domain(h);
        }
        if let Some(c) = &self.crowd {
            extras = extras.with_crowd_config(c);
        }
        extras
    }
}

fn failure(code: &str, e: impl ToString) -> AiDiagnostics {
    let mut report = AiDiagnostics::default();
    report.error(code, e.to_string());
    report
}
fn prepare(bytes: &[u8]) -> Result<(Prepared, AiDiagnostics), AiDiagnostics> {
    if bytes.len() > SOURCE_LIMIT {
        return Err(failure("limit", "AI source exceeds 1 MiB"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| failure("syntax", e))?;
    let d: AiAuthoringDocument =
        nara_asset::parse_authoring_ron(text).map_err(|e| failure("syntax", e))?;
    if d.schema != 1 {
        return Err(failure("schema", "Expected AI schema 1"));
    }
    let mut report = AiDiagnostics::default();
    let brain = build::brain(&d, &mut report);
    let spatial = d.spatial.as_ref().map(build::grid);
    let htn = d.htn.as_ref().and_then(|h| build::domain(h, &mut report));
    let crowd = d.crowd.as_ref().and_then(|c| build::crowd(c, &mut report));
    let Some(brain) = brain else {
        if let Some(grid) = spatial
            && let Err(e) = grid.validate_logical()
        {
            report.error("SpatialInvalidGrid", e.to_string());
        }
        return Err(report);
    };
    let built = Prepared {
        brain,
        spatial,
        htn,
        crowd,
    };
    report.extend(krisix_cook::validate::diagnose_bundle(
        &built.brain,
        &built.extras(),
    ));
    if !diagnostics_ok(&report.0) {
        return Err(report);
    }
    Ok((built, report))
}

/// The import cache stores only the wire product. Re-run static analysis on cache hits
/// so a warm cook reports the same authored warnings as a cold one.
pub fn diagnose(bytes: &[u8]) -> Result<Vec<Diagnostic>, AiDiagnostics> {
    let _guard = DeterministicFpGuard::enter();
    prepare(bytes).map(|(_, report)| report.0)
}

pub fn compile(
    bytes: &[u8],
    mode: AiCookMode,
) -> Result<(Vec<u8>, Vec<Diagnostic>), AiDiagnostics> {
    let _guard = DeterministicFpGuard::enter();
    let (built, mut report) = prepare(bytes)?;
    let extras = built
        .extras()
        .with_symbols(mode == AiCookMode::DevelopmentWithSymbols);
    let bytes = match cook_bundle(&built.brain, extras) {
        Ok(b) => b.into_bytes(),
        Err(e) => {
            report.error("encode", e.to_string());
            return Err(report);
        }
    };
    if bytes.len() > MAX_BUNDLE {
        report.error("limit", "AI bundle exceeds 16 MiB");
        return Err(report);
    }
    Ok((bytes, report.0))
}

pub fn register(registry: &mut ImporterRegistry, mode: AiCookMode) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        AI_IMPORTER,
        mode.version(),
        SOURCE_LIMIT,
        AI_EXTENSIONS,
        move |bytes, ctx| {
            let (bytes, _) = compile(bytes, mode).map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::AiBundle,
                bytes,
                Vec::new(),
            ))
        },
    )
}

/// Reject symbol directory entries even when their schema is unknown and the normal
/// decoder would skip them as optional metadata. Decode every required payload too.
pub fn validate_shipping(bytes: &[u8]) -> Result<(), String> {
    let _guard = DeterministicFpGuard::enter();
    let limits = WireLimits {
        max_bytes: MAX_BUNDLE as u64,
        max_section_bytes: MAX_BUNDLE as u64,
        ..Default::default()
    };
    let view =
        EnvelopeView::parse_with_support(bytes, &limits, |_, _| true).map_err(|e| e.to_string())?;
    if view.section(SectionKind::DEBUG_SYMBOLS).is_some() {
        return Err("DEBUG_SYMBOLS forbidden in shipping AI bundle".into());
    }
    // The decoder validates host page capacity without allocating physical grid storage.
    let options = DecodeOptions::new().with_spatial(FieldLayoutSkew(0), i32::MAX as usize);
    decode_bundle(bytes, &limits, options).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
pub(crate) const FIXTURE: &[u8] = br#"(schema:1,channels:1,cadence:1,scopes:[(name:"root",actions:[0])],actions:[(name:"wait",channel:0)],quota_pools:[(name:"unused",capacity:1)])"#;

#[cfg(test)]
mod tests;
