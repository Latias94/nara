//! Deterministic localization, dialogue, and rare-character corpus collection for ADR-021
//! offline font subsetting (`skera` + `harfrust` parity gate).
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    iter::Peekable,
    path::{Path, PathBuf},
};

use nara_asset_formats::font::FontFace;

use crate::{
    DeliveryImporters,
    font_subset::{FontFeatureSetting, FontRunDirection, FontRunSpec},
};

/// Default per-source size cap (32 MiB) enforced before allocating full file contents.
pub const DEFAULT_MAX_CORPUS_SOURCE_BYTES: usize = 32 * 1024 * 1024;

/// Common East Asian / CJK punctuation recommended alongside narrative corpora.
pub const CJK_COMMON_PUNCTUATION: &str = "，。、；：？！「」『』《》〈〉【】（）〔〕—–…·・～　“”‘’";

/// Supported authoring source formats for font corpus extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FontCorpusSourceKind {
    /// Authored `.dialogue.ron` graphs (canonical Nara `DialogueGraphSource`).
    DialogueRon,
    /// Inline / ad-hoc RON files containing string literals (explicitly opted into).
    InlineRon,
    /// Markdown dialogue scripts (`.dialogue.md`).
    DialogueMarkdown,
    /// Gettext `.po` translation catalogs.
    GettextPo,
    /// Project Fluent `.ftl` localization files.
    FluentFtl,
    /// Raw UTF-8 character or phrase lexicons (e.g. 3,500 common CJK + rare Three Kingdoms names).
    RawLexicon,
}

impl FontCorpusSourceKind {
    /// Classifies a file path using canonical Nara suffix constants (`nara_asset::DIALOGUE_EXTENSIONS`)
    /// plus auxiliary localization/lexicon formats.
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let lower = name.to_ascii_lowercase();
        if nara_asset::DIALOGUE_EXTENSIONS
            .iter()
            .any(|ext| lower.ends_with(&format!(".{ext}")))
        {
            Some(Self::DialogueRon)
        } else if lower.ends_with(".dialogue.md") {
            Some(Self::DialogueMarkdown)
        } else if lower.ends_with(".po") {
            Some(Self::GettextPo)
        } else if lower.ends_with(".ftl") {
            Some(Self::FluentFtl)
        } else if lower.ends_with(".lexicon") || lower.ends_with(".lexicon.txt") {
            Some(Self::RawLexicon)
        } else {
            None
        }
    }
}

/// Errors raised while collecting corpus text or auditing coverage against source fonts.
#[derive(Debug, thiserror::Error)]
pub enum FontCorpusError {
    #[error("could not read corpus source '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("refused to follow symlink or reparse point at '{path}'")]
    LinkRejected { path: PathBuf },
    #[error("corpus source '{path}' is not valid UTF-8: {source}")]
    InvalidUtf8 {
        path: PathBuf,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("unsupported corpus source suffix for '{path}'")]
    UnsupportedSource { path: PathBuf },
    #[error("corpus source '{label}' ({bytes} bytes) exceeds limit of {limit} bytes")]
    SourceTooLarge {
        label: String,
        bytes: usize,
        limit: usize,
    },
    #[error("failed to parse {kind:?} corpus source '{label}': {message}")]
    Parse {
        label: String,
        kind: FontCorpusSourceKind,
        message: String,
    },
    #[error("font fallback stack is empty")]
    EmptyFaceStack,
    #[error("invalid source font at stack index {face_index}: {message}")]
    InvalidFontFace { face_index: usize, message: String },
}

/// Shaping metadata applied when converting a [`FontCorpusReport`] into [`FontRunSpec`] inputs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FontCorpusRunOptions {
    pub language: Option<String>,
    pub script: Option<[u8; 4]>,
    pub direction: FontRunDirection,
    pub features: Vec<FontFeatureSetting>,
    pub variations: Vec<([u8; 4], f32)>,
}

impl FontCorpusRunOptions {
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    #[must_use]
    pub fn with_script(mut self, script: [u8; 4]) -> Self {
        self.script = Some(script);
        self
    }

    #[must_use]
    pub fn with_direction(mut self, direction: FontRunDirection) -> Self {
        self.direction = direction;
        self
    }

    #[must_use]
    pub fn with_feature(mut self, tag: [u8; 4], value: u32) -> Self {
        self.features.push(FontFeatureSetting { tag, value });
        self
    }

    #[must_use]
    pub fn with_variation(mut self, tag: [u8; 4], value: f32) -> Self {
        self.variations.push((tag, value));
        self
    }

    fn build_run(&self, text: String) -> FontRunSpec {
        FontRunSpec {
            text,
            language: self.language.clone(),
            script: self.script,
            direction: self.direction,
            features: self.features.clone(),
            variations: self.variations.clone(),
        }
    }
}

/// Per-source accounting recorded in [`FontCorpusReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontCorpusSourceSummary {
    pub label: String,
    pub kind: FontCorpusSourceKind,
    pub input_bytes: usize,
    pub extracted_runs: usize,
    pub unique_scalars: usize,
}

/// Exact missing visible character reported before shipping so rare names never become tofu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MissingGlyphEntry {
    pub ch: char,
    pub codepoint: u32,
}

impl MissingGlyphEntry {
    #[must_use]
    pub const fn new(ch: char) -> Self {
        Self {
            ch,
            codepoint: ch as u32,
        }
    }

    /// Formats the Unicode scalar codepoint in canonical `U+XXXX` notation.
    #[must_use]
    pub fn codepoint_hex(self) -> String {
        format!("U+{:04X}", self.codepoint)
    }
}

/// Pre-ship glyph coverage check across an ordered font fallback stack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontCoverageDiagnostic {
    pub total_unique_scalars: usize,
    pub covered_scalars: usize,
    pub missing: Vec<MissingGlyphEntry>,
}

impl FontCoverageDiagnostic {
    /// Returns `true` when every visible corpus scalar maps to a non-`.notdef` glyph.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }

    /// Missing characters in ascending Unicode scalar order.
    #[must_use]
    pub fn missing_chars(&self) -> Vec<char> {
        self.missing.iter().map(|entry| entry.ch).collect()
    }

    /// Missing codepoints in ascending order.
    #[must_use]
    pub fn missing_codepoints(&self) -> Vec<u32> {
        self.missing.iter().map(|entry| entry.codepoint).collect()
    }

    /// Formats a human-readable diagnostic listing exact missing characters and codepoints.
    #[must_use]
    pub fn format_summary(&self) -> String {
        if self.missing.is_empty() {
            return format!(
                "Font coverage complete: {}/{} unique visible scalars covered.",
                self.covered_scalars, self.total_unique_scalars
            );
        }
        let sample = self
            .missing
            .iter()
            .map(|entry| format!("'{}' ({})", entry.ch, entry.codepoint_hex()))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Missing {} of {} unique visible scalars ({} covered): {}",
            self.missing.len(),
            self.total_unique_scalars,
            self.covered_scalars,
            sample
        )
    }
}

