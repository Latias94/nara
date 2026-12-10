//! Reads narrow glTF JSON projections alongside Baozi's typed importer.

use std::{borrow::Cow, str::Chars};

use baozi::Scene;

use crate::{GeometryRepairKind, ModelImportWarning};

pub(super) fn record_ignored_tangents(
    bytes: &[u8],
    scene: &Scene,
    warnings: &mut Vec<ModelImportWarning>,
) {
    if scene.meshes.iter().all(|mesh| {
        mesh.primitives
            .iter()
            .all(|primitive| primitive.normals.is_some())
    }) {
        return;
    }
    let Some(meshes) = gltf_json(bytes).and_then(|json| Json::document(json).member(b"meshes"))
    else {
        return;
    };
    let meshes: Vec<_> = meshes.elements().collect();
    for mesh in &scene.meshes {
        let Some(mesh_ordinal) = mesh.source_index.map(|index| index as usize) else {
            continue;
        };
        let Some(primitives) = meshes
            .get(mesh_ordinal)
            .and_then(|json| json.member(b"primitives"))
        else {
            continue;
        };
        for (primitive, (raw, decoded)) in primitives.elements().zip(&mesh.primitives).enumerate() {
            if decoded.normals.is_none()
                && raw
                    .member(b"attributes")
                    .is_some_and(|attributes| attributes.member(b"TANGENT").is_some())
            {
                warnings.push(ModelImportWarning::GeometryRepair {
                    mesh_ordinal,
                    primitive,
                    kind: GeometryRepairKind::IgnoredTangentsWithoutNormals,
                });
            }
        }
    }
}

pub(super) fn gltf_json(bytes: &[u8]) -> Option<&[u8]> {
    gltf_parts(bytes).map(|(json, _)| json)
}

pub(super) fn gltf_parts(bytes: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    if !bytes.starts_with(b"glTF") {
        return Some((bytes, None));
    }
    if bytes.get(4..8)? != 2_u32.to_le_bytes()
        || u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize != bytes.len()
    {
        return None;
    }
    let mut chunks = bytes.get(12..)?;
    let (tag, json) = glb_chunk(&mut chunks)?;
    if tag != b"JSON" || json.is_empty() {
        return None;
    }
    let mut bin = None;
    let mut second_chunk = true;
    while !chunks.is_empty() {
        match glb_chunk(&mut chunks)? {
            (b"BIN\0", data) if second_chunk => bin = Some(data),
            (b"BIN\0" | b"JSON", _) => return None,
            _ => {}
        }
        second_chunk = false;
    }
    Some((json, bin))
}

fn glb_chunk<'a>(bytes: &mut &'a [u8]) -> Option<(&'a [u8; 4], &'a [u8])> {
    let len = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    if !len.is_multiple_of(4) {
        return None;
    }
    let tag = bytes.get(4..8)?.try_into().ok()?;
    let (data, remaining) = bytes.get(8..)?.split_at_checked(len)?;
    *bytes = remaining;
    Some((tag, data))
}

#[derive(Clone, Copy)]
pub(super) struct Json<'a>(pub(super) &'a [u8]);

