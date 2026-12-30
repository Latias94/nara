use std::{
    borrow::Cow,
    collections::BTreeSet,
    fmt::{self, Write},
    ops::Range,
};

use super::{
    LocEntry, LocaleId, Localization, LocalizationCatalog, PluralCategory, catalog::ValidatedEntry,
};

/// Maximum UTF-8 byte length returned by the argument-formatting APIs.
pub const MAX_FORMATTED_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FormatError {
    #[error("invalid template at byte {offset}: {reason}")]
    InvalidTemplate { offset: usize, reason: &'static str },
    #[error("missing argument '{0}'")]
    MissingArgument(String),
    #[error("formatted localization output exceeds {limit} bytes")]
    OutputTooLarge { limit: usize },
}

/// An argument value for lossy formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocArg<'a> {
    Str(&'a str),
    Int(i64),
    Uint(u64),
}

impl<'a> From<&'a str> for LocArg<'a> {
    fn from(text: &'a str) -> Self {
        Self::Str(text)
    }
}

impl<'a> From<&'a String> for LocArg<'a> {
    fn from(text: &'a String) -> Self {
        Self::Str(text)
    }
}

impl From<i32> for LocArg<'_> {
    fn from(value: i32) -> Self {
        Self::Int(value.into())
    }
}

impl From<i64> for LocArg<'_> {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<u32> for LocArg<'_> {
    fn from(value: u32) -> Self {
        Self::Uint(value.into())
    }
}

impl From<u64> for LocArg<'_> {
    fn from(value: u64) -> Self {
        Self::Uint(value)
    }
}

impl From<usize> for LocArg<'_> {
    fn from(value: usize) -> Self {
        Self::Uint(value as u64)
    }
}

// Ranges include both delimiters. A two-byte range is an escaped brace, and all
// other ranges enclose a nonempty placeholder name. Literal text lies between them.
fn walk(
    template: &str,
    mut visit: impl FnMut(Range<usize>) -> Result<(), FormatError>,
) -> Result<(), FormatError> {
    let mut rest = template;
    while let Some(index) = rest.find(['{', '}']) {
        let tail = &rest[index..];
        let offset = template.len() - tail.len();
        if tail.starts_with("{{") || tail.starts_with("}}") {
            visit(offset..offset + 2)?;
            rest = &tail[2..];
            continue;
        }
        let invalid = |reason| FormatError::InvalidTemplate { offset, reason };
        let placeholder = tail.strip_prefix('{').ok_or_else(|| invalid("stray '}'"))?;
        let (name, remaining) = placeholder
            .split_once('}')
            .ok_or_else(|| invalid("unclosed '{'"))?;
        let mut bytes = name.bytes();
        let valid = match bytes.next() {
            Some(b'0'..=b'9') => bytes.all(|b| b.is_ascii_digit()),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'_') => {
                bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }
            _ => false,
        };
        if !valid {
            return Err(invalid("expected a placeholder identifier or index"));
        }
        visit(offset..offset + name.len() + 2)?;
        rest = remaining;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CompiledTemplate {
    pub names: BTreeSet<String>,
    substitutions: Box<[Range<usize>]>,
}

impl CompiledTemplate {
    pub fn new(template: &str) -> Result<Self, FormatError> {
        let mut substitutions = Vec::new();
        let names = collect_names(template, |span| substitutions.push(span))?;
        Ok(Self {
            names,
            substitutions: substitutions.into_boxed_slice(),
        })
    }
}

fn collect_names(
    template: &str,
    mut record: impl FnMut(Range<usize>),
) -> Result<BTreeSet<String>, FormatError> {
    let mut names = BTreeSet::new();
    walk(template, |span| {
        if span.len() > 2 {
            let name = &template[span.start + 1..span.end - 1];
            if !names.contains(name) {
                names.insert(name.to_owned());
            }
        }
        record(span);
        Ok(())
    })?;
    Ok(names)
}

pub(super) struct TemplateRef<'a> {
    pub category: Option<PluralCategory>,
    pub text: &'a str,
    pub compiled: &'a CompiledTemplate,
}

