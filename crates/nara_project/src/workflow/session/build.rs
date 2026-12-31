use super::*;
use std::collections::VecDeque;

// Preserve the diagnostic stream and the most recent command output separately.
// Leave room in the rebuild reply for the handover report and JSON escaping.
const MAX_LOG_BYTES: usize = 256 * 1024;
const MAX_LINES: usize = 2048;
const MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct BuildLog {
    tail: VecDeque<String>,
    bytes: usize,
    diagnostic_bytes: usize,
    diagnostics: usize,
    omitted: usize,
}
impl BuildLog {
    fn line(&mut self, mut line: String) {
        if line.len() > MAX_LOG_BYTES {
            line = line[line.ceil_char_boundary(line.len() - MAX_LOG_BYTES)..].to_owned();
            self.omitted += 1;
        }
        while self.tail.len() >= MAX_LINES || self.bytes + line.len() > MAX_LOG_BYTES {
            let Some(old) = self.tail.pop_front() else {
                break;
            };
            self.bytes -= old.len();
            self.omitted += 1;
        }
        self.bytes += line.len();
        self.tail.push_back(line);
    }
    fn diagnostic(
        &mut self,
        diagnostic: &nara_cook::cargo::BuildDiagnostic,
        ds: &mut Vec<Diagnostic>,
    ) {
        let item = Diagnostic::from(diagnostic);
        let budget = MAX_DIAGNOSTIC_BYTES - self.diagnostic_bytes;
        if self.diagnostics < MAX_LINES
            && let Ok(encoded) = crate::bounded_json::BoundedJson::encode(&item, budget)
            && encoded.fits()
        {
            self.diagnostic_bytes += encoded.total_bytes;
            self.diagnostics += 1;
            ds.push(item);
        } else {
            self.omitted += 1;
        }
        for child in &diagnostic.children {
            self.diagnostic(child, ds);
        }
    }
}
pub fn build_game(
    project: &Path,
    initial: &RunOptions,
    binary: Option<&str>,
    release: bool,
    stop: impl Fn() -> bool,
    ds: &mut Vec<Diagnostic>,
) -> Result<PathBuf, String> {
    let package = CargoPackage::read(project).map_err(|e| e.to_string())?;
    let binary = binary
        .or(initial.binary.as_deref())
        .unwrap_or_else(|| package.default_binary());
    let mut features = package.supervised_features(binary);
    features.extend(initial.features.iter().map(String::as_str));
    if matches!(initial.assets, AssetMode::Source) {
        features.extend(
            ["desktop", "source", "hot-reload"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    }
    features.sort_unstable();
    features.dedup();
    let request = BuildRequest {
        features: &features,
        release: initial.release || release,
        no_default_features: matches!(initial.assets, AssetMode::Source),
        ..BuildRequest::new(project, package.name(), binary)
    };
    let mut output = BuildLog::default();
    let result = build_interruptible(&request, ProjectTrust::Trusted, stop, |event| match event {
        BuildEvent::Diagnostic { diagnostic, .. } => output.diagnostic(&diagnostic, ds),
        BuildEvent::Output(line) => output.line(line.text),
    });
    if output.omitted != 0 {
        ds.push(Diagnostic::warning(
            "nara.build.truncated",
            "build",
            format!(
                "{} log lines or diagnostics omitted or shortened",
                output.omitted
            ),
        ));
    }
    result.map_err(|e| {
        let mut d = Diagnostic::from(&e);
        d.notes.extend(output.tail);
        ds.push(d);
        e.to_string()
    })
}

#[test]
fn build_log_retains_bounded_utf8_tail() {
    let mut log = BuildLog::default();
    log.line("old".into());
    log.line("界".repeat(MAX_LOG_BYTES));
    assert!(log.bytes <= MAX_LOG_BYTES);
    for _ in 0..MAX_LINES + 1 {
        log.line(String::new());
    }
    assert_eq!(log.tail.len(), MAX_LINES);
    assert_eq!(log.bytes, 0);
    assert!(log.omitted >= 3);
}