/// Deduplicated, deterministic corpus output ready for `cook_font_subsets` and pre-ship checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontCorpusReport {
    /// Deduplicated visible characters in ascending Unicode scalar order.
    pub scalars: Vec<char>,
    /// Deduplicated visible Unicode scalar values (`char as u32`) in ascending order.
    pub codepoints: BTreeSet<u32>,
    /// Deduplicated, deterministically sorted extracted runs preserving contextual shaping pairs.
    pub runs: Vec<String>,
    /// Accounting for each ingested source in deterministic sorted order by `(label, kind)`.
    pub sources: Vec<FontCorpusSourceSummary>,
    pub total_input_bytes: usize,
    /// Stable BLAKE3 fingerprint over the sorted scalar and run sets.
    pub corpus_digest: [u8; 32],
}

impl FontCorpusReport {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scalars.is_empty()
    }

    /// Concatenates every deduplicated visible scalar in ascending Unicode scalar order.
    #[must_use]
    pub fn scalar_text(&self) -> String {
        self.scalars.iter().copied().collect()
    }

    /// Builds a single compact [`FontRunSpec`] containing all deduplicated sorted visible scalars.
    #[must_use]
    pub fn to_scalar_run(&self, options: &FontCorpusRunOptions) -> FontRunSpec {
        options.build_run(self.scalar_text())
    }

    /// Builds deduplicated, deterministically sorted contextual [`FontRunSpec`] entries ready to
    /// feed directly into [`crate::font_subset::cook_font_subsets`].
    #[must_use]
    pub fn to_font_runs(&self, options: &FontCorpusRunOptions) -> Vec<FontRunSpec> {
        if self.runs.is_empty() && !self.scalars.is_empty() {
            return vec![self.to_scalar_run(options)];
        }
        self.runs
            .iter()
            .map(|run| options.build_run(run.clone()))
            .collect()
    }

    /// Audits every collected visible scalar against an ordered fallback stack of [`FontFace`]s.
    ///
    /// Returns exact missing characters and codepoints so rare names (e.g. `彧毌蒯笮郯邳鄄`)
    /// are caught before shipping rather than silently turning into tofu boxes.
    pub fn audit_coverage(
        &self,
        faces: &[FontFace],
    ) -> Result<FontCoverageDiagnostic, FontCorpusError> {
        if faces.is_empty() {
            return Err(FontCorpusError::EmptyFaceStack);
        }
        let report = DeliveryImporters::audit_font_scalars(faces, self.scalars.iter().copied());
        Ok(FontCoverageDiagnostic {
            total_unique_scalars: report.total_unique,
            covered_scalars: report.covered,
            missing: report
                .missing
                .into_iter()
                .map(MissingGlyphEntry::new)
                .collect(),
        })
    }

    /// Convenience wrapper around [`Self::audit_coverage`] for raw SFNT byte slices and face indices.
    pub fn audit_font_bytes(
        &self,
        sfnt_faces: &[(&[u8], u32)],
    ) -> Result<FontCoverageDiagnostic, FontCorpusError> {
        if sfnt_faces.is_empty() {
            return Err(FontCorpusError::EmptyFaceStack);
        }
        let mut faces = Vec::with_capacity(sfnt_faces.len());
        for (face_index, &(bytes, index)) in sfnt_faces.iter().enumerate() {
            let face = FontFace::from_slice(bytes, index).map_err(|error| {
                FontCorpusError::InvalidFontFace {
                    face_index,
                    message: error.to_string(),
                }
            })?;
            faces.push(face);
        }
        self.audit_coverage(&faces)
    }
}

/// Deterministic localization, dialogue, and lexicon corpus collector.
#[derive(Clone, Debug)]
pub struct FontCorpusCollector {
    max_source_bytes: usize,
    scalars: BTreeSet<char>,
    runs: BTreeSet<String>,
    sources: Vec<FontCorpusSourceSummary>,
    total_input_bytes: usize,
}

