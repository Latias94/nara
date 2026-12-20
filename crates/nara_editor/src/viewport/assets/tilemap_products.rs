//! Product-kind 2D tileset preview adapter supporting native `.tileset.ron`,
//! Tiled (`.tmj` / `.tiled.json`), and LDtk (`.ldtk` / `.ldtk.json`) sources.
//!
//! Dispatches strictly via `nara_asset::authoring_importer_primary_kind` and applies
//! the same bounds, grid validation, and scoped relative image path rules as Cook.

use std::collections::BTreeMap;

use nara_asset::{
    AssetPath, AssetPathScope, AssetRecord, AssetSourceKind, LDTK_IMPORTER, NpakEntryKind,
    ProjectAssetDatabase, TILED_IMPORTER, TILESET_IMPORTER, authoring_importer_primary_kind,
    image::SamplerDescriptor,
    tilemap::{
        MAX_TILESET_SOURCE_BYTES, MAX_TILESET_TILES, TileAtlasLayout, TileDefinition, TileSetAsset,
    },
};
use nara_core::{
    AssetId, Vec2,
    vfs::{DirAssetSource, VfsPath},
};

use super::read_bytes;
use crate::viewport::ViewportError;

const MAX_JSON_ELEMENTS: usize = 524_288;
const MAX_JSON_DEPTH: u8 = 48;
const MAX_JSON_KEY_BYTES: usize = 4_096;
const MAX_CELLS: usize = 262_144;
const MAX_SIDE: u32 = 16_384;

pub(super) fn load_tileset_product(
    source: &DirAssetSource,
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    id: AssetId,
) -> Result<TileSetAsset, ViewportError> {
    let record = database
        .record_for_stable_id(id)
        .ok_or_else(|| ViewportError::Tilemap(format!("tileset asset {id} is not registered")))?;
    let importer = record_importer(record);
    if authoring_importer_primary_kind(importer) != Some(NpakEntryKind::TileSet) {
        return Err(ViewportError::Tilemap(format!(
            "asset {id} at '{}' uses importer '{importer}', which does not produce a TileSet product",
            record.path()
        )));
    }
    let path = record.path();
    let bytes = read_bytes(source, path, MAX_TILESET_SOURCE_BYTES as u64, |error| {
        ViewportError::ReadMaterial {
            path: path.to_string(),
            source: error,
        }
    })?;
    match importer {
        TILESET_IMPORTER => {
            let text = std::str::from_utf8(&bytes).map_err(|error| {
                ViewportError::Tilemap(format!("{path}: invalid UTF-8 in tileset source: {error}"))
            })?;
            TileSetAsset::from_ron(text)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))
        }
        TILED_IMPORTER => {
            let parsed = parse_tiled_tileset(&bytes)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))?;
            let image_id = resolve_scoped_image_id(database, scope, path, &parsed.image)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))?;
            parsed
                .grid
                .into_tileset_asset(image_id)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))
        }
        LDTK_IMPORTER => {
            let parsed = parse_ldtk_tileset(&bytes)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))?;
            let image_id = resolve_scoped_image_id(database, scope, path, &parsed.image)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))?;
            parsed
                .grid
                .into_tileset_asset(image_id)
                .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))
        }
        _ => Err(ViewportError::Tilemap(format!(
            "{path}: unsupported TileSet importer '{importer}' for 2D preview"
        ))),
    }
}

fn record_importer(record: &AssetRecord) -> &str {
    if let Some(meta) = record.meta() {
        return meta.importer();
    }
    match record.source_kind() {
        AssetSourceKind::Image => nara_asset::IMAGE_IMPORTER,
        AssetSourceKind::Audio => nara_asset::AUDIO_IMPORTER,
        AssetSourceKind::Font => nara_asset::FONT_IMPORTER,
        AssetSourceKind::Scene => nara_asset::SCENE_IMPORTER,
        AssetSourceKind::Prefab => nara_asset::PREFAB_IMPORTER,
        AssetSourceKind::Other(importer) => importer.as_str(),
        AssetSourceKind::Unknown => "",
    }
}

