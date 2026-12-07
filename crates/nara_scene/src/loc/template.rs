use std::{borrow::Cow, collections::BTreeSet, fmt::Write};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FormatError {
    #[error("invalid template at byte {offset}: {reason}")]
    InvalidTemplate { offset: usize, reason: &'static str },
    #[error("missing argument '{0}'")]
    MissingArgument(String),
}

/// An argument value for lossy formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocArg<'a> {
    Str(&'a str),
    Int(i64),
}

impl<'a> From<&'a str> for LocArg<'a> {
    fn from(text: &'a str) -> Self {
        Self::Str(text)
    }
}

impl From<i64> for LocArg<'_> {
    fn from(value: i64) -> Self {
        Self::Int(value)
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
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(invalid("expected a placeholder identifier"));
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
    mut argument: impl FnMut(&str) -> Option<LocArg<'a>>,
    lossy: bool,
) -> Result<String, FormatError> {
    let mut output = String::with_capacity(template.len());
    walk(template, |token| {
        match token {
            Token::Text(text) => output.push_str(text),
            Token::Placeholder(name) => match argument(name) {
                Some(LocArg::Str(value)) => output.push_str(value),
                Some(LocArg::Int(value)) => {
                    let _ = write!(output, "{value}");
                }
                None if lossy => {
                    output.push('{');
                    output.push_str(name);
                    output.push('}');
                }
                None => return Err(FormatError::MissingArgument(name.to_owned())),
            },
        }
        Ok(())
    })?;
    Ok(output)
}

pub(super) fn unescape(template: &str) -> Cow<'_, str> {
    if (template.contains("{{") || template.contains("}}"))
        && let Ok(text) = render(template, |_| None, true)
    {
        return Cow::Owned(text);
    }
    Cow::Borrowed(template)
}