impl Default for FontCorpusCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl FontCorpusCollector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_source_bytes: DEFAULT_MAX_CORPUS_SOURCE_BYTES,
            scalars: BTreeSet::new(),
            runs: BTreeSet::new(),
            sources: Vec::new(),
            total_input_bytes: 0,
        }
    }

    /// Overrides the maximum byte length admitted per ingested source.
    #[must_use]
    pub fn with_max_source_bytes(mut self, limit: usize) -> Self {
        self.max_source_bytes = limit.max(1);
        self
    }

    /// Adds printable ASCII (U+0020..=U+007E: Latin letters, digits, symbols) to the corpus.
    pub fn add_ascii_printable(&mut self) -> &mut Self {
        let text: String = (' '..='~').collect();
        self.ingest_runs(
            "builtin:ascii-printable",
            FontCorpusSourceKind::RawLexicon,
            text.len(),
            [text],
        );
        self
    }

    /// Adds common East Asian / CJK fullwidth punctuation to the corpus.
    pub fn add_cjk_common_punctuation(&mut self) -> &mut Self {
        self.ingest_runs(
            "builtin:cjk-punctuation",
            FontCorpusSourceKind::RawLexicon,
            CJK_COMMON_PUNCTUATION.len(),
            [CJK_COMMON_PUNCTUATION.to_owned()],
        );
        self
    }

    /// Ingests a raw UTF-8 lexicon string (common CJK sets, rare character names, digits, symbols).
    pub fn add_raw_lexicon(
        &mut self,
        label: impl Into<String>,
        text: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, text.len())?;
        let text = strip_bom(text);
        let runs: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        self.ingest_runs(&label, FontCorpusSourceKind::RawLexicon, text.len(), runs);
        Ok(self)
    }

    /// Ingests a canonical Nara `.dialogue.ron` graph strictly through `DialogueGraphSource`.
    ///
    /// Schema and validation errors are returned directly rather than silently falling back.
    /// For ad-hoc inline RON documents, call [`Self::add_inline_ron`].
    pub fn add_dialogue_ron(
        &mut self,
        label: impl Into<String>,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, source.len())?;
        let source = strip_bom(source);
        let runs =
            extract_formal_dialogue_ron(source).map_err(|message| FontCorpusError::Parse {
                label: label.clone(),
                kind: FontCorpusSourceKind::DialogueRon,
                message,
            })?;
        self.ingest_runs(
            &label,
            FontCorpusSourceKind::DialogueRon,
            source.len(),
            runs,
        );
        Ok(self)
    }

    /// Ingests an ad-hoc inline RON source by decoding its string literals (including UTF-8,
    /// `\u{...}`, `\xHH` byte escapes, and raw `r#"..."#` strings).
    pub fn add_inline_ron(
        &mut self,
        label: impl Into<String>,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, source.len())?;
        let source = strip_bom(source);
        let runs =
            extract_ron_string_literals(source).map_err(|message| FontCorpusError::Parse {
                label: label.clone(),
                kind: FontCorpusSourceKind::InlineRon,
                message,
            })?;
        self.ingest_runs(&label, FontCorpusSourceKind::InlineRon, source.len(), runs);
        Ok(self)
    }

    /// Ingests a `.dialogue.md` Markdown dialogue script.
    pub fn add_dialogue_md(
        &mut self,
        label: impl Into<String>,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, source.len())?;
        let source = strip_bom(source);
        let runs = extract_dialogue_markdown(source);
        self.ingest_runs(
            &label,
            FontCorpusSourceKind::DialogueMarkdown,
            source.len(),
            runs,
        );
        Ok(self)
    }

    /// Ingests a gettext `.po` translation catalog with byte-escape and plural completeness parity
    /// matching `nara_content::loc::parse_po_localization`.
    pub fn add_po(
        &mut self,
        label: impl Into<String>,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, source.len())?;
        let source = strip_bom(source);
        let runs = extract_po_strings(source).map_err(|message| FontCorpusError::Parse {
            label: label.clone(),
            kind: FontCorpusSourceKind::GettextPo,
            message,
        })?;
        self.ingest_runs(&label, FontCorpusSourceKind::GettextPo, source.len(), runs);
        Ok(self)
    }

    /// Ingests a Project Fluent `.ftl` localization resource.
    pub fn add_ftl(
        &mut self,
        label: impl Into<String>,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, source.len())?;
        let source = strip_bom(source);
        let runs = extract_ftl_strings(source);
        self.ingest_runs(&label, FontCorpusSourceKind::FluentFtl, source.len(), runs);
        Ok(self)
    }

    /// Dispatches ingestion by explicit [`FontCorpusSourceKind`].
    pub fn add_source(
        &mut self,
        label: impl Into<String>,
        kind: FontCorpusSourceKind,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        match kind {
            FontCorpusSourceKind::DialogueRon => self.add_dialogue_ron(label, source),
            FontCorpusSourceKind::InlineRon => self.add_inline_ron(label, source),
            FontCorpusSourceKind::DialogueMarkdown => self.add_dialogue_md(label, source),
            FontCorpusSourceKind::GettextPo => self.add_po(label, source),
            FontCorpusSourceKind::FluentFtl => self.add_ftl(label, source),
            FontCorpusSourceKind::RawLexicon => self.add_raw_lexicon(label, source),
        }
    }

    /// Reads and ingests one corpus file, inferring its format from its filename suffix.
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> Result<&mut Self, FontCorpusError> {
        let path = path.as_ref();
        let kind = FontCorpusSourceKind::from_path(path).ok_or_else(|| {
            FontCorpusError::UnsupportedSource {
                path: path.to_path_buf(),
            }
        })?;
        self.add_file_with_kind(path, kind)
    }

    /// Reads and ingests one regular corpus file with bounded reads (`open_and_read_bounded`),
    /// rejecting symlinks/reparse points and files exceeding `max_source_bytes` before allocation.
    pub fn add_file_with_kind(
        &mut self,
        path: impl AsRef<Path>,
        kind: FontCorpusSourceKind,
    ) -> Result<&mut Self, FontCorpusError> {
        let path = path.as_ref();
        let meta = fs::symlink_metadata(path).map_err(|source| FontCorpusError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if nara_core::fs::is_link(&meta) {
            return Err(FontCorpusError::LinkRejected {
                path: path.to_path_buf(),
            });
        }
        let label = normalize_label(path);
        let bytes = nara_core::vfs::open_and_read_bounded(path, self.max_source_bytes).map_err(
            |source| {
                if source.kind() == io::ErrorKind::FileTooLarge {
                    let reported = usize::try_from(meta.len())
                        .unwrap_or(usize::MAX)
                        .max(self.max_source_bytes.saturating_add(1));
                    FontCorpusError::SourceTooLarge {
                        label: label.clone(),
                        bytes: reported,
                        limit: self.max_source_bytes,
                    }
                } else {
                    FontCorpusError::Io {
                        path: path.to_path_buf(),
                        source,
                    }
                }
            },
        )?;
        let text = std::str::from_utf8(&bytes).map_err(|source| FontCorpusError::InvalidUtf8 {
            path: path.to_path_buf(),
            source,
        })?;
        self.add_source(label, kind, text)
    }

    /// Deterministically walks `root` in sorted path order and ingests every recognized corpus file.
    ///
    /// Rejects symlinks and Windows junctions/reparse points at `root` and skips them during
    /// traversal. Returns the number of ingested files.
    pub fn scan_directory(&mut self, root: impl AsRef<Path>) -> Result<usize, FontCorpusError> {
        let root = root.as_ref();
        let meta = fs::symlink_metadata(root).map_err(|source| FontCorpusError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        if nara_core::fs::is_link(&meta) {
            return Err(FontCorpusError::LinkRejected {
                path: root.to_path_buf(),
            });
        }
        let mut files = Vec::new();
        collect_supported_files(root, &mut files)?;
        files.sort_by_cached_key(|(a, _)| normalize_label(a));
        for (path, kind) in &files {
            self.add_file_with_kind(path, *kind)?;
        }
        Ok(files.len())
    }

    /// Finalizes the collected corpus into a deterministic [`FontCorpusReport`].
    #[must_use]
    pub fn build(&self) -> FontCorpusReport {
        let scalars: Vec<char> = self.scalars.iter().copied().collect();
        let codepoints: BTreeSet<u32> = scalars.iter().map(|&ch| ch as u32).collect();
        let runs: Vec<String> = self.runs.iter().cloned().collect();
        let mut sources = self.sources.clone();
        sources.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.kind.cmp(&b.kind)));

        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nara.font.corpus.v1");
        hasher.update(&(scalars.len() as u64).to_le_bytes());
        for &ch in &scalars {
            hasher.update(&(ch as u32).to_le_bytes());
        }
        hasher.update(&(runs.len() as u64).to_le_bytes());
        for run in &runs {
            hasher.update(&(run.len() as u64).to_le_bytes());
            hasher.update(run.as_bytes());
        }
        FontCorpusReport {
            scalars,
            codepoints,
            runs,
            sources,
            total_input_bytes: self.total_input_bytes,
            corpus_digest: *hasher.finalize().as_bytes(),
        }
    }

    fn check_limit(&self, label: &str, bytes: usize) -> Result<(), FontCorpusError> {
        if bytes > self.max_source_bytes {
            return Err(FontCorpusError::SourceTooLarge {
                label: label.to_owned(),
                bytes,
                limit: self.max_source_bytes,
            });
        }
        Ok(())
    }

    fn ingest_runs(
        &mut self,
        label: &str,
        kind: FontCorpusSourceKind,
        input_bytes: usize,
        runs: impl IntoIterator<Item = String>,
    ) {
        let mut local_scalars = BTreeSet::new();
        let mut extracted_runs = 0usize;
        for run in runs {
            let trimmed = run.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut has_visible = false;
            for ch in trimmed.chars() {
                if DeliveryImporters::requires_glyph(ch) {
                    has_visible = true;
                    local_scalars.insert(ch);
                    self.scalars.insert(ch);
                }
            }
            if has_visible {
                extracted_runs += 1;
                self.runs.insert(trimmed.to_owned());
            }
        }
        self.total_input_bytes = self.total_input_bytes.saturating_add(input_bytes);
        self.sources.push(FontCorpusSourceSummary {
            label: label.to_owned(),
            kind,
            input_bytes,
            extracted_runs,
            unique_scalars: local_scalars.len(),
        });
    }
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn normalize_label(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn collect_supported_files(
    dir: &Path,
    out: &mut Vec<(PathBuf, FontCorpusSourceKind)>,
) -> Result<(), FontCorpusError> {
    let entries = fs::read_dir(dir).map_err(|source| FontCorpusError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| FontCorpusError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        children.push(entry.path());
    }
    children.sort_by_cached_key(|a| normalize_label(a));
    for path in children {
        let meta = fs::symlink_metadata(&path).map_err(|source| FontCorpusError::Io {
            path: path.clone(),
            source,
        })?;
        if nara_core::fs::is_link(&meta) {
            continue;
        }
        if meta.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && matches!(name, ".git" | "target" | "node_modules")
            {
                continue;
            }
            collect_supported_files(&path, out)?;
        } else if meta.is_file()
            && let Some(kind) = FontCorpusSourceKind::from_path(&path)
        {
            out.push((path, kind));
        }
    }
    Ok(())
}