fn resolve_scoped_image_id(
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    entry_path: &nara_asset::AssetSourcePath,
    relative_image: &str,
) -> Result<AssetId, String> {
    let invalid = || format!("invalid or out-of-root image path '{relative_image}'");
    let entry = scope
        .relative_path(entry_path)
        .ok_or_else(|| format!("tileset source '{entry_path}' is outside the asset root"))?;
    let parent = entry.rsplit_once('/').map_or("", |(parent, _)| parent);
    let mut parts: Vec<&str> = parent.split_terminator('/').collect();
    for part in relative_image.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop().ok_or_else(invalid)?;
            }
            _ => {
                VfsPath::new(part).map_err(|_| invalid())?;
                parts.push(part);
            }
        }
    }
    let relative = AssetPath::new(parts.join("/")).map_err(|_| invalid())?;
    let scoped = scope.resolve(&relative);
    let record = database
        .record_for_path(&scoped)
        .ok_or_else(|| format!("referenced tileset image '{scoped}' is not registered"))?;
    if record.source_kind() != &AssetSourceKind::Image {
        return Err(format!(
            "expected image at '{scoped}', found {}",
            record.source_kind()
        ));
    }
    Ok(record.stable_id())
}

struct ParsedTileset {
    image: String,
    grid: TilesetGrid,
}

#[derive(Clone, Copy)]
struct TilesetGrid {
    tile_size: [u32; 2],
    columns: u32,
    rows: u32,
    tile_count: u32,
    margin: u32,
    spacing: u32,
}

impl TilesetGrid {
    fn layout(self) -> Result<TileAtlasLayout, String> {
        let [w, h] = self.tile_size;
        check_dimensions(w, h)?;
        check_dimensions(self.columns, self.rows)?;
        if self.margin > MAX_SIDE
            || self.spacing > MAX_SIDE
            || self.tile_count == 0
            || self.tile_count as usize > MAX_TILESET_TILES
            || self.tile_count > self.columns.saturating_mul(self.rows)
        {
            return Err("invalid tileset geometry or tile count".into());
        }
        TileAtlasLayout::new(Vec2::new(w as f32, h as f32), self.columns, self.rows)
            .and_then(|layout| layout.try_with_margin(Vec2::splat(self.margin as f32)))
            .and_then(|layout| layout.try_with_spacing(Vec2::splat(self.spacing as f32)))
            .filter(|layout| layout.atlas_size().max_element() <= MAX_SIDE as f32)
            .ok_or_else(|| "invalid or oversized tile atlas".into())
    }

    fn into_tileset_asset(self, image: AssetId) -> Result<TileSetAsset, String> {
        let layout = self.layout()?;
        Ok(TileSetAsset {
            image,
            layout,
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            tiles: vec![TileDefinition::default(); self.tile_count as usize],
            terrains: Vec::new(),
            rules: Vec::new(),
        })
    }
}

fn check_dimensions(width: u32, height: u32) -> Result<(), String> {
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err("dimensions outside 1..=16384".into());
    }
    Ok(())
}

fn check_cells(width: u32, height: u32) -> Result<usize, String> {
    check_dimensions(width, height)?;
    let total = u64::from(width) * u64::from(height);
    if total > MAX_CELLS as u64 {
        return Err("layer exceeds cell budget".into());
    }
    Ok(total as usize)
}

fn parse_tiled_tileset(bytes: &[u8]) -> Result<ParsedTileset, String> {
    let root = parse_json(bytes)?;
    let obj = root
        .as_object()
        .ok_or_else(|| "Tiled map root must be a JSON object".to_owned())?;
    let orientation = require_str(obj, "orientation")?;
    let infinite = optional_bool(obj, "infinite")?.unwrap_or(false);
    if orientation != "orthogonal" || infinite {
        return Err("expected a finite orthogonal Tiled map".into());
    }
    let width = require_u32(obj, "width")?;
    let height = require_u32(obj, "height")?;
    check_cells(width, height)?;
    let tile_width = require_u32(obj, "tilewidth")?;
    let tile_height = require_u32(obj, "tileheight")?;
    check_dimensions(tile_width, tile_height)?;
    let _layers = obj
        .get("layers")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "missing Tiled layers array".to_owned())?;
    let tilesets = obj
        .get("tilesets")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "missing Tiled tilesets array".to_owned())?;
    let [tileset_val] = tilesets else {
        return Err("Tiled preview requires one embedded atlas tileset".into());
    };
    let ts = tileset_val
        .as_object()
        .ok_or_else(|| "Tiled tileset entry must be an object".to_owned())?;
    let first_gid = require_u32(ts, "firstgid")?;
    let _name = require_str(ts, "name")?;
    let image = ts
        .get("image")
        .and_then(JsonValue::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "missing Tiled tileset image".to_owned())?
        .to_owned();
    let ts_tile_w = require_u32(ts, "tilewidth")?;
    let ts_tile_h = require_u32(ts, "tileheight")?;
    let columns = require_u32(ts, "columns")?;
    let tile_count = require_u32(ts, "tilecount")?;
    let margin = optional_u32(ts, "margin")?.unwrap_or(0);
    let spacing = optional_u32(ts, "spacing")?.unwrap_or(0);
    let image_width = optional_u32(ts, "imagewidth")?;
    let image_height = optional_u32(ts, "imageheight")?;

    if columns == 0 || !(1..=0x0fff_ffff).contains(&first_gid) {
        return Err("invalid Tiled tileset columns or firstgid".into());
    }
    let grid = TilesetGrid {
        tile_size: [ts_tile_w, ts_tile_h],
        columns,
        rows: tile_count.div_ceil(columns),
        tile_count,
        margin,
        spacing,
    };
    let atlas_size = grid.layout()?.atlas_size();
    if image_width.is_some_and(|w| w != atlas_size.x as u32)
        || image_height.is_some_and(|h| h != atlas_size.y as u32)
    {
        return Err("Tiled image dimensions do not match tileset grid".into());
    }
    if first_gid
        .checked_add(tile_count)
        .is_none_or(|next| next > 0x1000_0000)
    {
        return Err("Tiled tileset GID range overflow".into());
    }
    Ok(ParsedTileset { image, grid })
}

