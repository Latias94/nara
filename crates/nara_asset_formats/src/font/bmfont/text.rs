use super::*;
use std::{borrow::Cow, str::FromStr};

const SPACE: [char; 4] = [' ', '\t', '\n', '\r'];

#[derive(Default)]
struct Fields<'a>(Vec<(&'a str, Cow<'a, str>)>);

impl Fields<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_ref())
    }
    fn required(&self, key: &'static str) -> Result<&str> {
        self.get(key).ok_or(Error::Field(key))
    }
    fn number<T: FromStr>(&self, key: &'static str) -> Result<T> {
        self.required(key)?.parse().map_err(|_| Error::Field(key))
    }
    fn channel(&self, key: &'static str) -> Result<u8> {
        self.get(key)
            .unwrap_or("0")
            .parse()
            .map_err(|_| Error::Field(key))
    }
}

fn valid_xml_char(ch: char) -> bool {
    matches!(ch, '\t' | '\r' | '\n' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

fn entity(name: &str) -> Result<char> {
    match name {
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "amp" => Ok('&'),
        "quot" => Ok('"'),
        "apos" => Ok('\''),
        _ => {
            let (digits, radix) = if let Some(hex) = name.strip_prefix("#x") {
                (hex, 16)
            } else {
                (name.strip_prefix('#').ok_or(Error::Malformed)?, 10)
            };
            if digits.starts_with('+') {
                return Err(Error::Malformed);
            }
            u32::from_str_radix(digits, radix)
                .ok()
                .and_then(char::from_u32)
                .filter(|&ch| valid_xml_char(ch))
                .ok_or(Error::Malformed)
        }
    }
}

fn unescape(mut value: &str, xml: bool) -> Result<Cow<'_, str>> {
    let marker = if xml { '&' } else { '\\' };
    if !value.contains(marker) {
        return Ok(Cow::Borrowed(value));
    }
    let mut decoded = String::with_capacity(value.len());
    while let Some((head, tail)) = value.split_once(marker) {
        decoded.push_str(head);
        if xml {
            let (name, rest) = tail.split_once(';').ok_or(Error::Malformed)?;
            decoded.push(entity(name)?);
            value = rest;
        } else {
            let ch = tail.chars().next().ok_or(Error::Malformed)?;
            if !matches!(ch, '\\' | '"' | '\'') {
                decoded.push('\\');
            }
            decoded.push(ch);
            value = &tail[ch.len_utf8()..];
        }
    }
    decoded.push_str(value);
    Ok(Cow::Owned(decoded))
}

/// A forward-only cursor. The caller supplies the entire element grammar, so input
/// cannot grow a stack, instantiate a DTD or trigger recursive entity expansion.
struct Cursor<'a> {
    rest: &'a str,
    xml: bool,
}

