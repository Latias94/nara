use std::{
    borrow::Cow,
    collections::BTreeSet,
    fmt::{self, Write},
};

use super::{
    LocEntry, LocaleId, Localization, LocalizationCatalog, PluralCategory, locale::parent_tag,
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

enum Token<'a> {
    Text(&'a str),
    Placeholder(&'a str),
}

fn walk<'a>(
    template: &'a str,
    mut visit: impl FnMut(Token<'a>) -> Result<(), FormatError>,
) -> Result<(), FormatError> {
    let mut rest = template;
    while let Some(index) = rest.find(['{', '}']) {
        let (text, tail) = rest.split_at(index);
        visit(Token::Text(text))?;
        if tail.starts_with("{{") || tail.starts_with("}}") {
            visit(Token::Text(&tail[..1]))?;
            rest = &tail[2..];
            continue;
        }
        let invalid = |reason| FormatError::InvalidTemplate {
            offset: template.len() - tail.len(),
            reason,
        };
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
        visit(Token::Placeholder(name))?;
        rest = remaining;
    }
    visit(Token::Text(rest))
}

pub(super) fn validate(template: &str) -> Result<(), FormatError> {
    walk(template, |_| Ok(()))
}

pub(super) fn placeholders(template: &str) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    // Catalog construction validates the syntax before the template can reach an audit.
    let _ = walk(template, |token| {
        if let Token::Placeholder(name) = token {
            names.insert(name);
        }
        Ok(())
    });
    names
}

pub(super) fn render<'a>(
    template: &str,
    argument: impl FnMut(&str) -> Option<LocArg<'a>>,
    lossy: bool,
) -> Result<String, FormatError> {
    render_with_limit(template, argument, lossy, MAX_FORMATTED_OUTPUT_BYTES)
}

fn render_with_limit<'a>(
    template: &str,
    mut argument: impl FnMut(&str) -> Option<LocArg<'a>>,
    lossy: bool,
    limit: usize,
) -> Result<String, FormatError> {
    let mut output = Output::new(template.len(), limit);
    let result = walk(template, |token| match token {
        Token::Text(text) => output.push(text),
        Token::Placeholder(name) => match argument(name) {
            Some(LocArg::Str(value)) => output.push(value),
            Some(LocArg::Int(value)) => output.push_number(value),
            Some(LocArg::Uint(value)) => output.push_number(value),
            None if lossy => {
                output.push("{")?;
                output.push(name)?;
                output.push("}")
            }
            None => Err(FormatError::MissingArgument(name.to_owned())),
        },
    });
    output.finish(result, lossy)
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

pub(super) fn unescape(template: &str) -> Cow<'_, str> {
    if (template.contains("{{") || template.contains("}}"))
        && let Ok(text) = render_with_limit(template, |_| None, true, template.len())
    {
        return Cow::Owned(text);
    }
    Cow::Borrowed(template)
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
    validate(template)
}