fn extract_formal_dialogue_ron(source: &str) -> Result<Vec<String>, String> {
    let parsed =
        nara_narrative::DialogueGraphSource::from_ron(source).map_err(|error| error.to_string())?;
    let mut runs = Vec::new();
    for node in parsed.asset().nodes() {
        match &node.kind {
            nara_narrative::DialogueNodeKind::Line {
                speaker_key,
                text_key,
                args,
                ..
            } => {
                if let Some(speaker) = speaker_key {
                    runs.push(speaker.clone());
                }
                runs.push(text_key.clone());
                collect_narrative_arg_strings(args, &mut runs);
            }
            nara_narrative::DialogueNodeKind::Choice {
                prompt_key,
                prompt_args,
                options,
                ..
            } => {
                if let Some(prompt) = prompt_key {
                    runs.push(prompt.clone());
                }
                collect_narrative_arg_strings(prompt_args, &mut runs);
                for option in options {
                    runs.push(option.text_key.clone());
                    collect_narrative_arg_strings(&option.args, &mut runs);
                }
            }
            nara_narrative::DialogueNodeKind::Mutate { mutations, .. } => {
                for mutation in mutations {
                    if let nara_narrative::NarrativeMutation::Set {
                        value: nara_narrative::NarrativeValue::Text(text),
                        ..
                    } = mutation
                    {
                        runs.push(text.clone());
                    }
                }
            }
            nara_narrative::DialogueNodeKind::Command { command, .. } => {
                for value in command.args.values() {
                    if let nara_narrative::NarrativeValue::Text(text) = value {
                        runs.push(text.clone());
                    }
                }
            }
            nara_narrative::DialogueNodeKind::Branch { .. }
            | nara_narrative::DialogueNodeKind::Jump { .. }
            | nara_narrative::DialogueNodeKind::End => {}
        }
    }
    Ok(runs)
}

fn collect_narrative_arg_strings(
    args: &[(String, nara_narrative::NarrativeArgSource)],
    out: &mut Vec<String>,
) {
    for (_, source) in args {
        if let nara_narrative::NarrativeArgSource::Literal(nara_narrative::NarrativeValue::Text(
            text,
        )) = source
        {
            out.push(text.clone());
        }
    }
}

fn extract_ron_string_literals(source: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut rest = source;
    let mut prev_ident_char = false;

    while !rest.is_empty() {
        // Line comment
        if let Some(after) = rest.strip_prefix("//") {
            rest = match after.find('\n') {
                Some(nl) => &after[nl + 1..],
                None => "",
            };
            prev_ident_char = false;
            continue;
        }
        // Nested block comment
        if let Some(mut after) = rest.strip_prefix("/*") {
            let mut depth = 1usize;
            while !after.is_empty() && depth > 0 {
                if let Some(next) = after.strip_prefix("/*") {
                    depth += 1;
                    after = next;
                } else if let Some(next) = after.strip_prefix("*/") {
                    depth -= 1;
                    after = next;
                } else {
                    let ch = after.chars().next().expect("non-empty str");
                    after = &after[ch.len_utf8()..];
                }
            }
            if depth > 0 {
                return Err("unterminated block comment in RON source".into());
            }
            rest = after;
            prev_ident_char = false;
            continue;
        }
        // Raw string literal: `r"..."` or `r#"..."#`
        if !prev_ident_char && let Some(after_r) = rest.strip_prefix('r') {
            let hashes = after_r.bytes().take_while(|&b| b == b'#').count();
            if let Some(body) = after_r[hashes..].strip_prefix('"') {
                let closer = format!("\"{}", "#".repeat(hashes));
                let Some(end) = body.find(&closer) else {
                    return Err("unterminated raw string literal in RON source".into());
                };
                out.push(body[..end].to_owned());
                rest = &body[end + closer.len()..];
                prev_ident_char = false;
                continue;
            }
        }
        // Quoted string literal with RON escape decoding (including `\xHH` bytes and `\u{...}`)
        if let Some(after_quote) = rest.strip_prefix('"') {
            let (decoded, remaining) = decode_ron_quoted_string(after_quote)?;
            out.push(decoded);
            rest = remaining;
            prev_ident_char = false;
            continue;
        }
        // Character literal: advance strictly by UTF-8 scalar lengths (never fixed byte offsets).
        if let Some(after_tick) = rest.strip_prefix('\'') {
            rest = skip_ron_char_literal(after_tick)?;
            prev_ident_char = false;
            continue;
        }
        let ch = rest.chars().next().expect("non-empty str");
        prev_ident_char = ch.is_ascii_alphanumeric() || ch == '_';
        rest = &rest[ch.len_utf8()..];
    }
    Ok(out)
}

