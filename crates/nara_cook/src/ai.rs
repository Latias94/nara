//! Native offline AI authoring. Only explicit development imports retain names.
mod build;
mod document;
use crate::diagnostics::{Diagnostic, diagnostics_ok};
pub use document::*;
use krisix::prelude::{DeterministicFpGuard, EnvelopeView, SectionKind, WireLimits};
use krisix_cook::prelude::*;
use nara_asset::{
    AI_EXTENSIONS, AI_IMPORTER, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
};

const SOURCE_LIMIT: usize = 1024 * 1024;
use crate::AI_BUNDLE_MAX_BYTES as MAX_BUNDLE;
pub(crate) const MAX_AI_SYMBOL_BYTES: usize = 256;
pub(crate) const MAX_AI_DIAGNOSTICS: usize = 64;
pub(crate) const MAX_AI_DIAGNOSTIC_MESSAGE_BYTES: usize = 512;
pub(crate) const MAX_AI_DIAGNOSTIC_BYTES: usize = 32 * 1024;
const MAX_AI_ACTIONS: usize = 4096;
const MAX_AI_CONSIDERATIONS: usize = 16 * 1024;
const MAX_AI_SCOPES: usize = 1024;
const MAX_AI_TRANSITIONS: usize = 8192;
const MAX_AI_QUOTA_POOLS: usize = 1024;
const MAX_AI_FACTS: usize = 4096;
const MAX_AI_TASKS: usize = 4096;
const MAX_AI_METHODS: usize = 4096;
const MAX_AI_CROWD_ARCHETYPES: usize = 1024;
const MAX_AI_CROWD_ACTIONS: usize = 4096;
#[derive(Debug, Default, thiserror::Error)]
#[error("AI compilation failed: {0:?}")]
pub struct AiDiagnostics(pub Vec<Diagnostic>);
// Stop formatting at the byte limit, even for parser errors containing source text.
struct BoundedMessage(String);
impl std::fmt::Write for BoundedMessage {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        let remaining = MAX_AI_DIAGNOSTIC_MESSAGE_BYTES - self.0.len();
        if value.len() > remaining {
            self.0
                .push_str(&value[..value.floor_char_boundary(remaining)]);
            return Err(std::fmt::Error);
        }
        self.0.push_str(value);
        Ok(())
    }
}

impl AiDiagnostics {
    fn full(&self) -> bool {
        self.0
            .last()
            .is_some_and(|d| d.code == "nara.ai.diagnostics_truncated")
    }

    fn record(&mut self, code: &str, warning: bool, message: impl std::fmt::Display) {
        use std::fmt::Write;
        if self.full() {
            return;
        }
        let mut text = BoundedMessage(String::new());
        let clipped = write!(text, "{message}").is_err();
        let used = self.0.iter().map(|d| d.message.len()).sum::<usize>();
        const NOTICE: &str = "AI diagnostics truncated";
        let fits = self.0.len() < MAX_AI_DIAGNOSTICS - 1
            && used + text.0.len() + NOTICE.len() <= MAX_AI_DIAGNOSTIC_BYTES;
        if fits {
            let code = format!("nara.ai.{code}");
            self.0.push(if warning {
                Diagnostic::warning(&code, "ai", text.0)
            } else {
                Diagnostic::error(&code, "ai", text.0)
            });
        }
        if !fits || clipped {
            self.0.push(Diagnostic::error(
                "nara.ai.diagnostics_truncated",
                "ai",
                NOTICE,
            ));
        }
    }