impl<'a> Json<'a> {
    pub(super) fn document(bytes: &'a [u8]) -> Self {
        Self(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
    }

    pub(super) fn member(self, name: &[u8]) -> Option<Self> {
        self.members()
            .find_map(|(key, value)| key_matches(key, name).then_some(value))
    }

    pub(super) fn members(self) -> impl Iterator<Item = (&'a [u8], Self)> {
        let mut input = self
            .0
            .trim_ascii_start()
            .strip_prefix(b"{")
            .unwrap_or_default();
        std::iter::from_fn(move || {
            input = input.trim_ascii_start();
            let key = string(&mut input)?;
            input = input.trim_ascii_start().strip_prefix(b":")?;
            let value = value(&mut input)?;
            input = input
                .trim_ascii_start()
                .strip_prefix(b",")
                .unwrap_or_default();
            Some((key, value))
        })
    }

    pub(super) fn index(self) -> Option<usize> {
        let token = std::str::from_utf8(self.0).ok()?;
        let unsigned = token.strip_prefix('-').unwrap_or(token);
        let (significand, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
        let (whole, fraction) = significand.split_once('.').unwrap_or((significand, ""));
        let digits = whole.bytes().chain(fraction.bytes());
        if whole.is_empty() || !digits.clone().all(|digit| digit.is_ascii_digit()) {
            return None;
        }
        let Some(trailing_zeros) = digits.clone().rev().position(|digit| digit != b'0') else {
            return Some(0);
        };
        if token.starts_with('-') {
            return None;
        }
        let significant_len = whole.len() + fraction.len() - trailing_zeros;
        let decimal_point = whole.len().checked_add_signed(exponent.parse().ok()?)?;
        let appended_zeros = decimal_point.checked_sub(significant_len)?;
        digits
            .take(significant_len)
            .chain(std::iter::repeat_n(b'0', appended_zeros))
            .try_fold(0_usize, |sum, digit| {
                sum.checked_mul(10)?.checked_add(usize::from(digit - b'0'))
            })
    }

    pub(super) fn string_value(self) -> Option<Cow<'a, str>> {
        let mut input = self.0;
        let text = std::str::from_utf8(string(&mut input)?).ok()?;
        if !text.contains('\\') {
            return Some(Cow::Borrowed(text));
        }
        let mut decoded = String::new();
        let mut chars = text.chars();
        while let Some(character) = chars.next() {
            let character = if character == '\\' {
                match chars.next()? {
                    'b' => '\u{0008}',
                    'f' => '\u{000c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => unicode_escape(&mut chars)?,
                    character @ ('"' | '\\' | '/') => character,
                    _ => return None,
                }
            } else {
                character
            };
            decoded.push(character);
        }
        Some(Cow::Owned(decoded))
    }

    pub(super) fn elements(self) -> impl Iterator<Item = Self> {
        let mut input = self
            .0
            .trim_ascii_start()
            .strip_prefix(b"[")
            .unwrap_or_default();
        std::iter::from_fn(move || {
            let item = value(&mut input)?;
            input = input.trim_ascii_start().strip_prefix(b",").unwrap_or(input);
            Some(item)
        })
    }

    pub(super) fn is_string_in_array(self, name: &[u8]) -> bool {
        self.elements().any(|element| element.is_string(name))
    }

    pub(super) fn is_string(self, name: &[u8]) -> bool {
        let mut input = self.0;
        string(&mut input).is_some_and(|key| key_matches(key, name))
    }
}

fn unicode_escape(chars: &mut Chars<'_>) -> Option<char> {
    fn code_unit(chars: &mut Chars<'_>) -> Option<u16> {
        (0..4).try_fold(0_u16, |code, _| {
            Some(code * 16 + chars.next()?.to_digit(16)? as u16)
        })
    }

    let first = code_unit(chars)?;
    if !(0xd800..=0xdbff).contains(&first) {
        return char::from_u32(u32::from(first));
    }
    if chars.next()? != '\\' || chars.next()? != 'u' {
        return None;
    }
    char::decode_utf16([first, code_unit(chars)?]).next()?.ok()
}

fn string<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let content = input.strip_prefix(b"\"")?;
    let mut cursor = content;
    loop {
        let (&byte, rest) = cursor.split_first()?;
        match byte {
            b'"' => {
                *input = rest;
                return Some(&content[..content.len() - cursor.len()]);
            }
            b'\\' => cursor = rest.get(1..)?,
            _ => cursor = rest,
        }
    }
}

fn key_matches(mut key: &[u8], name: &[u8]) -> bool {
    if !key.contains(&b'\\') {
        return key == name;
    }
    for &byte in name {
        if let Some(escape) = key.strip_prefix(b"\\u") {
            let Some((digits, rest)) = escape.split_at_checked(4) else {
                return false;
            };
            let decoded = std::str::from_utf8(digits)
                .ok()
                .and_then(|digits| u16::from_str_radix(digits, 16).ok());
            if decoded != Some(u16::from(byte)) {
                return false;
            }
            key = rest;
        } else if let Some(rest) = key.strip_prefix(&[byte]) {
            key = rest;
        } else {
            return false;
        }
    }
    key.is_empty()
}

fn value<'a>(input: &mut &'a [u8]) -> Option<Json<'a>> {
    let start = input.trim_ascii_start();
    *input = start;
    match start.first()? {
        b'"' => {
            string(input)?;
        }
        b'{' | b'[' => {
            let mut depth = 0_usize;
            loop {
                let (&byte, rest) = input.split_first()?;
                match byte {
                    b'"' => {
                        string(input)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                *input = rest;
                if depth == 0 {
                    break;
                }
            }
        }
        _ => {
            let end = start
                .iter()
                .position(|byte| matches!(byte, b',' | b'}' | b']') || byte.is_ascii_whitespace())
                .unwrap_or(start.len());
            if end == 0 {
                return None;
            }
            *input = &start[end..];
        }
    }
    Some(Json(&start[..start.len() - input.len()]))
}