/// Validates template syntax and returns its sorted placeholder names.
pub fn extract_placeholders(template: &str) -> Result<BTreeSet<String>, FormatError> {
    let mut names = BTreeSet::new();
    walk(template, |token| {
        if let Token::Placeholder(name) = token {
            names.insert(name.to_owned());
        }
        Ok(())
    })?;
    Ok(names)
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

impl LocalizationCatalog {
    /// Validates key existence, plural count requirement, placeholder parity, and output budget
    /// (`MAX_FORMATTED_OUTPUT_BYTES`) for a concrete localization call against this catalog.
    ///
    /// Returns the strictly formatted string on success.
    pub fn validate_template_call(
        &self,
        key: &str,
        args: &[(&str, LocArg<'_>)],
        plural_count: Option<i64>,
    ) -> Result<String, TemplateValidationError> {
        let locale = self.locale().clone();
        let Some(entry) = self.get(key) else {
            return Err(TemplateValidationError::MissingKey {
                locale,
                key: key.to_owned(),
            });
        };
        let supplied: BTreeSet<&str> = args.iter().map(|(name, _)| *name).collect();
        match entry {
            LocEntry::Text(text) => {
                let allow_count = plural_count.is_some();
                let check =
                    validate_placeholders(text, &supplied, allow_count).map_err(|source| {
                        TemplateValidationError::Format {
                            locale: locale.clone(),
                            key: key.to_owned(),
                            category: None,
                            source,
                        }
                    })?;
                if !check.is_ok() {
                    return Err(TemplateValidationError::PlaceholderMismatch {
                        locale,
                        key: key.to_owned(),
                        category: None,
                        missing: check.missing,
                        unexpected: check.unexpected,
                    });
                }
                render(
                    text,
                    |name| {
                        find_arg(args, name).or_else(|| {
                            (name == "count")
                                .then_some(plural_count)
                                .flatten()
                                .map(LocArg::Int)
                        })
                    },
                    false,
                )
                .map_err(|source| TemplateValidationError::Format {
                    locale,
                    key: key.to_owned(),
                    category: None,
                    source,
                })
            }
            LocEntry::Plural(forms) => {
                let Some(count) = plural_count else {
                    return Err(TemplateValidationError::MissingPluralCount {
                        locale,
                        key: key.to_owned(),
                    });
                };
                let (category, text) = entry
                    .template_form(PluralCategory::select(&locale, count))
                    .ok_or_else(|| TemplateValidationError::MissingKey {
                        locale: locale.clone(),
                        key: key.to_owned(),
                    })?;
                let selected_required = placeholders(text);
                let all_form_placeholders: BTreeSet<&str> =
                    forms.values().flat_map(|form| placeholders(form)).collect();
                let missing: BTreeSet<String> = selected_required
                    .iter()
                    .filter(|&&name| !supplied.contains(name) && name != "count")
                    .map(|&name| name.to_owned())
                    .collect();
                let unexpected: BTreeSet<String> = supplied
                    .iter()
                    .filter(|&&name| !all_form_placeholders.contains(name))
                    .map(|&name| name.to_owned())
                    .collect();
                if !missing.is_empty() || !unexpected.is_empty() {
                    return Err(TemplateValidationError::PlaceholderMismatch {
                        locale,
                        key: key.to_owned(),
                        category,
                        missing,
                        unexpected,
                    });
                }
                render(
                    text,
                    |name| {
                        find_arg(args, name)
                            .or_else(|| (name == "count").then_some(LocArg::Int(count)))
                    },
                    false,
                )
                .map_err(|source| TemplateValidationError::Format {
                    locale,
                    key: key.to_owned(),
                    category,
                    source,
                })
            }
        }
    }

    /// Validates a call-site's declared argument names and plural-count availability against
    /// every form of `key` in this catalog.
    ///
    /// Unlike a single formatted call, this inspects every plural category defined for the entry
    /// so mismatches in rarely selected plural forms (such as `Few` or `Many`) are caught upfront.
    pub fn validate_key_signature(
        &self,
        key: &str,
        arg_names: &[&str],
        has_plural_count: bool,
    ) -> Result<(), Vec<TemplateValidationError>> {
        let locale = self.locale().clone();
        let Some(entry) = self.get(key) else {
            return Err(vec![TemplateValidationError::MissingKey {
                locale,
                key: key.to_owned(),
            }]);
        };
        let supplied: BTreeSet<&str> = arg_names.iter().copied().collect();
        let mut errors = Vec::new();
        match entry {
            LocEntry::Text(text) => {
                let required = placeholders(text);
                let missing: BTreeSet<String> = required
                    .iter()
                    .filter(|&&name| {
                        !supplied.contains(name) && !(has_plural_count && name == "count")
                    })
                    .map(|&name| name.to_owned())
                    .collect();
                let unexpected: BTreeSet<String> = supplied
                    .iter()
                    .filter(|&&name| !required.contains(name))
                    .map(|&name| name.to_owned())
                    .collect();
                if !missing.is_empty() || !unexpected.is_empty() {
                    errors.push(TemplateValidationError::PlaceholderMismatch {
                        locale,
                        key: key.to_owned(),
                        category: None,
                        missing,
                        unexpected,
                    });
                }
            }
            LocEntry::Plural(forms) => {
                if !has_plural_count {
                    errors.push(TemplateValidationError::MissingPluralCount {
                        locale: locale.clone(),
                        key: key.to_owned(),
                    });
                }
                let all_form_placeholders: BTreeSet<&str> =
                    forms.values().flat_map(|form| placeholders(form)).collect();
                let unexpected: BTreeSet<String> = supplied
                    .iter()
                    .filter(|&&name| !all_form_placeholders.contains(name))
                    .map(|&name| name.to_owned())
                    .collect();
                let mut reported_unexpected = false;
                for (&category, text) in forms {
                    let required = placeholders(text);
                    let missing: BTreeSet<String> = required
                        .iter()
                        .filter(|&&name| {
                            !supplied.contains(name) && !(has_plural_count && name == "count")
                        })
                        .map(|&name| name.to_owned())
                        .collect();
                    if !missing.is_empty() {
                        errors.push(TemplateValidationError::PlaceholderMismatch {
                            locale: locale.clone(),
                            key: key.to_owned(),
                            category: Some(category),
                            missing,
                            unexpected: if !reported_unexpected && !unexpected.is_empty() {
                                reported_unexpected = true;
                                unexpected.clone()
                            } else {
                                BTreeSet::new()
                            },
                        });
                    }
                }
                if !reported_unexpected && !unexpected.is_empty() {
                    errors.push(TemplateValidationError::PlaceholderMismatch {
                        locale,
                        key: key.to_owned(),
                        category: None,
                        missing: BTreeSet::new(),
                        unexpected,
                    });
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl Localization {
    fn resolve_catalog_for_key(&self, key: &str) -> Option<&LocalizationCatalog> {
        let active = self.active_locale().as_str();
        let mut pending = vec![self.default_fallback().as_str(), active];
        let mut visited = BTreeSet::new();
        while let Some(tag) = pending.pop() {
            if !visited.insert(tag) {
                continue;
            }
            pending.extend(parent_tag(tag));
            if let Some(catalog) = self.catalog(tag) {
                if catalog.get(key).is_some() {
                    return Some(catalog);
                }
                pending.extend(catalog.fallbacks().iter().rev().map(LocaleId::as_str));
            }
        }
        None
    }

    /// Resolves `key` through the active locale's fallback chain and validates placeholders,
    /// plural count requirement, and output length budget against the winning catalog.
    pub fn validate_template_call(
        &self,
        key: &str,
        args: &[(&str, LocArg<'_>)],
        plural_count: Option<i64>,
    ) -> Result<(LocaleId, String), TemplateValidationError> {
        let Some(catalog) = self.resolve_catalog_for_key(key) else {
            return Err(TemplateValidationError::MissingKey {
                locale: self.active_locale().clone(),
                key: key.to_owned(),
            });
        };
        let rendered = catalog.validate_template_call(key, args, plural_count)?;
        Ok((catalog.locale().clone(), rendered))
    }

    /// Resolves `key` through the active locale's fallback chain and validates a call-site's
    /// argument signature across all forms defined in the winning catalog.
    pub fn validate_key_signature(
        &self,
        key: &str,
        arg_names: &[&str],
        has_plural_count: bool,
    ) -> Result<LocaleId, Vec<TemplateValidationError>> {
        let Some(catalog) = self.resolve_catalog_for_key(key) else {
            return Err(vec![TemplateValidationError::MissingKey {
                locale: self.active_locale().clone(),
                key: key.to_owned(),
            }]);
        };
        catalog.validate_key_signature(key, arg_names, has_plural_count)?;
        Ok(catalog.locale().clone())
    }
}