fn decode_ron_quoted_string(mut rest: &str) -> Result<(String, &str), String> {
    let mut bytes = Vec::new();
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        match ch {
            '"' => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| "RON string byte escapes do not form valid UTF-8".to_owned())?;
                return Ok((text, rest));
            }
            '\\' => {
                let Some(esc) = rest.chars().next() else {
                    return Err("unterminated escape sequence in RON string".into());
                };
                rest = &rest[esc.len_utf8()..];
                match esc {
                    'n' => bytes.push(b'\n'),
                    'r' => bytes.push(b'\r'),
                    't' => bytes.push(b'\t'),
                    '\\' => bytes.push(b'\\'),
                    '"' => bytes.push(b'"'),
                    '\'' => bytes.push(b'\''),
                    '0' => bytes.push(0),
                    'x' => {
                        let hex = rest
                            .get(..2)
                            .ok_or_else(|| "short \\xHH escape in RON string".to_owned())?;
                        let byte = u8::from_str_radix(hex, 16)
                            .map_err(|_| format!("invalid hex escape '\\x{hex}' in RON string"))?;
                        bytes.push(byte);
                        rest = &rest[2..];
                    }
                    'u' => {
                        let Some(after_brace) = rest.strip_prefix('{') else {
                            return Err("expected '{' after \\u in RON string".into());
                        };
                        let Some(close) = after_brace.find('}') else {
                            return Err("unterminated \\u{...} escape in RON string".into());
                        };
                        let hex = &after_brace[..close];
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| format!("invalid unicode escape '\\u{{{hex}}}'"))?;
                        let scalar = char::from_u32(code)
                            .ok_or_else(|| format!("invalid Unicode scalar U+{code:04X}"))?;
                        let mut buf = [0u8; 4];
                        bytes.extend_from_slice(scalar.encode_utf8(&mut buf).as_bytes());
                        rest = &after_brace[close + 1..];
                    }
                    other => {
                        return Err(format!("unknown escape '\\{other}' in RON string"));
                    }
                }
            }
            other => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    Err("unterminated string literal in RON source".into())
}

fn skip_ron_char_literal(mut rest: &str) -> Result<&str, String> {
    let Some(first) = rest.chars().next() else {
        return Err("unterminated character literal in RON source".into());
    };
    rest = &rest[first.len_utf8()..];
    if first == '\\' {
        let Some(esc) = rest.chars().next() else {
            return Err("unterminated escape in RON character literal".into());
        };
        rest = &rest[esc.len_utf8()..];
        match esc {
            'n' | 'r' | 't' | '\\' | '\'' | '"' | '0' => {}
            'x' => {
                let hex = rest
                    .get(..2)
                    .ok_or_else(|| "short \\xHH escape in RON character literal".to_owned())?;
                u8::from_str_radix(hex, 16)
                    .map_err(|_| format!("invalid hex escape '\\x{hex}' in RON char literal"))?;
                rest = &rest[2..];
            }
            'u' => {
                let Some(after_brace) = rest.strip_prefix('{') else {
                    return Err("expected '{' after \\u in RON character literal".into());
                };
                let Some(close) = after_brace.find('}') else {
                    return Err("unterminated \\u{...} in RON character literal".into());
                };
                let hex = &after_brace[..close];
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|_| format!("invalid unicode escape '\\u{{{hex}}}'"))?;
                if char::from_u32(code).is_none() {
                    return Err(format!("invalid Unicode scalar U+{code:04X}"));
                }
                rest = &after_brace[close + 1..];
            }
            other => {
                return Err(format!(
                    "unknown escape '\\{other}' in RON character literal"
                ));
            }
        }
    } else if first == '\'' {
        return Err("empty character literal in RON source".into());
    }
    rest.strip_prefix('\'')
        .ok_or_else(|| "unterminated or multi-character literal in RON source".to_owned())
}

fn extract_dialogue_markdown(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let mut start_line = 0usize;
    // Skip leading YAML frontmatter ONLY when a matching closing `---` or `...` exists.
    if lines.first().is_some_and(|line| line.trim() == "---")
        && let Some(close_idx) = lines
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, line)| matches!(line.trim(), "---" | "...").then_some(idx))
    {
        start_line = close_idx + 1;
    }

    let mut out = Vec::new();
    let mut in_fence = false;
    let mut in_html_comment = false;

    for raw_line in &lines[start_line..] {
        let stripped_comments = strip_markdown_html_comments(raw_line, &mut in_html_comment);
        let trimmed = stripped_comments.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        // Skip thematic breaks.
        if trimmed.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) && trimmed.len() >= 3 {
            continue;
        }
        let mut line = trimmed;
        while let Some(rest) = line.strip_prefix('>') {
            line = rest.trim_start();
        }
        if line.starts_with('#') {
            line = line.trim_start_matches('#').trim();
        }
        if let Some(rest) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
        {
            line = rest.trim_start();
        }
        let cleaned = strip_markdown_inline(line);
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