fn parse_ldtk_tileset(bytes: &[u8]) -> Result<ParsedTileset, String> {
    let root = parse_json(bytes)?;
    let obj = root
        .as_object()
        .ok_or_else(|| "LDtk project root must be a JSON object".to_owned())?;
    let defs = obj
        .get("defs")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing LDtk defs object".to_owned())?;
    let _levels = obj
        .get("levels")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "missing LDtk levels array".to_owned())?;
    let tilesets = defs
        .get("tilesets")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "missing LDtk defs.tilesets array".to_owned())?;
    let [tileset_val] = tilesets else {
        return Err("LDtk preview requires one atlas tileset".into());
    };
    let ts = tileset_val
        .as_object()
        .ok_or_else(|| "LDtk tileset entry must be an object".to_owned())?;
    let _uid = require_u32(ts, "uid")?;
    let _identifier = require_str(ts, "identifier")?;
    let image = ts
        .get("relPath")
        .and_then(JsonValue::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "missing LDtk tileset relPath".to_owned())?
        .to_owned();
    let tile_grid_size = require_u32(ts, "tileGridSize")?;
    let px_wid = require_u32(ts, "pxWid")?;
    let px_hei = require_u32(ts, "pxHei")?;
    let padding = optional_u32(ts, "padding")?.unwrap_or(0);
    let spacing = optional_u32(ts, "spacing")?.unwrap_or(0);

    check_dimensions(px_wid, px_hei)?;
    check_dimensions(tile_grid_size, tile_grid_size)?;
    if padding > MAX_SIDE || spacing > MAX_SIDE {
        return Err("invalid LDtk tileset padding or spacing".into());
    }
    let axis = |size: u32| {
        size.saturating_sub(2 * padding).saturating_add(spacing) / (tile_grid_size + spacing)
    };
    let columns = axis(px_wid);
    let rows = axis(px_hei);
    let tile_count = columns
        .checked_mul(rows)
        .ok_or_else(|| "LDtk tileset count overflow".to_owned())?;
    let grid = TilesetGrid {
        tile_size: [tile_grid_size; 2],
        columns,
        rows,
        tile_count,
        margin: padding,
        spacing,
    };
    let atlas_size = grid.layout()?.atlas_size();
    if atlas_size.x as u32 != px_wid || atlas_size.y as u32 != px_hei {
        return Err("LDtk image dimensions do not match tileset grid".into());
    }
    Ok(ParsedTileset { image, grid })
}

// ---------------------------------------------------------------------------
// Bounded RFC 8259 JSON parser (zero unsafe, zero external crates).
// Validates the full document against depth and element budgets.
// ---------------------------------------------------------------------------

enum JsonValue {
    Null,
    Bool(bool),
    Uint(u64),
    Number,
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn as_u32(&self) -> Option<u32> {
        match self {
            Self::Uint(value) => u32::try_from(*value).ok(),
            _ => None,
        }
    }
}

fn require_str<'a>(obj: &'a BTreeMap<String, JsonValue>, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| format!("missing or non-string JSON field '{key}'"))
}

