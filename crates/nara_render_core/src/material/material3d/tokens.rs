use super::Material3dHooks;

// Only find the hook names to decide which defaults to append. Naga parses the assembled
// shader and checks the actual function declarations and types before admission.
pub(super) fn authored_hooks(mut source: &str) -> Material3dHooks {
    let mut tokens = std::iter::from_fn(|| next_token(&mut source));
    let mut hooks = Material3dHooks::default();
    while let Some(token) = tokens.next() {
        if token == "fn"
            && let Some(name) = tokens.next()
        {
            hooks.record(name);
        }
    }
    hooks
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

fn word_char(c: char) -> bool {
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