fn strip_markdown_html_comments(line: &str, in_comment: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while !rest.is_empty() {
        if *in_comment {
            if let Some(end) = rest.find("-->") {
                *in_comment = false;
                rest = &rest[end + 3..];
            } else {
                return out;
            }
        } else if let Some(start) = rest.find("<!--") {
            out.push_str(&rest[..start]);
            *in_comment = true;
            rest = &rest[start + 4..];
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

fn strip_markdown_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut prev_char: Option<char> = None;

    while !rest.is_empty() {
        // Wiki / glossary link: `[[id|label]]` or `[[term]]` -> keep visible label.
        if let Some(after) = rest.strip_prefix("[[")
            && !after.starts_with('[')
            && let Some(close) = after.find("]]")
        {
            let inner = &after[..close];
            if !inner.contains('[') && !inner.contains(']') {
                let visible = match inner.split_once('|') {
                    Some((_, label)) if !label.trim().is_empty() => label.trim(),
                    _ => inner.trim(),
                };
                out.push_str(visible);
                prev_char = visible.chars().last();
                rest = &after[close + 2..];
                continue;
            }
        }
        // Standard Markdown link `[label](url)` -> keep visible label.
        if let Some(after) = rest.strip_prefix('[')
            && let Some(close_bracket) = after.find(']')
            && after[close_bracket + 1..].starts_with('(')
            && let Some(close_paren) = after[close_bracket + 2..].find(')')
        {
            let label = strip_markdown_inline(&after[..close_bracket]);
            out.push_str(&label);
            prev_char = label.chars().last();
            rest = &after[close_bracket + 2 + close_paren + 1..];
            continue;
        }
        // Bold / strong emphasis delimiters (`**` / `__`)
        if let Some(after) = rest.strip_prefix("**").or_else(|| rest.strip_prefix("__")) {
            rest = after;
            continue;
        }
        let ch = rest.chars().next().expect("non-empty str");
        let next_rest = &rest[ch.len_utf8()..];
        let next_char = next_rest.chars().next();
        rest = next_rest;

        if matches!(ch, '*' | '`') {
            continue;
        }
        // Preserve intra-word underscores (e.g. `A_B`, `unit_id`) while stripping boundary `_em_`.
        if ch == '_' {
            let intra_word = prev_char.is_some_and(char::is_alphanumeric)
                && next_char.is_some_and(char::is_alphanumeric);
            if !intra_word {
                continue;
            }
        }
        out.push(ch);
        prev_char = Some(ch);
    }
    out.trim().to_owned()
}

fn extract_po_strings(source: &str) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum PoField {
        Context,
        MsgId,
        PluralId,
        MsgStr,
        PluralStr(u8),
    }

    #[derive(Default)]
    struct PoMessage {
        fuzzy: bool,
        active: Option<PoField>,
        fields: BTreeMap<PoField, Vec<u8>>,
    }

    impl PoMessage {
        fn has_translation(&self) -> bool {
            matches!(self.active, Some(PoField::MsgStr | PoField::PluralStr(_)))
        }

        fn flush(&mut self, out: &mut Vec<String>) -> Result<(), String> {
            let message = std::mem::take(self);
            if message.fields.is_empty() {
                return Ok(());
            }
            let is_header = message
                .fields
                .get(&PoField::MsgId)
                .is_some_and(Vec::is_empty)
                && !message.fields.contains_key(&PoField::Context)
                && !message.fields.contains_key(&PoField::PluralId);
            if is_header || message.fuzzy {
                return Ok(());
            }
            let has_plural = message.fields.contains_key(&PoField::PluralId);
            if has_plural {
                let mut forms = Vec::new();
                for (field, bytes) in message.fields {
                    if matches!(field, PoField::PluralStr(_)) {
                        let text = String::from_utf8(bytes)
                            .map_err(|_| "PO string escapes do not form valid UTF-8".to_owned())?;
                        forms.push(text);
                    }
                }
                // Match `nara_content/src/loc/po.rs`: skip the ENTIRE plural message if any
                // plural translation form is empty.
                if forms.is_empty() || forms.iter().any(String::is_empty) {
                    return Ok(());
                }
                out.extend(forms);
            } else if let Some(bytes) = message.fields.get(&PoField::MsgStr) {
                if bytes.is_empty() {
                    return Ok(());
                }
                let text = String::from_utf8(bytes.clone())
                    .map_err(|_| "PO string escapes do not form valid UTF-8".to_owned())?;
                out.push(text);
            }
            Ok(())
        }
    }

    let parse_directive = |directive: &str| -> Option<PoField> {
        match directive {
            "msgctxt" => Some(PoField::Context),
            "msgid" => Some(PoField::MsgId),
            "msgid_plural" => Some(PoField::PluralId),
            "msgstr" => Some(PoField::MsgStr),
            _ => {
                let index = directive.strip_prefix("msgstr[")?.strip_suffix(']')?;
                if !index.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                Some(PoField::PluralStr(index.parse().ok()?))
            }
        }
    };

    let mut out = Vec::new();
    let mut pending = PoMessage::default();

    for (line_idx, raw_line) in source.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || (line.starts_with('#') && pending.has_translation()) {
            pending.flush(&mut out)?;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#~") {
            pending.flush(&mut out)?;
        } else if let Some(flags) = line.strip_prefix("#,") {
            pending.fuzzy |= flags.split(',').any(|flag| flag.trim() == "fuzzy");
        } else if line.starts_with('"') {
            let Some(field) = pending.active else {
                return Err(format!(
                    "line {line_no}: quoted continuation without directive"
                ));
            };
            let buf = pending.fields.entry(field).or_default();
            append_po_quoted(buf, line, line_no)?;
        } else if !line.starts_with('#') {
            let Some((directive, rest)) = line.split_once(char::is_whitespace) else {
                return Err(format!(
                    "line {line_no}: expected PO directive and quoted text"
                ));
            };
            let Some(field) = parse_directive(directive) else {
                return Err(format!(
                    "line {line_no}: unknown PO directive '{directive}'"
                ));
            };
            if matches!(field, PoField::Context | PoField::MsgId) && pending.has_translation() {
                pending.flush(&mut out)?;
            }
            let buf = pending.fields.entry(field).or_default();
            append_po_quoted(buf, rest.trim_start(), line_no)?;
            pending.active = Some(field);
        }
    }
    pending.flush(&mut out)?;
    Ok(out)
}

/// Byte-escape decoder matching `nara_content/src/loc/po.rs` (supports octal `\0..=\7`,
/// checked-overflow hex `\x`, C escapes, NUL rejection, and unknown-escape rejection).
fn append_po_quoted(output: &mut Vec<u8>, text: &str, line_no: usize) -> Result<(), String> {
    let body = text
        .strip_prefix('"')
        .ok_or_else(|| format!("line {line_no}: expected a quoted string"))?;
    let mut input = body.bytes().peekable();
    while let Some(byte) = input.next() {
        let decoded = match byte {
            b'"' if input.all(|b| b.is_ascii_whitespace()) => return Ok(()),
            b'"' => {
                return Err(format!(
                    "line {line_no}: unexpected text after the quoted string"
                ));
            }
            b'\\' => match input
                .next()
                .ok_or_else(|| format!("line {line_no}: unterminated escape"))?
            {
                byte @ (b'"' | b'\'' | b'?' | b'\\') => byte,
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'v' => 11,
                b'x' => escaped_po_byte(&mut input, None, 16, usize::MAX, line_no)?,
                byte @ b'0'..=b'7' => {
                    escaped_po_byte(&mut input, Some(byte - b'0'), 8, 3, line_no)?
                }
                _ => return Err(format!("line {line_no}: unknown string escape")),
            },
            byte => byte,
        };
        if decoded == 0 {
            return Err(format!("line {line_no}: NUL in quoted string"));
        }
        output.push(decoded);
    }
    Err(format!("line {line_no}: unterminated quoted string"))
}

fn escaped_po_byte(
    input: &mut Peekable<impl Iterator<Item = u8>>,
    first: Option<u8>,
    radix: u32,
    max_digits: usize,
    line_no: usize,
) -> Result<u8, String> {
    let mut digits = usize::from(first.is_some());
    let mut value = first.unwrap_or(0);
    while digits < max_digits
        && let Some(digit) = input
            .peek()
            .and_then(|&byte| char::from(byte).to_digit(radix))
    {
        input.next();
        digits += 1;
        value = u32::from(value)
            .checked_mul(radix)
            .and_then(|v| v.checked_add(digit))
            .and_then(|v| u8::try_from(v).ok())
            .ok_or_else(|| format!("line {line_no}: byte escape overflows"))?;
    }
    if digits == 0 {
        return Err(format!("line {line_no}: expected digits in byte escape"));
    }
    Ok(value)
}