    fn error(&mut self, code: &str, message: impl std::fmt::Display) {
        self.record(code, false, message);
    }
    fn extend(&mut self, report: CookDiagnostics) {
        for entry in report.entries() {
            if self.full() {
                break;
            }
            self.record(
                &format!("{:?}", entry.code),
                entry.severity == DiagnosticSeverity::Warning,
                format_args!("{}: {}", entry.subject, entry.message),
            );
        }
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
                self.error("build", e);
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
            Self::Shipping => "nara.ai.krisixbn.v1.krisix-0.2.0.include_symbols=false",
            Self::DevelopmentWithSymbols => "nara.ai.krisixbn.v1.krisix-0.2.0.include_symbols=true",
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

fn failure(code: &str, e: impl std::fmt::Display) -> AiDiagnostics {
    let mut report = AiDiagnostics::default();
    report.error(code, e);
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
    validate_structure(&d)?;
    let brain = build::brain(&d, &mut report);
    let spatial = d.spatial.as_ref().map(build::grid);
    let htn = d.htn.as_ref().and_then(|h| build::domain(h, &mut report));
    let crowd = d.crowd.as_ref().and_then(|c| build::crowd(c, &mut report));
    let Some(brain) = brain else {
        if let Some(grid) = spatial
            && let Err(e) = grid.validate_logical()
        {
            report.error("SpatialInvalidGrid", e);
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

/// Bound authored names and collection counts before any upstream builder can allocate or
/// format diagnostics. These limits are part of the native authoring input contract.
fn validate_structure(d: &AiAuthoringDocument) -> Result<(), AiDiagnostics> {
    fn count(label: &str, n: usize, max: usize) -> Result<(), AiDiagnostics> {
        if n > max {
            return Err(failure(
                "structure_limit",
                format_args!("{label} count exceeds {max}"),
            ));
        }
        Ok(())
    }
    fn symbol(value: &str) -> Result<(), AiDiagnostics> {
        if value.len() > MAX_AI_SYMBOL_BYTES {
            return Err(failure(
                "symbol_limit",
                format_args!("AI symbol exceeds {MAX_AI_SYMBOL_BYTES} bytes"),
            ));
        }
        Ok(())
    }
    const MAX_REFERENCES: usize = 16 * 1024;
    count("actions", d.actions.len(), MAX_AI_ACTIONS)?;
    count("scopes", d.scopes.len(), MAX_AI_SCOPES)?;
    count("quota pools", d.quota_pools.len(), MAX_AI_QUOTA_POOLS)?;
    for pool in &d.quota_pools {
        symbol(&pool.name)?;
    }
    let mut curves = 0;
    for action in &d.actions {
        symbol(&action.name)?;
        curves += action.considerations.len();
    }
    let mut references = 0;
    let mut transitions = 0;
    for scope in &d.scopes {
        symbol(&scope.name)?;
        references += scope.actions.len();
        transitions += scope.transitions.len();
    }
    count("scope actions", references, MAX_REFERENCES)?;
    count("transitions", transitions, MAX_AI_TRANSITIONS)?;
    if let Some(domain) = &d.htn {
        count("facts", domain.facts.len(), MAX_AI_FACTS)?;
        count("tasks", domain.tasks.len(), MAX_AI_TASKS)?;
        count("methods", domain.methods.len(), MAX_AI_METHODS)?;
        for fact in &domain.facts {
            symbol(&fact.name)?;
        }
        let mut links = 0;
        for task in &domain.tasks {
            match task {
                Task::Compound(name) | Task::Pause(name) => symbol(name)?,
                Task::Primitive {
                    name,
                    preconditions,
                    effects,
                    ..
                } => {
                    symbol(name)?;
                    links += preconditions.len() + effects.len();
                }
            }
        }
        for method in &domain.methods {
            links += method.preconditions.len() + method.subtasks.len();
        }
        count(
            "HTN conditions, effects and subtasks",
            links,
            MAX_REFERENCES,
        )?;
    }
    if let Some(crowd) = &d.crowd {
        count(
            "crowd archetypes",
            crowd.archetypes.len(),
            MAX_AI_CROWD_ARCHETYPES,
        )?;
        let mut actions = 0;
        for archetype in &crowd.archetypes {
            symbol(&archetype.name)?;
            actions += archetype.actions.len();
            for action in &archetype.actions {
                symbol(&action.name)?;
                curves += action.inputs.len();
            }
        }
        count("crowd actions", actions, MAX_AI_CROWD_ACTIONS)?;
    }
    count("considerations and curves", curves, MAX_AI_CONSIDERATIONS)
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
            report.error("encode", e);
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
    // The loader selects two page pairs and validates the physical free list on this host.
    let bundle = nara_ai::AiBundleLoader::default()
        .decode(bytes)
        .map_err(|e| e.to_string())?;
    if let Some(grid) = bundle.grid {
        use krisix::prelude::TargetKey;
        use krisix_spatial::grid::FloorPortal;
        let r = grid.requirements().map_err(|e| e.to_string())?;
        // Each allocation must also fit a 32-bit Rust Layout on Wasm. The candidate
        // keys are larger than the equally long byte mask, so cover both here.
        for (count, stride) in [
            (r.page_data, size_of::<f32>()),
            (r.page_refs, size_of::<u32>()),
            (r.tile_tables, size_of::<u32>()),
            (r.cells_per_layer, size_of::<TargetKey>()),
            (r.portals, size_of::<FloorPortal>()),
            (r.row_scratch, size_of::<f32>()),
        ] {
            if count > i32::MAX as usize / stride {
                return Err("AI spatial buffer exceeds 32-bit allocation limit".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) const FIXTURE: &[u8] = br#"(schema:1,channels:1,cadence:1,scopes:[(name:"root",actions:[0])],actions:[(name:"wait",channel:0)],quota_pools:[(name:"unused",capacity:1)])"#;

#[cfg(test)]
mod tests;