impl<'a> Cursor<'a> {
    fn eat(&mut self, token: &str) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, token: &str) -> Result<()> {
        if self.eat(token) {
            Ok(())
        } else {
            Err(Error::Malformed)
        }
    }
    fn spaces(&mut self) -> bool {
        let old = self.rest.len();
        self.rest = self.rest.trim_start_matches(SPACE);
        old != self.rest.len()
    }
    fn skip(&mut self) -> Result<()> {
        loop {
            self.spaces();
            if !self.xml || !self.eat("<!--") {
                return Ok(());
            }
            let (comment, rest) = self.rest.split_once("-->").ok_or(Error::Malformed)?;
            if comment.contains("--") || comment.ends_with('-') {
                return Err(Error::Malformed);
            }
            self.rest = rest;
        }
    }
    fn value(&mut self) -> Result<Cow<'a, str>> {
        let Some(quote @ ('"' | '\'')) = self.rest.chars().next() else {
            if self.xml {
                return Err(Error::Malformed);
            }
            let end = self.rest.find(SPACE).unwrap_or(self.rest.len());
            let (raw, rest) = self.rest.split_at(end);
            if raw.is_empty() || raw.len() > MAX_STRING || raw.contains(['"', '\'', '=']) {
                return Err(Error::Malformed);
            }
            self.rest = rest;
            return Ok(Cow::Borrowed(raw));
        };
        let input = &self.rest[1..];
        let mut escaped = false;
        for (i, ch) in input.char_indices() {
            if i > MAX_STRING {
                return Err(Error::Limit("attribute"));
            }
            if self.xml && ch == '<' {
                return Err(Error::Malformed);
            }
            if ch == quote && !escaped {
                self.rest = &input[i + 1..];
                return unescape(&input[..i], self.xml);
            }
            escaped = !self.xml && !escaped && ch == '\\';
        }
        Err(Error::Malformed)
    }
    fn attrs(&mut self, declaration: bool) -> Result<(Fields<'a>, bool)> {
        let mut fields = Fields::default();
        loop {
            let separated = self.spaces();
            if declaration {
                if self.eat("?>") {
                    break;
                }
            } else if self.xml {
                if self.eat("/>") {
                    return Ok((fields, true));
                }
                if self.eat(">") {
                    break;
                }
            } else if self.rest.is_empty() {
                break;
            }
            if !separated || fields.0.len() >= 32 {
                return Err(Error::Malformed);
            }
            let len = self
                .rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            if !(1..=64).contains(&len) || self.rest.as_bytes()[0].is_ascii_digit() {
                return Err(Error::Malformed);
            }
            let key = &self.rest[..len];
            self.rest = &self.rest[len..];
            if fields.get(key).is_some() {
                return Err(Error::Duplicate("attribute"));
            }
            self.spaces();
            self.expect("=")?;
            self.spaces();
            fields.0.push((key, self.value()?));
        }
        Ok((fields, false))
    }
    fn open(&mut self, tag: &'static str) -> Result<(Fields<'a>, bool)> {
        self.skip()?;
        if self.xml {
            self.expect("<")?;
            self.expect(tag)?;
            self.attrs(false)
        } else {
            let (line, rest) = self.rest.split_once('\n').unwrap_or((self.rest, ""));
            self.rest = rest;
            let mut row = Cursor {
                rest: line.trim_end_matches('\r'),
                xml: false,
            };
            row.expect(tag)?;
            row.attrs(false)
        }
    }
    fn close(&mut self, tag: &str) -> Result<()> {
        if self.xml {
            self.skip()?;
            self.expect("</")?;
            self.expect(tag)?;
            self.spaces();
            self.expect(">")?;
        }
        Ok(())
    }
    fn leaf(&mut self, tag: &'static str) -> Result<Fields<'a>> {
        let (fields, empty) = self.open(tag)?;
        if !empty {
            self.close(tag)?;
        }
        Ok(fields)
    }
    fn records(
        &mut self,
        group: &'static str,
        row: &'static str,
        limit: usize,
        mut read: impl FnMut(Fields<'a>) -> Result<()>,
    ) -> Result<()> {
        let (fields, empty) = self.open(group)?;
        let count = fields.number::<usize>("count")?;
        if count > limit {
            return Err(Error::Limit(group));
        }
        if empty && count != 0 {
            return Err(Error::Count);
        }
        for _ in 0..count {
            read(self.leaf(row)?)?;
        }
        if !empty {
            self.close(group)?;
        }
        Ok(())
    }
}

pub(super) fn parse(input: &str) -> Result<BitmapFontMetrics> {
    let xml = input.trim_start_matches(SPACE).starts_with('<');
    let mut source = Cursor { rest: input, xml };
    if xml {
        if !input.chars().all(valid_xml_char) {
            return Err(Error::Malformed);
        }
        if source.eat("<?xml") {
            let (decl, _) = source.attrs(true)?;
            if decl.0.first().map(|(k, _)| *k) != Some("version")
                || decl.required("version")? != "1.0"
                || decl
                    .get("encoding")
                    .is_some_and(|v| !v.eq_ignore_ascii_case("utf-8"))
                || decl
                    .get("standalone")
                    .is_some_and(|v| !matches!(v, "yes" | "no"))
                || decl
                    .0
                    .iter()
                    .any(|(k, _)| !matches!(*k, "version" | "encoding" | "standalone"))
            {
                return Err(Error::Malformed);
            }
        }
        let (root, empty) = source.open("font")?;
        if empty || !root.0.is_empty() {
            return Err(Error::Malformed);
        }
    } else if input.contains('\0') {
        return Err(Error::Malformed);
    }
    let info = source.leaf("info")?;
    match info.get("unicode") {
        Some("0") => return Err(Error::UnsupportedEncoding),
        Some("1") | None => {}
        Some(_) => return Err(Error::Field("unicode")),
    }
    if info
        .get("charset")
        .is_some_and(|name| !name.is_empty() && !name.eq_ignore_ascii_case("unicode"))
    {
        return Err(Error::UnsupportedEncoding);
    }
    let common = source.leaf("common")?;
    let count = common.number("pages")?;
    let mut metrics = BitmapFontMetrics::new(Header {
        face: info.required("face")?,
        size: info.number("size")?,
        line_height: common.number("lineHeight")?,
        baseline: common.number("base")?,
        width: common.number("scaleW")?,
        height: common.number("scaleH")?,
        pages: count,
        packed: match common.get("packed").unwrap_or("0") {
            "0" => false,
            "1" => true,
            _ => return Err(Error::Field("packed")),
        },
        channels: [
            common.channel("alphaChnl")?,
            common.channel("redChnl")?,
            common.channel("greenChnl")?,
            common.channel("blueChnl")?,
        ],
    })?;
    if xml {
        let (pages, empty) = source.open("pages")?;
        if empty || !pages.0.is_empty() {
            return Err(Error::Malformed);
        }
    }
    for _ in 0..count {
        let page = source.leaf("page")?;
        metrics.page(page.number("id")?, page.required("file")?, count)?;
    }
    source.close("pages")?;
    source.records("chars", "char", MAX_GLYPHS, |row| {
        metrics.glyph(BmFontGlyph {
            id: match row.required("id")? {
                "-1" => u32::MAX,
                _ => u32::try_from(row.number::<i32>("id")?).map_err(|_| Error::Field("id"))?,
            },
            x: row.number("x")?,
            y: row.number("y")?,
            width: row.number("width")?,
            height: row.number("height")?,
            xoffset: row.number("xoffset")?,
            yoffset: row.number("yoffset")?,
            xadvance: row.number("xadvance")?,
            page: row.number("page")?,
            chnl: row.number("chnl")?,
        })
    })?;
    source.skip()?;
    if !(source.rest.is_empty() || xml && source.rest.starts_with("</")) {
        source.records("kernings", "kerning", MAX_KERNINGS, |row| {
            metrics.kerning(
                row.number("first")?,
                row.number("second")?,
                row.number("amount")?,
            )
        })?;
    }
    source.close("font")?;
    source.skip()?;
    if !source.rest.is_empty() {
        return Err(Error::Malformed);
    }
    Ok(metrics)
}