impl<'t> TemplateRef<'t> {
    pub fn render<'a>(
        &self,
        argument: impl FnMut(&str) -> Option<LocArg<'a>>,
        lossy: bool,
    ) -> Result<String, FormatError> {
        self.render_with_limit(argument, lossy, MAX_FORMATTED_OUTPUT_BYTES)
    }

    fn render_with_limit<'a>(
        &self,
        mut argument: impl FnMut(&str) -> Option<LocArg<'a>>,
        lossy: bool,
        limit: usize,
    ) -> Result<String, FormatError> {
        let template = self.text;
        let mut output = Output::new(template.len(), limit);
        let mut cursor = 0;
        let result = self.compiled.substitutions.iter().try_for_each(|span| {
            output.push(&template[cursor..span.start])?;
            cursor = span.end;
            if span.len() == 2 {
                return output.push(&template[span.start..span.start + 1]);
            }
            let name = &template[span.start + 1..span.end - 1];
            match argument(name) {
                Some(LocArg::Str(value)) => output.push(value),
                Some(LocArg::Int(value)) => output.push_number(value),
                Some(LocArg::Uint(value)) => output.push_number(value),
                None if lossy => {
                    output.push("{")?;
                    output.push(name)?;
                    output.push("}")
                }
                None => Err(FormatError::MissingArgument(name.to_owned())),
            }
        });
        let result = result.and_then(|()| output.push(&template[cursor..]));
        output.finish(result, lossy)
    }

    pub fn unescape(&self) -> Cow<'t, str> {
        if self
            .compiled
            .substitutions
            .iter()
            .any(|span| span.len() == 2)
            && let Ok(text) = self.render_with_limit(|_| None, true, self.text.len())
        {
            return Cow::Owned(text);
        }
        Cow::Borrowed(self.text)
    }
}

pub(super) fn render_missing_key(key: &str, lossy: bool) -> Result<String, FormatError> {
    let mut output = Output::new(key.len(), MAX_FORMATTED_OUTPUT_BYTES);
    let result = ["[missing:", key, "]"]
        .into_iter()
        .try_for_each(|part| output.push(part));
    output.finish(result, lossy)
}

struct Output {
    text: String,
    limit: usize,
}

impl Output {
    fn new(capacity: usize, limit: usize) -> Self {
        Self {
            text: String::with_capacity(capacity.min(limit)),
            limit,
        }
    }

    fn push(&mut self, text: &str) -> Result<(), FormatError> {
        let remaining = self.limit - self.text.len();
        if text.len() > remaining {
            self.text
                .push_str(&text[..text.floor_char_boundary(remaining)]);
            return Err(FormatError::OutputTooLarge { limit: self.limit });
        }
        self.text.push_str(text);
        Ok(())
    }

    fn push_number(&mut self, value: impl fmt::Display) -> Result<(), FormatError> {
        write!(self, "{value}").map_err(|_| FormatError::OutputTooLarge { limit: self.limit })
    }

    fn finish(self, result: Result<(), FormatError>, lossy: bool) -> Result<String, FormatError> {
        match result {
            Err(FormatError::OutputTooLarge { .. }) if lossy => Ok(self.text),
            result => {
                result?;
                Ok(self.text)
            }
        }
    }
}

impl Write for Output {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push(text).map_err(|_| fmt::Error)
    }
}

/// Result of comparing placeholders declared in a template against supplied argument names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaceholderCheck {
    /// Placeholders required by the template that were not supplied.
    pub missing: BTreeSet<String>,
    /// Supplied arguments not referenced by the template.
    pub unexpected: BTreeSet<String>,
}

impl PlaceholderCheck {
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty() && self.unexpected.is_empty()
    }
}

/// Structured diagnostic returned when validating a localization call or call-site signature.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TemplateValidationError {
    #[error("missing localization key '{key}' in locale '{locale}'")]
    MissingKey { locale: LocaleId, key: String },
    #[error("localization key '{key}' in locale '{locale}' is plural and requires a count")]
    MissingPluralCount { locale: LocaleId, key: String },
    #[error(
        "localization key '{key}' in locale '{locale}' (form {category:?}) has placeholder mismatch (missing: {missing:?}, unexpected: {unexpected:?})"
    )]
    PlaceholderMismatch {
        locale: LocaleId,
        key: String,
        category: Option<PluralCategory>,
        missing: BTreeSet<String>,
        unexpected: BTreeSet<String>,
    },
    #[error("localization key '{key}' in locale '{locale}' (form {category:?}): {source}")]
    Format {
        locale: LocaleId,
        key: String,
        category: Option<PluralCategory>,
        source: FormatError,
    },
}