fn require_u32(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<u32, String> {
    obj.get(key)
        .and_then(JsonValue::as_u32)
        .ok_or_else(|| format!("missing or invalid integer JSON field '{key}'"))
}

fn optional_u32(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<Option<u32>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => value
            .as_u32()
            .map(Some)
            .ok_or_else(|| format!("invalid integer JSON field '{key}'")),
    }
}

fn optional_bool(obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("invalid boolean JSON field '{key}'")),
    }
}

fn parse_json(bytes: &[u8]) -> Result<JsonValue, String> {
    if bytes.len() > MAX_TILESET_SOURCE_BYTES {
        return Err(format!(
            "JSON source exceeds {MAX_TILESET_SOURCE_BYTES} bytes"
        ));
    }
    let text =
        std::str::from_utf8(bytes).map_err(|error| format!("invalid UTF-8 JSON: {error}"))?;
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
        remaining: MAX_JSON_ELEMENTS,
    };
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("unexpected trailing characters in JSON".into());
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    remaining: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn consume_budget(&mut self, depth: u8) -> Result<(), String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting limit exceeded".into());
        }
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| "JSON element budget exceeded".to_owned())?;
        Ok(())
    }

    fn parse_value(&mut self, depth: u8) -> Result<JsonValue, String> {
        self.consume_budget(depth)?;
        self.skip_ws();
        match self
            .peek()
            .ok_or_else(|| "unexpected end of JSON".to_owned())?
        {
            b'{' => self.parse_object(depth),
            b'[' => self.parse_array(depth),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.expect_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(format!("unexpected JSON token byte 0x{other:02x}")),
        }
    }

    fn expect_literal(&mut self, expected: &[u8], value: JsonValue) -> Result<JsonValue, String> {
        if self
            .bytes
            .get(self.pos..self.pos + expected.len())
            .is_some_and(|slice| slice == expected)
        {
            self.pos += expected.len();
            Ok(value)
        } else {
            Err("invalid JSON literal".into())
        }
    }

    fn parse_object(&mut self, depth: u8) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("expected string key in JSON object".into());
            }
            let key = self.parse_string()?;
            if key.len() > MAX_JSON_KEY_BYTES {
                return Err("JSON object key limit exceeded".into());
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':' after JSON object key".into());
            }
            self.pos += 1;
            let value = self.parse_value(depth + 1)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err("expected ',' or '}' in JSON object".into()),
            }
        }
    }

    fn parse_array(&mut self, depth: u8) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            if items.len() >= MAX_CELLS {
                return Err("JSON array length limit exceeded".into());
            }
            let value = self.parse_value(depth + 1)?;
            items.push(value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err("expected ',' or ']' in JSON array".into()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'"' {
                out.push_str(
                    std::str::from_utf8(&self.bytes[chunk_start..self.pos])
                        .map_err(|_| "invalid UTF-8 in JSON string".to_owned())?,
                );
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err("unescaped control character in JSON string".into());
            }
            if b == b'\\' {
                out.push_str(
                    std::str::from_utf8(&self.bytes[chunk_start..self.pos])
                        .map_err(|_| "invalid UTF-8 in JSON string".to_owned())?,
                );
                self.pos += 1;
                let esc = self
                    .peek()
                    .ok_or_else(|| "unterminated JSON escape sequence".to_owned())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u".as_slice()) {
                                return Err("unpaired high surrogate in JSON string".into());
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate in JSON string".into());
                            }
                            let combined = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            char::from_u32(combined)
                                .ok_or_else(|| "invalid unicode scalar in JSON string".to_owned())?
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err("unexpected low surrogate in JSON string".into());
                        } else {
                            char::from_u32(u32::from(code))
                                .ok_or_else(|| "invalid unicode scalar in JSON string".to_owned())?
                        };
                        out.push(ch);
                    }
                    _ => return Err("invalid escape sequence in JSON string".into()),
                }
                chunk_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "truncated \\u escape in JSON string".to_owned())?;
        self.pos += 4;
        let text = std::str::from_utf8(slice).map_err(|_| "invalid hex escape".to_owned())?;
        u16::from_str_radix(text, 16).map_err(|_| "invalid hex digits in \\u escape".to_owned())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        let negative = self.peek() == Some(b'-');
        if negative {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number".into()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err("missing fractional digits in JSON number".into());
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err("missing exponent digits in JSON number".into());
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if !negative && !is_float {
            let text = std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| "invalid UTF-8 number".to_owned())?;
            if let Ok(value) = text.parse::<u64>() {
                return Ok(JsonValue::Uint(value));
            }
        }
        Ok(JsonValue::Number)
    }
}