fn extract_ftl_strings(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let flush = |current: &mut String, out: &mut Vec<String>| {
        for segment in extract_ftl_pattern_segments(current) {
            let trimmed = segment.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
        current.clear();
    };

    for raw_line in source.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            flush(&mut current, &mut out);
            continue;
        }
        let is_indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
        if !is_indented {
            if let Some((_, value)) = raw_line.split_once('=') {
                flush(&mut current, &mut out);
                current.push_str(value.trim());
                current.push('\n');
            }
            continue;
        }
        if trimmed.starts_with('.')
            && let Some((_, value)) = trimmed.split_once('=')
        {
            flush(&mut current, &mut out);
            current.push_str(value.trim());
            current.push('\n');
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("*[")
            .or_else(|| trimmed.strip_prefix('['))
            && let Some(close) = rest.find(']')
        {
            let variant_body = rest[close + 1..].trim();
            if !variant_body.is_empty() {
                current.push_str(variant_body);
                current.push('\n');
            }
            continue;
        }
        if trimmed == "}" {
            continue;
        }
        current.push_str(trimmed);
        current.push('\n');
    }
    flush(&mut current, &mut out);
    out
}

/// Splits Fluent pattern text around `{ ... }` placeables rather than gluing left and right
/// segments into synthetic adjacent kerning/ligature pairs, while still extracting quoted
/// string literals inside placeables.
fn extract_ftl_pattern_segments(input: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut brace_depth = 0usize;

    let push_current = |current: &mut String, segments: &mut Vec<String>| {
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            segments.push(trimmed.to_owned());
        }
        current.clear();
    };

    while let Some(ch) = chars.next() {
        if brace_depth == 0 {
            match ch {
                '{' => {
                    push_current(&mut current, &mut segments);
                    brace_depth = 1;
                }
                '\n' => push_current(&mut current, &mut segments),
                other => current.push(other),
            }
            continue;
        }
        match ch {
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '"' => {
                let mut literal = String::new();
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => break,
                        '\\' => {
                            if let Some(esc) = chars.next() {
                                match esc {
                                    '\\' => literal.push('\\'),
                                    '"' => literal.push('"'),
                                    'u' => {
                                        let hex: String = chars.by_ref().take(4).collect();
                                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                                            && let Some(scalar) = char::from_u32(code)
                                        {
                                            literal.push(scalar);
                                        }
                                    }
                                    'U' => {
                                        let hex: String = chars.by_ref().take(6).collect();
                                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                                            && let Some(scalar) = char::from_u32(code)
                                        {
                                            literal.push(scalar);
                                        }
                                    }
                                    other => literal.push(other),
                                }
                            }
                        }
                        other => literal.push(other),
                    }
                }
                if !literal.trim().is_empty() {
                    segments.push(literal);
                }
            }
            '\n' => {
                brace_depth = 0;
            }
            _ => {}
        }
    }
    push_current(&mut current, &mut segments);
    segments
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font_subset::{FontSubsetSettings, cook_font_subsets};

    #[test]
    fn collects_all_supported_formats_including_mutate_text_and_deduplicates_deterministically() {
        let mut collector = FontCorpusCollector::new();
        collector
            .add_dialogue_ron(
                "chapters/ch1.dialogue.ron",
                r#"(
                    version: 1,
                    graph_id: "ch1_chibi",
                    entry_node: "m1",
                    nodes: [
                        (
                            id: "m1",
                            kind: Mutate(
                                mutations: [
                                    Set(key: "advisor_name", value: Text("荀彧")),
                                ],
                                next: "n1",
                            ),
                        ),
                        (
                            id: "n1",
                            kind: Line(
                                speaker_key: Some("advisor"),
                                text_key: "主公，毌丘俭与蒯越已至郯城！",
                                args: [
                                    ("name", BlackboardKey("advisor_name")),
                                ],
                                next: "n2",
                            ),
                        ),
                        (
                            id: "n2",
                            kind: Choice(
                                prompt_key: Some("建安十三年 · 赤壁"),
                                options: [
                                    (choice_id: "fire", text_key: "火烧连营", next: "end"),
                                    (choice_id: "hold", text_key: "固守下邳", next: "end"),
                                ],
                            ),
                        ),
                        (id: "end", kind: End),
                    ],
                )"#,
            )
            .unwrap()
            .add_dialogue_md(
                "chapters/ch1_notes.dialogue.md",
                "---\ntitle: ignored_yaml_key\n---\n<!-- single_comment_隐 -->\n<!--\nmultiline_comment_匿\n-->\n# 建安十三年 · 赤壁\n\n**荀彧**：若[[fire_chain|火烧连营]]成功，A_B 将陷入[[破防]]。\n\n```ron\nignored_code_block\n```\n- [查看战报](https://example.invalid/url)\n",
            )
            .unwrap()
            .add_po(
                "locales/zh_Hans.po",
                r#"
msgid ""
msgstr ""
"Content-Type: text/plain; charset=UTF-8\n"

#, fuzzy
msgid "skipped_fuzzy"
msgstr "模糊待审"

msgid "city.juancheng"
msgstr "鄄城粮仓"

msgid "unit.zerong"
msgstr "笮融部曲"

msgid "plural.incomplete"
msgid_plural "plurals.incomplete"
msgstr[0] "缺复数独字"
msgstr[1] ""
"#,
            )
            .unwrap()
            .add_ftl(
                "locales/zh_Hans.ftl",
                r#"
# Fluent comment should not leak
ui-turn-counter = 第 { $turn ->
   *[other] 回合数：战报
    }
ui-tactic-cut-supply = 断粮奇袭
    .tooltip = 切断敌军补给线
ui-split-placeable = A{ $name }V
"#,
            )
            .unwrap()
            .add_raw_lexicon("lexicons/three_kingdoms_rare.lexicon", "彧毌蒯笮郯邳鄄0123456789")
            .unwrap();

        let report_a = collector.build();
        let report_b = collector.build();
        assert_eq!(report_a, report_b);
        assert_eq!(report_a.corpus_digest, report_b.corpus_digest);

        // Mutate node Text("荀彧") must be extracted even when only referenced by BlackboardKey!
        assert!(report_a.runs.iter().any(|r| r == "荀彧"));
        for rare in ['彧', '毌', '蒯', '笮', '郯', '邳', '鄄'] {
            assert!(
                report_a.codepoints.contains(&(rare as u32)),
                "missing rare char {rare}"
            );
        }
        assert!(report_a.scalars.windows(2).all(|w| w[0] < w[1]));

        // Fuzzy PO, incomplete PO plural, HTML comments, YAML frontmatter, fenced code, and URL must not leak.
        assert!(!report_a.scalars.contains(&'模'));
        assert!(!report_a.scalars.contains(&'缺'));
        assert!(!report_a.scalars.contains(&'隐'));
        assert!(!report_a.scalars.contains(&'匿'));
        assert!(!report_a.runs.iter().any(|r| r.contains("ignored_yaml_key")));
        assert!(
            !report_a
                .runs
                .iter()
                .any(|r| r.contains("ignored_code_block"))
        );
        assert!(!report_a.runs.iter().any(|r| r.contains("example.invalid")));
        // Intra-word underscore `A_B` is preserved in Markdown!
        assert!(report_a.runs.iter().any(|r| r.contains("A_B")));
        // Fluent `A{ $name }V` must NOT be glued into synthetic run `"AV"`.
        assert!(!report_a.runs.iter().any(|r| r == "AV"));
    }

    #[test]
    fn po_byte_escapes_decode_octal_and_hex_utf8_and_reject_overflow() {
        let mut collector = FontCorpusCollector::new();
        collector
            .add_po(
                "escapes.po",
                r#"
msgid "accent"
msgstr "\xC3\251"

msgid "zhong"
msgstr "\344\270\255"

msgid "multiline"
msgstr "\344"
"\270\255国"
"#,
            )
            .unwrap();
        let report = collector.build();
        assert!(report.codepoints.contains(&('é' as u32)));
        assert!(report.codepoints.contains(&('中' as u32)));
        assert!(report.codepoints.contains(&('国' as u32)));

        // Hex overflow and unknown escape must error cleanly.
        assert!(
            FontCorpusCollector::new()
                .add_po("overflow.po", "msgid \"a\"\nmsgstr \"\\x100\"\n")
                .is_err()
        );
        assert!(
            FontCorpusCollector::new()
                .add_po("bad_esc.po", "msgid \"a\"\nmsgstr \"\\q\"\n")
                .is_err()
        );
    }

    #[test]
    fn ron_formal_errors_stay_strict_and_inline_ron_handles_multibyte_char_and_byte_escapes() {
        // Broken formal dialogue graph must fail rather than silently falling back.
        let mut formal = FontCorpusCollector::new();
        assert!(
            formal
                .add_dialogue_ron("broken.dialogue.ron", "(version: 99, graph_id: \"bad\")")
                .is_err()
        );

        // Multi-byte char escape `'\\中'` must return Parse error, NEVER panic on UTF-8 boundary!
        let mut bad_char = FontCorpusCollector::new();
        assert!(matches!(
            bad_char.add_inline_ron("bad_char.ron", r#"(bad: '\中')"#),
            Err(FontCorpusError::Parse { .. })
        ));

        // Valid inline RON with byte escapes `\xE4\xB8\xAD`, unicode escape, and raw string.
        let mut inline = FontCorpusCollector::new();
        inline
            .add_inline_ron(
                "custom.ron",
                r##"
                // comment "ignored"
                /* nested /* "also_ignored" */ */
                (
                    speaker: "张辽",
                    oct: "\xE4\xB8\xAD",
                    line: "威震逍遥津\u{3002}",
                    raw_note: r#"【鄄城】"#,
                )
                "##,
            )
            .unwrap();
        let report = inline.build();
        for ch in [
            '张', '辽', '中', '威', '震', '逍', '遥', '津', '。', '鄄', '城',
        ] {
            assert!(report.codepoints.contains(&(ch as u32)), "missing {ch}");
        }
        assert!(!report.runs.iter().any(|r| r.contains("ignored")));
    }

    #[test]
    fn markdown_unclosed_frontmatter_rule_does_not_swallow_body() {
        let mut collector = FontCorpusCollector::new();
        collector
            .add_dialogue_md("unclosed.dialogue.md", "---\n正文仍在\n")
            .unwrap();
        let report = collector.build();
        for ch in ['正', '文', '仍', '在'] {
            assert!(report.codepoints.contains(&(ch as u32)));
        }
    }

    #[test]
    fn bounded_file_read_rejects_oversized_file_before_full_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.lexicon");
        fs::write(&path, "a".repeat(256)).unwrap();
        let mut collector = FontCorpusCollector::new().with_max_source_bytes(64);
        assert!(matches!(
            collector.add_file(&path),
            Err(FontCorpusError::SourceTooLarge { limit: 64, .. })
        ));
    }

    #[test]
    fn coverage_diagnostic_reports_exact_missing_rare_codepoints_and_feeds_subset_parity() {
        let latin = FontFace::from_bytes(
            std::fs::read("../nara_ui/assets/FiraSans-Regular.ttf").unwrap(),
            0,
        )
        .unwrap();
        let cjk = FontFace::from_bytes(
            std::fs::read("tests/fixtures/NotoSansSC-Callsign.otf").unwrap(),
            0,
        )
        .unwrap();

        let mut rare_collector = FontCorpusCollector::new();
        rare_collector
            .add_raw_lexicon("rare", "ABC 航 彧毌蒯笮郯邳鄄")
            .unwrap();
        let rare_report = rare_collector.build();

        let diag = rare_report
            .audit_coverage(&[latin.clone(), cjk.clone()])
            .unwrap();
        assert!(!diag.is_complete());
        let expected_missing = ['彧', '毌', '笮', '蒯', '邳', '郯', '鄄'];
        assert_eq!(diag.missing_chars(), expected_missing);
        assert_eq!(
            diag.missing_codepoints(),
            expected_missing
                .iter()
                .map(|&ch| ch as u32)
                .collect::<Vec<_>>()
        );
        let summary = diag.format_summary();
        assert!(summary.contains("U+5F67"), "{summary}");
        assert!(summary.contains("U+9104"), "{summary}");

        let mut covered_collector = FontCorpusCollector::new();
        covered_collector
            .add_raw_lexicon("callsigns", "NARA-01 航")
            .unwrap();
        let covered_report = covered_collector.build();
        let covered_diag = covered_report
            .audit_coverage(&[latin.clone(), cjk.clone()])
            .unwrap();
        assert!(
            covered_diag.is_complete(),
            "{}",
            covered_diag.format_summary()
        );

        let runs = covered_report.to_font_runs(
            &FontCorpusRunOptions::default()
                .with_language("zh-Hans")
                .with_script(*b"Hans"),
        );
        let mut settings = FontSubsetSettings::default();
        settings.limits.max_unrendered_clusters = 0;
        let cooked = cook_font_subsets(&[latin, cjk], &runs, settings).unwrap();
        assert_eq!(cooked.artifacts.len(), 2);
        assert_eq!(cooked.runs.len(), runs.len());
    }

    #[test]
    fn scan_directory_walks_deterministically_and_ignores_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("locales");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("b.ftl"), "greeting = 建安十三年\n").unwrap();
        fs::write(sub.join("a.po"), "msgid \"k\"\nmsgstr \"赤壁\"\n").unwrap();
        fs::write(sub.join("ignore.png"), b"\x89PNG\r\n").unwrap();

        let mut collector = FontCorpusCollector::new();
        let ingested = collector.scan_directory(dir.path()).unwrap();
        assert_eq!(ingested, 2);
        let report = collector.build();
        assert_eq!(report.sources.len(), 2);
        assert!(report.sources[0].label.ends_with("a.po"));
        assert!(report.sources[1].label.ends_with("b.ftl"));
        for ch in ['建', '安', '十', '三', '年', '赤', '壁'] {
            assert!(report.codepoints.contains(&(ch as u32)));
        }
    }
}