/// Validates template placeholder syntax (`{name}`, `{0}`, and escaped `{{` / `}}`).
pub fn validate_template(template: &str) -> Result<(), FormatError> {
    walk(template, |_| Ok(()))
}

/// Validates template syntax and returns its sorted placeholder names.
pub fn extract_placeholders(template: &str) -> Result<BTreeSet<String>, FormatError> {
    collect_names(template, |_| {})
}

/// Validates `template` syntax and checks its placeholders against `supplied_args`.
///
/// When `allow_implicit_count` is `true`, `{count}` is considered supplied implicitly (matching
/// [`Localization::tr_plural`]) without requiring the template to reference `{count}`.
pub fn validate_placeholders(
    template: &str,
    supplied_args: &BTreeSet<&str>,
    allow_implicit_count: bool,
) -> Result<PlaceholderCheck, FormatError> {
    let required = extract_placeholders(template)?;
    let missing = required
        .iter()
        .filter(|name| {
            let name = name.as_str();
            !supplied_args.contains(name) && !(allow_implicit_count && name == "count")
        })
        .cloned()
        .collect();
    let unexpected = supplied_args
        .iter()
        .filter(|&&name| !required.contains(name))
        .map(|&name| name.to_owned())
        .collect();
    Ok(PlaceholderCheck {
        missing,
        unexpected,
    })
}

fn find_arg<'a>(args: &[(&str, LocArg<'a>)], name: &str) -> Option<LocArg<'a>> {
    args.iter()
        .find(|(arg, _)| *arg == name)
        .map(|(_, value)| *value)
}

