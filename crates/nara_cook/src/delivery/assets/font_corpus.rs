//! Deterministic localization, dialogue, and rare-character corpus collection for ADR-021
//! offline font subsetting (`skera` + `harfrust` parity gate).
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
};

use nara_asset_formats::font::FontFace;
use nara_core::fs::{SafeDir, SafeDirEntry};

use crate::{
    DeliveryImporters,
    font_subset::{FontFeatureSetting, FontRunDirection, FontRunSpec},
};

/// Default per-source size cap (32 MiB) enforced before allocating full file contents.
pub const DEFAULT_MAX_CORPUS_SOURCE_BYTES: usize = 32 * 1024 * 1024;

/// Default maximum subdirectory nesting depth allowed during [`FontCorpusCollector::scan_directory`].
pub const DEFAULT_MAX_SCAN_DEPTH: usize = 64;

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
    #[error("corpus directory scan depth at '{path}' exceeds limit of {limit}")]
    DepthLimitExceeded { path: PathBuf, limit: usize },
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
    max_scan_depth: usize,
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
            max_scan_depth: DEFAULT_MAX_SCAN_DEPTH,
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

    /// Overrides the maximum subdirectory depth traversed by [`Self::scan_directory`].
    #[must_use]
    pub fn with_max_scan_depth(mut self, limit: usize) -> Self {
        self.max_scan_depth = limit;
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

    /// Ingests a canonical Nara `.dialogue.md` Markdown dialogue script through
    /// [`nara_narrative::compile_dialogue_markdown`].
    pub fn add_dialogue_md(
        &mut self,
        label: impl Into<String>,
        source: &str,
    ) -> Result<&mut Self, FontCorpusError> {
        let label = label.into();
        self.check_limit(&label, source.len())?;
        let source = strip_bom(source);
        let runs = extract_dialogue_markdown(source).map_err(|message| FontCorpusError::Parse {
            label: label.clone(),
            kind: FontCorpusSourceKind::DialogueMarkdown,
            message,
        })?;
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

    /// Reads and ingests one regular corpus file with bounded reads (`open_regular` + `read_bounded`),
    /// rejecting symlinks/reparse points and files exceeding `max_source_bytes` before allocation.
    pub fn add_file_with_kind(
        &mut self,
        path: impl AsRef<Path>,
        kind: FontCorpusSourceKind,
    ) -> Result<&mut Self, FontCorpusError> {
        let path = path.as_ref();
        let is_link = nara_core::fs::is_link_at(path).map_err(|source| FontCorpusError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if is_link {
            return Err(FontCorpusError::LinkRejected {
                path: path.to_path_buf(),
            });
        }
        let label = normalize_label(path);
        let mut file = nara_core::vfs::open_regular(path).map_err(|source| {
            if nara_core::fs::is_link_at(path).unwrap_or(false) {
                FontCorpusError::LinkRejected {
                    path: path.to_path_buf(),
                }
            } else {
                FontCorpusError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
        self.ingest_open_file(path, &label, kind, &mut file)?;
        Ok(self)
    }

    /// Deterministically walks `root` iteratively through confined [`SafeDir`] handles in sorted
    /// entry order and ingests every recognized corpus file.
    ///
    /// Rejects symlinks and Windows junctions/reparse points at `root` and anywhere encountered
    /// during traversal, skips `.git`, `.nara`, `node_modules` (ASCII case-insensitively) and
    /// top-level `target` directories, and enforces [`Self::with_max_scan_depth`]. Returns the
    /// number of ingested files.
    pub fn scan_directory(&mut self, root: impl AsRef<Path>) -> Result<usize, FontCorpusError> {
        let root = root.as_ref();
        let root_dir = SafeDir::open_root(root).map_err(|error| map_safe_dir_error(root, error))?;
        let mut stack = vec![ScanFrame::new(root.to_path_buf(), root_dir, 0)?];
        let mut ingested = 0usize;

        while let Some(frame) = stack.last_mut() {
            let Some(entry) = frame.entries.next() else {
                stack.pop();
                continue;
            };
            let child_path = frame.path.join(&entry.name);
            if entry.is_link {
                return Err(FontCorpusError::LinkRejected { path: child_path });
            }
            if entry.is_dir {
                if entry
                    .name
                    .to_str()
                    .is_some_and(|name| should_skip_scan_dir(name, frame.depth))
                {
                    continue;
                }
                let next_depth = frame
                    .depth
                    .checked_add(1)
                    .filter(|&depth| depth <= self.max_scan_depth)
                    .ok_or_else(|| FontCorpusError::DepthLimitExceeded {
                        path: child_path.clone(),
                        limit: self.max_scan_depth,
                    })?;
                let name = entry.name.to_str().ok_or_else(|| FontCorpusError::Io {
                    path: child_path.clone(),
                    source: io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 directory name"),
                })?;
                let child_dir = frame
                    .dir
                    .open_dir(name)
                    .map_err(|error| map_safe_dir_error(&child_path, error))?;
                stack.push(ScanFrame::new(child_path, child_dir, next_depth)?);
                continue;
            }
            let Some(name) = entry.name.to_str() else {
                continue;
            };
            let Some(kind) = FontCorpusSourceKind::from_path(&child_path) else {
                continue;
            };
            let mut file = frame
                .dir
                .open_file(name)
                .map_err(|error| map_safe_dir_error(&child_path, error))?;
            let label = normalize_label(&child_path);
            self.ingest_open_file(&child_path, &label, kind, &mut file)?;
            ingested += 1;
        }
        Ok(ingested)
    }

    fn ingest_open_file(
        &mut self,
        path: &Path,
        label: &str,
        kind: FontCorpusSourceKind,
        file: &mut fs::File,
    ) -> Result<(), FontCorpusError> {
        let file_len = file.metadata().ok().map(|meta| meta.len());
        let bytes =
            nara_core::vfs::read_bounded(file, self.max_source_bytes).map_err(|source| {
                if source.kind() == io::ErrorKind::FileTooLarge {
                    let reported = file_len
                        .and_then(|len| usize::try_from(len).ok())
                        .unwrap_or(usize::MAX)
                        .max(self.max_source_bytes.saturating_add(1));
                    FontCorpusError::SourceTooLarge {
                        label: label.to_owned(),
                        bytes: reported,
                        limit: self.max_source_bytes,
                    }
                } else {
                    FontCorpusError::Io {
                        path: path.to_path_buf(),
                        source,
                    }
                }
            })?;
        let text = std::str::from_utf8(&bytes).map_err(|source| FontCorpusError::InvalidUtf8 {
            path: path.to_path_buf(),
            source,
        })?;
        self.add_source(label, kind, text)?;
        Ok(())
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

fn should_skip_scan_dir(name: &str, depth: usize) -> bool {
    name.eq_ignore_ascii_case(".git")
        || name.eq_ignore_ascii_case(".nara")
        || name.eq_ignore_ascii_case("node_modules")
        || (depth == 0 && name.eq_ignore_ascii_case("target"))
}

struct ScanFrame {
    path: PathBuf,
    dir: SafeDir,
    entries: std::vec::IntoIter<SafeDirEntry>,
    depth: usize,
}

impl ScanFrame {
    fn new(path: PathBuf, mut dir: SafeDir, depth: usize) -> Result<Self, FontCorpusError> {
        let mut entries = dir
            .read_dir()
            .map_err(|error| map_safe_dir_error(&path, error))?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            path,
            dir,
            entries: entries.into_iter(),
            depth,
        })
    }
}

fn map_safe_dir_error(path: &Path, error: io::Error) -> FontCorpusError {
    if error
        .get_ref()
        .is_some_and(|inner| inner.is::<nara_core::fs::LinkedEntry>())
    {
        FontCorpusError::LinkRejected {
            path: path.to_path_buf(),
        }
    } else {
        FontCorpusError::Io {
            path: path.to_path_buf(),
            source: error,
        }
    }
}

fn extract_formal_dialogue_ron(source: &str) -> Result<Vec<String>, String> {
    let parsed =
        nara_narrative::DialogueGraphSource::from_ron(source).map_err(|error| error.to_string())?;
    let mut runs = Vec::new();
    collect_dialogue_graph_runs(parsed.asset().nodes(), true, &mut runs);
    Ok(runs)
}

fn collect_dialogue_graph_runs(
    nodes: &[nara_narrative::DialogueNode],
    include_text_keys: bool,
    runs: &mut Vec<String>,
) {
    for node in nodes {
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
                if include_text_keys {
                    runs.push(text_key.clone());
                }
                collect_narrative_arg_strings(args, runs);
            }
            nara_narrative::DialogueNodeKind::Choice {
                prompt_key,
                prompt_args,
                options,
                ..
            } => {
                if include_text_keys && let Some(prompt) = prompt_key {
                    runs.push(prompt.clone());
                }
                collect_narrative_arg_strings(prompt_args, runs);
                for option in options {
                    if include_text_keys {
                        runs.push(option.text_key.clone());
                    }
                    collect_narrative_arg_strings(&option.args, runs);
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

fn extract_dialogue_markdown(source: &str) -> Result<Vec<String>, String> {
    let script =
        nara_narrative::compile_dialogue_markdown(source).map_err(|error| error.to_string())?;
    let mut runs = Vec::new();
    for text in script.texts.values() {
        for line in text.lines() {
            let cleaned = strip_markdown_inline(line);
            if !cleaned.is_empty() {
                runs.push(cleaned);
            }
        }
    }
    collect_dialogue_graph_runs(script.asset.nodes(), false, &mut runs);
    Ok(runs)
}

#[derive(Clone, Copy)]
struct CodeSpan {
    open_start: usize,
    tick_len: usize,
    close_start: usize,
}

impl CodeSpan {
    fn end(self) -> usize {
        self.close_start + self.tick_len
    }
}

/// Computes all matched Markdown inline code spans in a single O(N) pass while respecting
/// backslash escapes outside code spans.
fn collect_code_spans(input: &str) -> Vec<CodeSpan> {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'`') {
        return Vec::new();
    }
    let mut runs_by_len: HashMap<usize, VecDeque<usize>> = HashMap::new();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            let start = pos;
            while pos < bytes.len() && bytes[pos] == b'`' {
                pos += 1;
            }
            runs_by_len.entry(pos - start).or_default().push_back(start);
        } else {
            pos += 1;
        }
    }

    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_len = i - start;
            if let Some(queue) = runs_by_len.get_mut(&tick_len) {
                while queue.front().is_some_and(|&p| p < i) {
                    queue.pop_front();
                }
                if let Some(close_start) = queue.pop_front() {
                    spans.push(CodeSpan {
                        open_start: start,
                        tick_len,
                        close_start,
                    });
                    i = close_start + tick_len;
                }
            }
            continue;
        }
        i += 1;
    }
    spans
}

/// Monotonically advancing delimiter lookahead cursor with permanent exhaustion tracking.
/// Each scanner visits every byte of `input` at most once across the entire parse -> strict O(N).
#[derive(Default)]
struct MonotonicScanner {
    scan_idx: usize,
    code_span_idx: usize,
    found: Option<usize>,
    exhausted: bool,
}

impl MonotonicScanner {
    fn next_at_or_after(
        &mut self,
        input: &str,
        code_spans: &[CodeSpan],
        min_pos: usize,
        mut matches: impl FnMut(&str, &[u8], usize) -> bool,
    ) -> Option<usize> {
        if self.found.is_some_and(|pos| pos >= min_pos) {
            return self.found;
        }
        if self.exhausted {
            return None;
        }
        self.found = None;
        let bytes = input.as_bytes();
        while self.scan_idx < bytes.len() {
            while self.code_span_idx < code_spans.len()
                && code_spans[self.code_span_idx].end() <= self.scan_idx
            {
                self.code_span_idx += 1;
            }
            if let Some(&span) = code_spans.get(self.code_span_idx)
                && self.scan_idx >= span.open_start
                && self.scan_idx < span.end()
            {
                self.scan_idx = span.end();
                self.code_span_idx += 1;
                continue;
            }
            if bytes[self.scan_idx] == b'\\'
                && bytes
                    .get(self.scan_idx + 1)
                    .is_some_and(u8::is_ascii_punctuation)
            {
                self.scan_idx += 2;
                continue;
            }
            let pos = self.scan_idx;
            self.scan_idx += 1;
            if pos >= min_pos && matches(input, bytes, pos) {
                self.found = Some(pos);
                return Some(pos);
            }
        }
        self.exhausted = true;
        None
    }
}

#[derive(Default)]
struct InlineScanners {
    wiki_close: MonotonicScanner,
    bracket: MonotonicScanner,
    open_bracket: MonotonicScanner,
    close_bracket: MonotonicScanner,
    close_paren: MonotonicScanner,
    dest_invalid: MonotonicScanner,
    angle_dest_invalid: MonotonicScanner,
    bold_star: MonotonicScanner,
    em_star: MonotonicScanner,
    bold_under: MonotonicScanner,
    em_under: MonotonicScanner,
    strike: MonotonicScanner,
}

fn is_invalid_bare_dest_char(input: &str, bytes: &[u8], pos: usize) -> bool {
    let byte = bytes[pos];
    byte == b'('
        || byte <= 0x20
        || byte == 0x7f
        || (byte >= 0x80
            && input.is_char_boundary(pos)
            && input[pos..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_whitespace() || ch.is_control()))
}

fn prev_char(input: &str, byte_idx: usize) -> Option<char> {
    input[..byte_idx].chars().next_back()
}

fn next_char(input: &str, byte_idx: usize) -> Option<char> {
    input[byte_idx..].chars().next()
}

fn is_exact_double(bytes: &[u8], pos: usize, ch: u8) -> bool {
    let prev = pos.checked_sub(1).and_then(|idx| bytes.get(idx).copied());
    let prev2 = pos.checked_sub(2).and_then(|idx| bytes.get(idx).copied());
    let next = bytes.get(pos + 1).copied();
    let next2 = bytes.get(pos + 2).copied();
    (prev != Some(ch) && next == Some(ch) && next2 != Some(ch))
        || (prev2 != Some(ch) && prev == Some(ch) && next != Some(ch))
}

fn trim_code_span_padding(inner: &str) -> &str {
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && !inner.bytes().all(|b| b == b' ')
    {
        &inner[1..inner.len() - 1]
    } else {
        inner
    }
}

/// Strips Markdown inline markup (escapes, code spans, wiki/glossary links, standard links,
/// emphasis, strikethrough) in strict O(N) time using monotonic delimiter-exhaustion tracking.
fn strip_markdown_inline(input: &str) -> String {
    strip_markdown_inline_depth(input, 0)
}

fn strip_markdown_inline_depth(input: &str, depth: usize) -> String {
    const MAX_INLINE_DEPTH: usize = 2;
    let code_spans = collect_code_spans(input);
    let mut scanners = InlineScanners::default();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut code_span_idx = 0usize;
    let mut in_bold_star = false;
    let mut in_em_star = false;
    let mut in_bold_under = false;
    let mut in_em_under = false;
    let mut in_strike = false;

    while i < bytes.len() {
        while code_span_idx < code_spans.len() && code_spans[code_span_idx].end() <= i {
            code_span_idx += 1;
        }
        // Matched inline code span: emit inner text verbatim without interpreting markup.
        if let Some(&span) = code_spans.get(code_span_idx)
            && i == span.open_start
        {
            let inner =
                trim_code_span_padding(&input[span.open_start + span.tick_len..span.close_start]);
            out.push_str(inner);
            i = span.end();
            code_span_idx += 1;
            continue;
        }

        // Backslash escape for ASCII punctuation: unescape literal character.
        if bytes[i] == b'\\'
            && let Some(&escaped) = bytes.get(i + 1)
            && escaped.is_ascii_punctuation()
        {
            out.push(escaped as char);
            i += 2;
            continue;
        }

        // Wiki / glossary link: `[[id|display]]` or `[[term]]` -> keep visible display text.
        if depth < MAX_INLINE_DEPTH
            && bytes.get(i..i + 2) == Some(b"[[")
            && bytes.get(i + 2) != Some(&b'[')
            && let Some(close) =
                scanners
                    .wiki_close
                    .next_at_or_after(input, &code_spans, i + 2, |_, b, p| {
                        b.get(p..p + 2) == Some(b"]]")
                    })
            && scanners
                .bracket
                .next_at_or_after(input, &code_spans, i + 2, |_, b, p| {
                    matches!(b[p], b'[' | b']')
                })
                == Some(close)
        {
            let inner = &input[i + 2..close];
            let visible = match inner.split_once('|') {
                Some((_, label)) => (!label.trim().is_empty()).then_some(label.trim()),
                None => (!inner.trim().is_empty()).then_some(inner.trim()),
            };
            if let Some(visible) = visible {
                let cleaned = strip_markdown_inline_depth(visible, depth + 1);
                out.push_str(&cleaned);
                i = close + 2;
                continue;
            }
        }

        // Standard Markdown link `[label](url)` -> keep visible stripped label only when the
        // candidate destination is a valid CommonMark link destination (never drop prose).
        if depth < MAX_INLINE_DEPTH
            && bytes[i] == b'['
            && let Some(cb) =
                scanners
                    .close_bracket
                    .next_at_or_after(input, &code_spans, i + 1, |_, b, p| b[p] == b']')
            && bytes.get(cb + 1) == Some(&b'(')
            && scanners
                .open_bracket
                .next_at_or_after(input, &code_spans, i + 1, |_, b, p| b[p] == b'[')
                .is_none_or(|ob| ob > cb)
            && let Some(cp) =
                scanners
                    .close_paren
                    .next_at_or_after(input, &code_spans, cb + 2, |_, b, p| b[p] == b')')
        {
            let dest_start = cb + 2;
            let is_valid_dest = if dest_start < cp && bytes[dest_start] == b'<' {
                cp >= dest_start + 2
                    && bytes[cp - 1] == b'>'
                    && scanners.angle_dest_invalid.next_at_or_after(
                        input,
                        &[],
                        dest_start + 1,
                        |_, b, p| matches!(b[p], b'<' | b'>' | b'\r' | b'\n'),
                    ) == Some(cp - 1)
            } else {
                scanners
                    .dest_invalid
                    .next_at_or_after(input, &[], dest_start, is_invalid_bare_dest_char)
                    .is_none_or(|pos| pos >= cp)
            };
            if is_valid_dest {
                let label = strip_markdown_inline_depth(&input[i + 1..cb], depth + 1);
                out.push_str(&label);
                i = cp + 1;
                continue;
            }
        }

        // Strikethrough `~~...~~`
        if bytes.get(i..i + 2) == Some(b"~~") {
            if in_strike && prev_char(input, i).is_some_and(|c| !c.is_whitespace()) {
                in_strike = false;
                i += 2;
                continue;
            }
            if !in_strike
                && next_char(input, i + 2).is_some_and(|c| !c.is_whitespace())
                && scanners
                    .strike
                    .next_at_or_after(input, &code_spans, i + 2, |s, b, p| {
                        b.get(p..p + 2) == Some(b"~~")
                            && prev_char(s, p).is_some_and(|c| !c.is_whitespace())
                    })
                    .is_some()
            {
                in_strike = true;
                i += 2;
                continue;
            }
        }

        // Strong emphasis `**...**`
        if bytes.get(i..i + 2) == Some(b"**") {
            if in_bold_star && prev_char(input, i).is_some_and(|c| !c.is_whitespace()) {
                in_bold_star = false;
                i += 2;
                continue;
            }
            if !in_bold_star
                && next_char(input, i + 2).is_some_and(|c| !c.is_whitespace())
                && scanners
                    .bold_star
                    .next_at_or_after(input, &code_spans, i + 2, |s, b, p| {
                        b.get(p..p + 2) == Some(b"**")
                            && prev_char(s, p).is_some_and(|c| !c.is_whitespace())
                    })
                    .is_some()
            {
                in_bold_star = true;
                i += 2;
                continue;
            }
        }

        // Emphasis `*...*`
        if bytes[i] == b'*' {
            if in_em_star && prev_char(input, i).is_some_and(|c| !c.is_whitespace()) {
                in_em_star = false;
                i += 1;
                continue;
            }
            if !in_em_star
                && next_char(input, i + 1).is_some_and(|c| !c.is_whitespace())
                && scanners
                    .em_star
                    .next_at_or_after(input, &code_spans, i + 1, |s, b, p| {
                        b[p] == b'*'
                            && !is_exact_double(b, p, b'*')
                            && prev_char(s, p).is_some_and(|c| !c.is_whitespace())
                    })
                    .is_some()
            {
                in_em_star = true;
                i += 1;
                continue;
            }
        }

        // Strong emphasis `__...__` (boundary-only so intra-word `A__B` is preserved)
        if bytes.get(i..i + 2) == Some(b"__") {
            if in_bold_under
                && prev_char(input, i).is_some_and(|c| !c.is_whitespace())
                && !next_char(input, i + 2).is_some_and(char::is_alphanumeric)
            {
                in_bold_under = false;
                i += 2;
                continue;
            }
            if !in_bold_under
                && !prev_char(input, i).is_some_and(char::is_alphanumeric)
                && next_char(input, i + 2).is_some_and(|c| !c.is_whitespace())
                && scanners
                    .bold_under
                    .next_at_or_after(input, &code_spans, i + 2, |s, b, p| {
                        b.get(p..p + 2) == Some(b"__")
                            && prev_char(s, p).is_some_and(|c| !c.is_whitespace())
                            && !next_char(s, p + 2).is_some_and(char::is_alphanumeric)
                    })
                    .is_some()
            {
                in_bold_under = true;
                i += 2;
                continue;
            }
        }

        // Emphasis `_..._` (boundary-only so intra-word `A_B` is preserved)
        if bytes[i] == b'_' {
            if in_em_under
                && prev_char(input, i).is_some_and(|c| !c.is_whitespace())
                && !next_char(input, i + 1).is_some_and(char::is_alphanumeric)
            {
                in_em_under = false;
                i += 1;
                continue;
            }
            if !in_em_under
                && !prev_char(input, i).is_some_and(char::is_alphanumeric)
                && next_char(input, i + 1).is_some_and(|c| !c.is_whitespace())
                && scanners
                    .em_under
                    .next_at_or_after(input, &code_spans, i + 1, |s, b, p| {
                        b[p] == b'_'
                            && !is_exact_double(b, p, b'_')
                            && prev_char(s, p).is_some_and(|c| !c.is_whitespace())
                            && !next_char(s, p + 1).is_some_and(char::is_alphanumeric)
                    })
                    .is_some()
            {
                in_em_under = true;
                i += 1;
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }
    out.trim().to_owned()
}

fn extract_po_strings(source: &str) -> Result<Vec<String>, String> {
    let entries = nara_content::loc::parse_po_entries(source).map_err(|error| error.to_string())?;
    let mut out = Vec::new();
    for entry in entries {
        if entry.is_header() || entry.fuzzy {
            continue;
        }
        match entry.translation {
            nara_content::loc::PoTranslation::Singular(text) => {
                if !text.is_empty() {
                    out.push(text);
                }
            }
            nara_content::loc::PoTranslation::Plural { forms, .. } => {
                // Skip the entire plural message if any plural translation form is empty,
                // matching `nara_content::loc::parse_po_localization`.
                if forms.is_empty() || forms.values().any(String::is_empty) {
                    continue;
                }
                out.extend(forms.into_values());
            }
        }
    }
    Ok(out)
}

const MAX_FTL_NESTING_DEPTH: usize = 64;

fn extract_ftl_strings(source: &str) -> Vec<String> {
    let mut scanner = FtlScanner::new(source);
    scanner.scan_resource();
    scanner.out
}

/// Balanced brace and variant-list scanner for Project Fluent `.ftl` resources.
///
/// Extracts visible pattern segments and standalone string literal placeables (such as `{"{"}`)
/// while preserving inline and multiline select variants (`{ $count -> [one] ... *[other] ... }`)
/// and excluding `$var` identifiers, `->`, `}`, variant keys, and function option literals.
struct FtlScanner<'a> {
    src: &'a str,
    pos: usize,
    out: Vec<String>,
}

impl<'a> FtlScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            out: Vec::new(),
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn bytes(&self) -> &'a [u8] {
        self.src.as_bytes()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes().get(self.pos).copied()
    }

    fn skip_horizontal_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_and_newlines(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn skip_to_next_line(&mut self) {
        if let Some(nl) = self.rest().find('\n') {
            self.pos += nl + 1;
        } else {
            self.pos = self.src.len();
        }
    }

    fn push_segment(&mut self, text: &str) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.out.push(trimmed.to_owned());
        }
    }

    fn scan_resource(&mut self) {
        while self.pos < self.src.len() {
            let line_start = self.pos;
            self.skip_horizontal_ws();
            let indented = self.pos > line_start;
            match self.peek() {
                None => break,
                Some(b'\r' | b'\n') => {
                    self.pos += 1;
                }
                Some(b'#') if !indented => {
                    self.skip_to_next_line();
                }
                Some(b'.') if indented => {
                    if let Some(eq_offset) = self.find_attr_equals_on_line() {
                        self.pos += eq_offset + 1;
                        self.skip_horizontal_ws();
                        self.parse_pattern(false, false, 0);
                    } else {
                        self.skip_to_next_line();
                    }
                }
                Some(_) if !indented => {
                    if let Some(eq_offset) = self.find_entry_equals_on_line() {
                        self.pos += eq_offset + 1;
                        self.skip_horizontal_ws();
                        self.parse_pattern(false, false, 0);
                    } else {
                        self.skip_to_next_line();
                    }
                }
                Some(_) => {
                    self.skip_to_next_line();
                }
            }
        }
    }

    fn find_entry_equals_on_line(&self) -> Option<usize> {
        let line = self.rest().split('\n').next()?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        let id_rest = line.strip_prefix('-').unwrap_or(line);
        let id_len = ftl_ident_len(id_rest);
        if id_len == 0 {
            return None;
        }
        let prefix_len = line.len() - id_rest.len() + id_len;
        let after_id = &line[prefix_len..];
        let trimmed = after_id.trim_start_matches([' ', '\t']);
        trimmed
            .starts_with('=')
            .then_some(line.len() - trimmed.len())
    }

    fn find_attr_equals_on_line(&self) -> Option<usize> {
        let line = self.rest().split('\n').next()?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        let after_dot = line.strip_prefix('.')?;
        let id_len = ftl_ident_len(after_dot);
        if id_len == 0 {
            return None;
        }
        let after_id = &after_dot[id_len..];
        let trimmed = after_id.trim_start_matches([' ', '\t']);
        trimmed
            .starts_with('=')
            .then_some(line.len() - trimmed.len())
    }

    /// Parses a Fluent pattern either at message/attribute level or inside a select variant.
    fn parse_pattern(&mut self, in_variant: bool, inline_select: bool, depth: usize) {
        let mut current = String::new();
        let mut prev_was_ws_or_start = true;

        while self.pos < self.src.len() {
            match self.peek().expect("pos < len") {
                b'\r' => {
                    self.pos += 1;
                }
                b'\n' => {
                    self.push_segment(&current);
                    current.clear();
                    self.pos += 1;
                    // Look past any blank lines to decide whether the pattern continues.
                    let saved = self.pos;
                    let mut probe = self.pos;
                    while probe < self.src.len() {
                        let line_begin = probe;
                        while matches!(self.bytes().get(probe), Some(b' ' | b'\t')) {
                            probe += 1;
                        }
                        match self.bytes().get(probe) {
                            Some(b'\r') => {
                                probe += 1;
                                if self.bytes().get(probe) == Some(&b'\n') {
                                    probe += 1;
                                }
                                continue;
                            }
                            Some(b'\n') => {
                                probe += 1;
                                continue;
                            }
                            None => {
                                self.pos = saved;
                                return;
                            }
                            Some(&next) => {
                                let is_indented = probe > line_begin;
                                if in_variant {
                                    if next == b'}'
                                        || match_variant_header(&self.src[probe..]).is_some()
                                    {
                                        self.pos = probe;
                                        return;
                                    }
                                    if !is_indented {
                                        self.pos = line_begin;
                                        return;
                                    }
                                } else {
                                    if !is_indented {
                                        self.pos = line_begin;
                                        return;
                                    }
                                    if next == b'.' && self.is_attr_at(probe) {
                                        self.pos = line_begin;
                                        return;
                                    }
                                }
                                self.pos = probe;
                                prev_was_ws_or_start = true;
                                break;
                            }
                        }
                    }
                    if probe >= self.src.len() {
                        self.pos = saved;
                        return;
                    }
                }
                b'{' => {
                    self.push_segment(&current);
                    current.clear();
                    self.pos += 1;
                    self.parse_placeable(depth + 1);
                    prev_was_ws_or_start = true;
                }
                b'}' if in_variant => {
                    self.push_segment(&current);
                    return;
                }
                b'*' | b'['
                    if in_variant
                        && inline_select
                        && prev_was_ws_or_start
                        && !current.is_empty() =>
                {
                    if match_variant_header(self.rest()).is_some() {
                        self.push_segment(&current);
                        return;
                    }
                    let ch = self.rest().chars().next().expect("non-empty");
                    current.push(ch);
                    self.pos += ch.len_utf8();
                    prev_was_ws_or_start = false;
                }
                _ => {
                    let ch = self.rest().chars().next().expect("non-empty");
                    current.push(ch);
                    self.pos += ch.len_utf8();
                    prev_was_ws_or_start = ch.is_whitespace();
                }
            }
        }
        self.push_segment(&current);
    }

    fn is_attr_at(&self, pos: usize) -> bool {
        let rest = &self.src[pos..];
        let line = rest.split('\n').next().unwrap_or("");
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(after_dot) = line.strip_prefix('.') else {
            return false;
        };
        let id_len = ftl_ident_len(after_dot);
        id_len > 0
            && after_dot[id_len..]
                .trim_start_matches([' ', '\t'])
                .starts_with('=')
    }

    fn parse_placeable(&mut self, depth: usize) {
        if depth > MAX_FTL_NESTING_DEPTH {
            self.skip_balanced_braces();
            return;
        }
        let mut paren_depth = 0usize;
        let mut standalone_string: Option<String> = None;
        let mut has_other_tokens = false;

        while self.pos < self.src.len() {
            self.skip_ws_and_newlines();
            if self.pos >= self.src.len() {
                return;
            }
            if paren_depth == 0 && self.rest().starts_with("->") {
                self.pos += 2;
                self.parse_variant_list(depth);
                return;
            }
            match self.peek().expect("pos < len") {
                b'}' if paren_depth == 0 => {
                    self.pos += 1;
                    if !has_other_tokens && let Some(text) = standalone_string {
                        self.push_segment(&text);
                    }
                    return;
                }
                b'{' => {
                    self.pos += 1;
                    has_other_tokens = true;
                    self.parse_placeable(depth + 1);
                }
                b'(' => {
                    paren_depth += 1;
                    has_other_tokens = true;
                    self.pos += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    has_other_tokens = true;
                    self.pos += 1;
                }
                b'"' => {
                    let literal = self.parse_string_literal();
                    if paren_depth == 0 && !has_other_tokens && standalone_string.is_none() {
                        standalone_string = Some(literal);
                    } else {
                        has_other_tokens = true;
                    }
                }
                _ => {
                    has_other_tokens = true;
                    let ch = self.rest().chars().next().expect("non-empty");
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_variant_list(&mut self, depth: usize) {
        let mut saw_newline_before_first = false;
        let mut inline_select: Option<bool> = None;
        while self.pos < self.src.len() {
            let ws_start = self.pos;
            self.skip_ws_and_newlines();
            if inline_select.is_none() && self.src[ws_start..self.pos].contains('\n') {
                saw_newline_before_first = true;
            }
            match self.peek() {
                None => return,
                Some(b'}') => {
                    self.pos += 1;
                    return;
                }
                Some(_) => {
                    if let Some(header_len) = match_variant_header(self.rest()) {
                        let is_inline = *inline_select.get_or_insert(!saw_newline_before_first);
                        self.pos += header_len;
                        self.skip_horizontal_ws();
                        self.parse_pattern(true, is_inline, depth);
                    } else if self.peek() == Some(b'{') {
                        self.pos += 1;
                        self.parse_placeable(depth + 1);
                    } else {
                        let ch = self.rest().chars().next().expect("non-empty");
                        self.pos += ch.len_utf8();
                    }
                }
            }
        }
    }

    fn skip_balanced_braces(&mut self) {
        let mut depth = 1usize;
        while self.pos < self.src.len() && depth > 0 {
            match self.peek().expect("pos < len") {
                b'"' => {
                    let _ = self.parse_string_literal();
                }
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                }
                _ => {
                    let ch = self.rest().chars().next().expect("non-empty");
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_string_literal(&mut self) -> String {
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let ch = self.rest().chars().next().expect("non-empty");
            self.pos += ch.len_utf8();
            match ch {
                '"' => break,
                '\\' => {
                    let Some(esc) = self.rest().chars().next() else {
                        break;
                    };
                    self.pos += esc.len_utf8();
                    match esc {
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        'u' => {
                            if let Some(hex) = self.rest().get(..4)
                                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                                && let Ok(code) = u32::from_str_radix(hex, 16)
                                && let Some(scalar) = char::from_u32(code)
                            {
                                out.push(scalar);
                                self.pos += 4;
                            }
                        }
                        'U' => {
                            if let Some(hex) = self.rest().get(..6)
                                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                                && let Ok(code) = u32::from_str_radix(hex, 16)
                                && let Some(scalar) = char::from_u32(code)
                            {
                                out.push(scalar);
                                self.pos += 6;
                            }
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        out
    }
}

fn ftl_ident_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return 0;
    };
    if !first.is_ascii_alphabetic() {
        return 0;
    }
    let mut len = 1;
    while let Some(&b) = bytes.get(len) {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') {
            len += 1;
        } else {
            break;
        }
    }
    len
}

/// Matches a Fluent variant header `[VariantKey]` or `*[VariantKey]` at the start of `text`,
/// returning its byte length. Only valid Fluent `Identifier` or `NumberLiteral` keys are accepted.
fn match_variant_header(text: &str) -> Option<usize> {
    let (prefix_len, after_open) = if let Some(rest) = text.strip_prefix("*[") {
        (2, rest)
    } else {
        (1, text.strip_prefix('[')?)
    };
    let close = after_open.find(']')?;
    let key = after_open[..close].trim_matches([' ', '\t']);
    if key.is_empty() {
        return None;
    }
    let valid_ident = ftl_ident_len(key) == key.len();
    let valid_number = is_ftl_number_literal(key);
    (valid_ident || valid_number).then_some(prefix_len + close + 1)
}

fn is_ftl_number_literal(key: &str) -> bool {
    let body = key.strip_prefix('-').unwrap_or(key);
    if body.is_empty() {
        return false;
    }
    match body.split_once('.') {
        Some((int_part, frac_part)) => {
            !int_part.is_empty()
                && !frac_part.is_empty()
                && int_part.bytes().all(|b| b.is_ascii_digit())
                && frac_part.bytes().all(|b| b.is_ascii_digit())
        }
        None => body.bytes().all(|b| b.is_ascii_digit()),
    }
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
                concat!(
                    "---\n",
                    "id: chibi_md\n",
                    "entry: council\n",
                    "title: ignored_yaml_key\n",
                    "---\n",
                    "<!-- single_comment_隐 -->\n",
                    "<!--\n",
                    "multiline_comment_匿\n",
                    "-->\n",
                    "## council\n",
                    "// ignored_line_comment_藏\n",
                    "~ set tactic_title = \"赤壁火攻\"\n",
                    "~ emit play_cue(north_gate, caption=\"建安十三年\")\n",
                    "荀彧 [calm] @portrait(xunyu) @key(chibi.xunyu.01): **荀彧**提示：若[[fire_chain|火烧连营]]成功，A_B 将陷入[[破防]]，详情见[查看战报](https://example.invalid/url)。\n",
                    "* [if: gold >= 500] [\\*立刻出击\\*] -> END\n",
                ),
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

        // Mutate node Text("荀彧") / Text("赤壁火攻") and Command Text("建安十三年") must be extracted!
        assert!(report_a.runs.iter().any(|r| r == "荀彧"));
        assert!(report_a.runs.iter().any(|r| r == "赤壁火攻"));
        assert!(report_a.runs.iter().any(|r| r == "建安十三年"));
        assert!(report_a.runs.iter().any(|r| r == "*立刻出击*"));
        for rare in ['彧', '毌', '蒯', '笮', '郯', '邳', '鄄'] {
            assert!(
                report_a.codepoints.contains(&(rare as u32)),
                "missing rare char {rare}"
            );
        }
        assert!(report_a.scalars.windows(2).all(|w| w[0] < w[1]));

        // Fuzzy PO, incomplete PO plural, HTML/line comments, frontmatter, DSL directives/tags,
        // glossary IDs, and link URLs must not leak.
        assert!(!report_a.scalars.contains(&'模'));
        assert!(!report_a.scalars.contains(&'缺'));
        assert!(!report_a.scalars.contains(&'隐'));
        assert!(!report_a.scalars.contains(&'匿'));
        assert!(!report_a.scalars.contains(&'藏'));
        for leaked in [
            "ignored_yaml_key",
            "ignored_line_comment",
            "fire_chain",
            "example.invalid",
            "chibi.xunyu.01",
            "tactic_title",
            "play_cue",
            "xunyu",
            "calm",
        ] {
            assert!(
                !report_a.runs.iter().any(|r| r.contains(leaked)),
                "unexpected DSL/metadata leak '{leaked}' in runs: {:?}",
                report_a.runs
            );
        }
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

msgid "ordered_plural"
msgid_plural "ordered_plurals"
msgstr[1] "复数多"
msgstr[0] "单数一"
"#,
            )
            .unwrap();
        let report = collector.build();
        for ch in ['é', '中', '国', '单', '数', '一', '复', '多'] {
            assert!(report.codepoints.contains(&(ch as u32)), "missing {ch}");
        }

        // Hex overflow, unknown escape, duplicate directives, wrong order, and plural gaps all fail.
        for bad in [
            "msgid \"a\"\nmsgstr \"\\x100\"\n",
            "msgid \"a\"\nmsgstr \"\\q\"\n",
            "msgstr \"wrong_order\"\nmsgid \"a\"\n",
            "msgid \"a\"\nmsgstr \"one\"\nmsgstr \"dup\"\n",
            "msgid \"a\"\nmsgid_plural \"b\"\nmsgstr[0] \"one\"\nmsgstr[2] \"gap\"\n",
        ] {
            assert!(
                matches!(
                    FontCorpusCollector::new().add_po("bad.po", bad),
                    Err(FontCorpusError::Parse {
                        kind: FontCorpusSourceKind::GettextPo,
                        ..
                    })
                ),
                "expected parse error for {bad:?}"
            );
        }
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
    fn dialogue_markdown_routes_through_narrative_compiler_and_rejects_invalid_dsl() {
        // Invalid `.dialogue.md` (unclosed frontmatter, missing `##` header, unknown jump target)
        // must fail cleanly via `nara_narrative::compile_dialogue_markdown`.
        for invalid in [
            "---\n正文仍在\n",
            "张辽：缺少节点标题\n",
            "## start\n张辽：出击！\n-> missing_node\n",
        ] {
            assert!(
                matches!(
                    FontCorpusCollector::new().add_dialogue_md("bad.dialogue.md", invalid),
                    Err(FontCorpusError::Parse {
                        kind: FontCorpusSourceKind::DialogueMarkdown,
                        ..
                    })
                ),
                "expected Parse error for {invalid:?}"
            );
        }

        // Valid script extracts speaker, unescaped text, glossary display text, and Mutate/Command
        // `NarrativeValue::Text` without leaking comments, directives, frontmatter, or keys.
        let script = r#"---
id: hefei_gate
entry: gate
author: 陈寿_忽略
---
<!-- 隐藏注释 -->
## gate
// 行注释_忽略
张辽 [angry] @portrait(zhangliao_id) @key(gate.call): 某领精骑八百，赴[[hefei_term|合肥]]与[[逍遥津]]！
  | 暗号：\*破阵\* 与 `code_ok`
[if: loyalty >= 80] -> charge
* [重金收买] -> END
## charge
~ set banner = "雁门张文远"
~ emit announce(banner_flag, note="威震江东")
-> END
"#;
        let mut collector = FontCorpusCollector::new();
        collector
            .add_dialogue_md("hefei.dialogue.md", script)
            .unwrap();
        let report = collector.build();
        for expected in [
            "张辽",
            "某领精骑八百，赴合肥与逍遥津！",
            "暗号：*破阵* 与 code_ok",
            "重金收买",
            "雁门张文远",
            "威震江东",
            "banner_flag",
        ] {
            assert!(
                report.runs.iter().any(|r| r == expected),
                "missing expected run '{expected}' in {:?}",
                report.runs
            );
        }
        for forbidden in [
            "陈寿",
            "隐藏",
            "行注释",
            "hefei_term",
            "zhangliao_id",
            "gate.call",
            "loyalty",
            "announce",
            "angry",
        ] {
            assert!(
                !report.runs.iter().any(|r| r.contains(forbidden)),
                "forbidden token '{forbidden}' leaked into {:?}",
                report.runs
            );
        }
    }

    #[test]
    fn strip_markdown_inline_handles_markup_and_scales_linearly_on_adversarial_inputs() {
        assert_eq!(
            strip_markdown_inline(
                "**荀彧**：若[[fire_chain|火烧连营]]成功，A_B 将陷入[[破防]]，见[**战报**](https://example.invalid)。"
            ),
            "荀彧：若火烧连营成功，A_B 将陷入破防，见战报。"
        );
        assert_eq!(
            strip_markdown_inline(r"\*字面星号\* 与 \[括号\] 与 \\斜杠"),
            "*字面星号* 与 [括号] 与 \\斜杠"
        );
        assert_eq!(
            strip_markdown_inline("代码 `a*b_c` 与 ``nested ` tick`` 与 3 * 4"),
            "代码 a*b_c 与 nested ` tick 与 3 * 4"
        );
        assert_eq!(
            strip_markdown_inline("**bold *and italic* end** _em_ __strong__ ~~strike~~ A_B"),
            "bold and italic end em strong strike A_B"
        );
        // Invalid Markdown link destinations (spaces, control chars, unclosed `(`, malformed `<...>`)
        // must remain intact so visible dialogue glyphs are never silently dropped.
        assert_eq!(
            strip_markdown_inline("张辽：获得[秘籍](前往 鄄城 找 荀彧) 后出发"),
            "张辽：获得[秘籍](前往 鄄城 找 荀彧) 后出发"
        );
        assert_eq!(
            strip_markdown_inline(
                "张辽：获得[秘籍](注(曹操)云) 与[战报](https://example.invalid/url)"
            ),
            "张辽：获得[秘籍](注(曹操)云) 与战报"
        );
        assert_eq!(
            strip_markdown_inline(
                "见[战报](<https://example.invalid/my report>) 与[笔记](<未闭合)"
            ),
            "见战报 与[笔记](<未闭合)"
        );
        assert_eq!(
            strip_markdown_inline("见[笔记](<跨行\n鄄城>) 与[笔记](<a<b>) 与[代码](`前往 鄄城`)"),
            "见[笔记](<跨行\n鄄城>) 与[笔记](<a<b>) 与[代码](前往 鄄城)"
        );
        assert_eq!(
            strip_markdown_inline(r"转义[战报](https://example.invalid/a\(b\)) 正常剥离"),
            "转义战报 正常剥离"
        );

        // Adversarial pathological inputs that trigger O(N^2) in naive delimiter scanners
        // must finish in strict linear time.
        let mut ascending_ticks = String::new();
        for k in 1..=300 {
            for _ in 0..k {
                ascending_ticks.push('`');
            }
            ascending_ticks.push('x');
        }
        let adversarial = [
            "`".repeat(100_000),
            "`a ".repeat(40_000),
            ascending_ticks,
            "*".repeat(100_000),
            "*a ".repeat(40_000),
            "**a ".repeat(40_000),
            "_a ".repeat(40_000),
            "[[a".repeat(40_000),
            "[a](".repeat(40_000),
            format!("{})", "[a]( ".repeat(40_000)),
            format!("{})", "[a]((".repeat(40_000)),
            format!("{}>)", "[a](<".repeat(40_000)),
            format!("{}>)", "[a](<\n".repeat(40_000)),
            "\\".repeat(100_000),
        ];
        let start = std::time::Instant::now();
        for input in &adversarial {
            let out = strip_markdown_inline(input);
            assert!(out.len() <= input.len());
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "adversarial strip_markdown_inline took {:?} (expected strictly linear O(N))",
            start.elapsed()
        );
    }

    #[test]
    fn ftl_scanner_preserves_inline_and_nested_selects_and_excludes_syntax_and_option_literals() {
        let ftl = r#"
# Comment should not leak: 注释禁入
ui-inline = 共得 { $count -> [one] 一枚金币 *[other] { $count } 枚金币 }！
ui-price = 售价 { NUMBER($amount, style: "currency", currency: "CNY") } 元
ui-rank = { NUMBER($n, minimumFractionDigits: 0, style: "decimal") ->
    [0] 无双
   *[other] 第 { $n } 名
}
ui-nested = { $role ->
    [lord] { $count -> [one] 主公独骑 *[other] 主公率军 }
   *[other] { $count ->
        [one] 偏将单骑
       *[other] 偏将列阵
    }
}
ui-literal-placeable = 记号 { "{" } 与 { "\u5F67" }
ui-split = A{ $mid }V
"#;
        let mut collector = FontCorpusCollector::new();
        collector.add_ftl("locales/battle.ftl", ftl).unwrap();
        let report = collector.build();

        for expected in [
            "共得",
            "一枚金币",
            "枚金币",
            "！",
            "售价",
            "元",
            "无双",
            "第",
            "名",
            "主公独骑",
            "主公率军",
            "偏将单骑",
            "偏将列阵",
            "记号",
            "{",
            "与",
            "彧",
        ] {
            assert!(
                report.runs.iter().any(|r| r == expected),
                "missing expected FTL run '{expected}' in {:?}",
                report.runs
            );
        }
        // Must never glue segments across a placeable.
        assert!(!report.runs.iter().any(|r| r == "AV"));
        // Must never leak comments, `$var` identifiers, `->`, `}`, variant keys, or function option literals.
        for forbidden in [
            "注释",
            "$count",
            "$amount",
            "$n",
            "$role",
            "$mid",
            "->",
            "}",
            "NUMBER",
            "currency",
            "CNY",
            "decimal",
            "minimumFractionDigits",
            "lord",
            "other",
            "one",
        ] {
            assert!(
                !report.runs.iter().any(|r| r.contains(forbidden)),
                "unexpected FTL syntax/option token '{forbidden}' in {:?}",
                report.runs
            );
        }

        // Deeply nested unclosed braces must not overflow the stack.
        let deep_braces = format!("ui-deep = {}", "{".repeat(10_000));
        let mut deep_collector = FontCorpusCollector::new();
        deep_collector.add_ftl("deep.ftl", &deep_braces).unwrap();
        assert!(deep_collector.build().is_empty());
    }

    #[test]
    fn ftl_scanner_preserves_multiline_bracketed_tokens_and_indented_hash_continuations() {
        let ftl = r#"
# Top-level comment should never leak: 顶层注释禁入
ui-controls = { $mode ->
    [pc] 按 [Esc] 退出，按 [F1] 查看第 [10] 关
   *[gamepad] [B] 退出
}
ui-inline-with-leading-bracket = { $mode -> [pc] [Esc] 退出 *[gamepad] [B] 返回 }
ui-bulletin =
    战报摘要：
    #42 鄄城战报
    .note =
        #99 附注留存
"#;
        let mut collector = FontCorpusCollector::new();
        collector.add_ftl("locales/ui.ftl", ftl).unwrap();
        let report = collector.build();

        for expected in [
            "按 [Esc] 退出，按 [F1] 查看第 [10] 关",
            "[B] 退出",
            "[Esc] 退出",
            "[B] 返回",
            "战报摘要：",
            "#42 鄄城战报",
            "#99 附注留存",
        ] {
            assert!(
                report.runs.iter().any(|r| r == expected),
                "missing expected FTL run '{expected}' in {:?}",
                report.runs
            );
        }
        for forbidden in ["顶层注释禁入", "pc", "gamepad", "$mode"] {
            assert!(
                !report.runs.iter().any(|r| r.contains(forbidden)),
                "unexpected FTL token '{forbidden}' in {:?}",
                report.runs
            );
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
    fn scan_directory_walks_deterministically_skips_nara_and_enforces_depth_cap() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("locales");
        let nara_dir = dir.path().join(".nara").join("cache");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&nara_dir).unwrap();
        fs::write(sub.join("b.ftl"), "greeting = 建安十三年\n").unwrap();
        fs::write(sub.join("a.po"), "msgid \"k\"\nmsgstr \"赤壁\"\n").unwrap();
        fs::write(sub.join("ignore.png"), b"\x89PNG\r\n").unwrap();
        // Files inside `.nara` must be skipped completely.
        fs::write(
            nara_dir.join("cache.po"),
            "msgid \"c\"\nmsgstr \"缓存忽略\"\n",
        )
        .unwrap();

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
        assert!(!report.scalars.contains(&'缓'));

        // Explicit depth cap: depth 2 succeeds, depth 3 fails with DepthLimitExceeded.
        let deep = dir.path().join("d1").join("d2");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("ok.lexicon"), "深层合法").unwrap();
        let mut exact_depth = FontCorpusCollector::new().with_max_scan_depth(2);
        assert_eq!(exact_depth.scan_directory(dir.path()).unwrap(), 3);

        let too_deep = deep.join("d3");
        fs::create_dir_all(&too_deep).unwrap();
        let mut capped = FontCorpusCollector::new().with_max_scan_depth(2);
        assert!(matches!(
            capped.scan_directory(dir.path()),
            Err(FontCorpusError::DepthLimitExceeded { limit: 2, .. })
        ));
    }

    #[test]
    fn scan_directory_skips_build_dirs_case_insensitively_and_preserves_nested_target_content() {
        let dir = tempfile::tempdir().unwrap();
        for skipped in [".GIT", ".NARA", "Node_Modules", "TARGET"] {
            let skipped_dir = dir.path().join(skipped);
            fs::create_dir_all(&skipped_dir).unwrap();
            fs::write(skipped_dir.join("ignored.lexicon"), "忽略字").unwrap();
        }
        // Nested `target/` inside content directories MUST still be scanned.
        let nested_target = dir.path().join("assets").join("quests").join("target");
        fs::create_dir_all(&nested_target).unwrap();
        fs::write(
            nested_target.join("boss.dialogue.md"),
            "---\nid: target_boss\nentry: start\n---\n## start\n张辽: 斩将夺旗！\n-> END\n",
        )
        .unwrap();

        let mut collector = FontCorpusCollector::new();
        let ingested = collector.scan_directory(dir.path()).unwrap();
        assert_eq!(ingested, 1);
        let report = collector.build();
        assert!(!report.scalars.contains(&'忽'));
        for ch in ['张', '辽', '斩', '将', '夺', '旗'] {
            assert!(report.codepoints.contains(&(ch as u32)), "missing {ch}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn scan_directory_rejects_symlinked_root_file_and_subdir() {
        use std::os::unix::fs::symlink;

        let sandbox = tempfile::tempdir().unwrap();
        let outside = sandbox.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let secret_file = outside.join("secret.po");
        fs::write(&secret_file, "msgid \"s\"\nmsgstr \"机密\"\n").unwrap();

        // 1. Symlinked root directory is rejected (including with trailing slashes).
        let root_link = sandbox.path().join("root_link");
        symlink(&outside, &root_link).unwrap();
        let mut root_link_slash = root_link.as_os_str().to_owned();
        root_link_slash.push("/");
        let mut root_link_multi_slash = root_link.as_os_str().to_owned();
        root_link_multi_slash.push("///");
        for candidate in [
            root_link.as_path(),
            Path::new(&root_link_slash),
            Path::new(&root_link_multi_slash),
        ] {
            assert!(
                matches!(
                    FontCorpusCollector::new().scan_directory(candidate),
                    Err(FontCorpusError::LinkRejected { .. })
                ),
                "expected LinkRejected for {}",
                candidate.display()
            );
        }
        assert!(matches!(
            FontCorpusCollector::new().add_file_with_kind(
                Path::new(&root_link_slash),
                FontCorpusSourceKind::RawLexicon,
            ),
            Err(FontCorpusError::LinkRejected { .. })
        ));
        // Real directory with trailing slash still scans cleanly.
        let mut outside_slash = outside.as_os_str().to_owned();
        outside_slash.push("/");
        assert_eq!(
            FontCorpusCollector::new()
                .scan_directory(Path::new(&outside_slash))
                .unwrap(),
            1
        );

        // 2. Symlinked file inside scanned directory is rejected.
        let project_file_link = sandbox.path().join("proj_file_link");
        fs::create_dir_all(&project_file_link).unwrap();
        symlink(&secret_file, project_file_link.join("linked.po")).unwrap();
        assert!(matches!(
            FontCorpusCollector::new().scan_directory(&project_file_link),
            Err(FontCorpusError::LinkRejected { .. })
        ));

        // 3. Symlinked subdirectory inside scanned directory is rejected.
        let project_dir_link = sandbox.path().join("proj_dir_link");
        fs::create_dir_all(&project_dir_link).unwrap();
        symlink(&outside, project_dir_link.join("linked_dir")).unwrap();
        assert!(matches!(
            FontCorpusCollector::new().scan_directory(&project_dir_link),
            Err(FontCorpusError::LinkRejected { .. })
        ));

        // 4. Symlinks inside skipped `.nara` directory do not break scanning.
        let project_nara_link = sandbox.path().join("proj_nara_link");
        fs::create_dir_all(project_nara_link.join(".nara")).unwrap();
        symlink(&secret_file, project_nara_link.join(".nara/linked.po")).unwrap();
        fs::write(project_nara_link.join("ok.lexicon"), "合法").unwrap();
        let mut collector = FontCorpusCollector::new();
        assert_eq!(collector.scan_directory(&project_nara_link).unwrap(), 1);
        assert!(!collector.build().scalars.contains(&'机'));
    }
}
