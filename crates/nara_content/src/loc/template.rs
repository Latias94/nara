use std::{
    borrow::Cow,
    collections::BTreeSet,
    fmt::{self, Write},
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