impl ValidatedEntry {
    fn format(
        &self,
        locale: &LocaleId,
        key: &str,
        args: &[(&str, LocArg<'_>)],
        plural_count: Option<i64>,
    ) -> Result<String, TemplateValidationError> {
        let selected = match &self.value {
            LocEntry::Text(_) => PluralCategory::Other,
            LocEntry::Plural(_) => {
                let count =
                    plural_count.ok_or_else(|| TemplateValidationError::MissingPluralCount {
                        locale: locale.clone(),
                        key: key.to_owned(),
                    })?;
                PluralCategory::select(locale, count)
            }
        };
        let form = self
            .select(selected)
            .ok_or_else(|| TemplateValidationError::MissingKey {
                locale: locale.clone(),
                key: key.to_owned(),
            })?;
        let category = form.category;
        let argument = |name: &str| {
            find_arg(args, name)
                .or_else(|| plural_count.filter(|_| name == "count").map(LocArg::Int))
        };
        // Only the selected form requires arguments. A supplied argument may be used
        // by any form, including one that isn't reachable for this particular count.
        let missing: BTreeSet<_> = form
            .compiled
            .names
            .iter()
            .filter(|name| argument(name).is_none())
            .cloned()
            .collect();
        let unexpected: BTreeSet<_> = args
            .iter()
            .filter(|(name, _)| !self.accepts(name))
            .map(|(name, _)| (*name).to_owned())
            .collect();
        if !missing.is_empty() || !unexpected.is_empty() {
            return Err(TemplateValidationError::PlaceholderMismatch {
                locale: locale.clone(),
                key: key.to_owned(),
                category,
                missing,
                unexpected,
            });
        }
        form.render(argument, false)
            .map_err(|source| TemplateValidationError::Format {
                locale: locale.clone(),
                key: key.to_owned(),
                category,
                source,
            })
    }

    fn validate_signature(
        &self,
        locale: &LocaleId,
        key: &str,
        arg_names: &[&str],
        has_plural_count: bool,
    ) -> Result<(), Vec<TemplateValidationError>> {
        let mut errors = Vec::new();
        if matches!(self.value, LocEntry::Plural(_)) && !has_plural_count {
            errors.push(TemplateValidationError::MissingPluralCount {
                locale: locale.clone(),
                key: key.to_owned(),
            });
        }
        let supplied: BTreeSet<_> = arg_names.iter().copied().collect();
        let mut unexpected: BTreeSet<_> = supplied
            .iter()
            .filter(|name| !self.accepts(name))
            .map(|&name| name.to_owned())
            .collect();
        for (category, form) in &self.forms {
            let missing: BTreeSet<_> = form
                .names
                .iter()
                .filter(|name| {
                    !supplied.contains(name.as_str())
                        && !(has_plural_count && name.as_str() == "count")
                })
                .cloned()
                .collect();
            if !missing.is_empty() {
                errors.push(TemplateValidationError::PlaceholderMismatch {
                    locale: locale.clone(),
                    key: key.to_owned(),
                    category: *category,
                    missing,
                    unexpected: std::mem::take(&mut unexpected),
                });
            }
        }
        if !unexpected.is_empty() {
            errors.push(TemplateValidationError::PlaceholderMismatch {
                locale: locale.clone(),
                key: key.to_owned(),
                category: None,
                missing: BTreeSet::new(),
                unexpected,
            });
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl LocalizationCatalog {
    fn require_entry(&self, key: &str) -> Result<&ValidatedEntry, TemplateValidationError> {
        self.validated(key)
            .ok_or_else(|| TemplateValidationError::MissingKey {
                locale: self.locale().clone(),
                key: key.to_owned(),
            })
    }

    /// Validates the key, plural count, placeholders and output budget against this catalog.
    pub fn validate_template_call(
        &self,
        key: &str,
        args: &[(&str, LocArg<'_>)],
        plural_count: Option<i64>,
    ) -> Result<String, TemplateValidationError> {
        self.require_entry(key)?
            .format(self.locale(), key, args, plural_count)
    }

    /// Validates a call-site's declared argument names and plural-count availability against
    /// every form of the key, including rarely selected plural categories.
    pub fn validate_key_signature(
        &self,
        key: &str,
        arg_names: &[&str],
        has_plural_count: bool,
    ) -> Result<(), Vec<TemplateValidationError>> {
        self.require_entry(key)
            .map_err(|error| vec![error])?
            .validate_signature(self.locale(), key, arg_names, has_plural_count)
    }
}

impl Localization {
    fn resolve_strict(
        &self,
        key: &str,
    ) -> Result<(&LocaleId, &ValidatedEntry), TemplateValidationError> {
        self.resolve(key)
            .ok_or_else(|| TemplateValidationError::MissingKey {
                locale: self.active_locale().clone(),
                key: key.to_owned(),
            })
    }

    /// Formats a call through the active fallback chain, checking the selected form's
    /// arguments and output budget without cloning the winning locale.
    pub fn format_strict(
        &self,
        key: &str,
        args: &[(&str, LocArg<'_>)],
        plural_count: Option<i64>,
    ) -> Result<String, TemplateValidationError> {
        let (locale, entry) = self.resolve_strict(key)?;
        entry.format(locale, key, args, plural_count)
    }

    /// Resolves the key and returns both the winning locale and strictly formatted text.
    pub fn validate_template_call(
        &self,
        key: &str,
        args: &[(&str, LocArg<'_>)],
        plural_count: Option<i64>,
    ) -> Result<(LocaleId, String), TemplateValidationError> {
        let (locale, entry) = self.resolve_strict(key)?;
        let rendered = entry.format(locale, key, args, plural_count)?;
        Ok((locale.clone(), rendered))
    }

    /// Validates the signature across all forms in the winning catalog.
    pub fn validate_key_signature(
        &self,
        key: &str,
        arg_names: &[&str],
        has_plural_count: bool,
    ) -> Result<LocaleId, Vec<TemplateValidationError>> {
        let (locale, entry) = self.resolve_strict(key).map_err(|error| vec![error])?;
        entry.validate_signature(locale, key, arg_names, has_plural_count)?;
        Ok(locale.clone())
    }
}
