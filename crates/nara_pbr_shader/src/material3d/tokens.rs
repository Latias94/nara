pub(super) fn reads_uv0(mut source: &str) -> bool {
    let mut member = false;
    while let Some(token) = next_token(&mut source) {
        if member && token == "uv0" {
            return true;
        }
        member = token == ".";
    }
    false
}

#[cfg(feature = "shader-reflect")]
// Naga still parses and validates the complete assembled shader. Detect declaration names
// before assembly, when WGSL's lexical shadowing cannot silently redirect stock references.
pub(super) fn declarations(source: &str) -> impl Iterator<Item = (&str, &str, usize)> {
    let mut remaining = source;
    let mut braces = 0usize;
    std::iter::from_fn(move || {
        while let Some(token) = next_token(&mut remaining) {
            match token {
                "{" => braces += 1,
                "}" => braces = braces.saturating_sub(1),
                "fn" | "struct" | "alias" | "const" | "override" | "var" if braces == 0 => {
                    let mut name = next_token(&mut remaining)?;
                    if token == "var" && name == "<" {
                        while next_token(&mut remaining)? != ">" {}
                        name = next_token(&mut remaining)?;
                    }
                    let offset = source.len() - remaining.len() - name.len();
                    return Some((token, name, offset));
                }
                _ => {}
            }
        }
        None
    })
}

#[cfg(feature = "shader-reflect")]
pub(super) fn specialization_identifier(source: &str) -> Option<(&str, usize)> {
    let mut rest = source;
    while let Some(token) = next_token(&mut rest) {
        if token.starts_with("nara_spec_") {
            return Some((token, source.len() - rest.len() - token.len()));
        }
    }
    None
}

fn next_token<'a>(source: &mut &'a str) -> Option<&'a str> {
    loop {
        *source = source.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '\u{200e}' | '\u{200f}')
        });
        if let Some(comment) = source.strip_prefix("//") {
            let end = comment.find([
                '\n', '\u{b}', '\u{c}', '\r', '\u{85}', '\u{2028}', '\u{2029}',
            ])?;
            *source = &comment[end..];
        } else if let Some(comment) = source.strip_prefix("/*") {
            *source = after_block_comment(comment)?;
        } else if let Some(quoted) = source.strip_prefix('"') {
            let mut chars = quoted.chars();
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => {
                        chars.next()?;
                    }
                    _ => {}
                }
            }
            *source = chars.as_str();
        } else {
            break;
        }
    }
    let first = source.chars().next()?;
    let end = if word_char(first) {
        source.find(|c| !word_char(c)).unwrap_or(source.len())
    } else {
        first.len_utf8()
    };
    let (token, rest) = source.split_at(end);
    *source = rest;
    Some(token)
}

pub(super) fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || c == '_'
        || (!c.is_ascii() && !c.is_whitespace() && !matches!(c, '\u{200e}' | '\u{200f}'))
}

fn after_block_comment(mut text: &str) -> Option<&str> {
    let mut depth = 1;
    while let Some(start) = text.find(['/', '*']) {
        text = &text[start..];
        if let Some(rest) = text.strip_prefix("*/") {
            depth -= 1;
            if depth == 0 {
                return Some(rest);
            }
            text = rest;
        } else if let Some(rest) = text.strip_prefix("/*") {
            depth += 1;
            text = rest;
        } else {
            text = &text[1..];
        }
    }
    None
}

/// Match the declaration in validated stock WGSL, leaving references intact.
pub(super) fn receiver_declaration(source: &str) -> Option<std::ops::Range<usize>> {
    let start = source.find("fn shadow_receiver_offset(")?;
    let mut rest = &source[start..];
    let mut depth = 0;
    while let Some(token) = next_token(&mut rest) {
        match token {
            "{" => depth += 1,
            "}" if depth == 1 => return Some(start..source.len() - rest.len()),
            "}" => depth -= 1,
            _ => {}
        }
    }
    None
}
