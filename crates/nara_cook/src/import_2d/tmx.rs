//! Streaming TMX reader. XML and JSON share the same validated map conversion.
use super::{
    Import2dError, Invalid, MAX_CELLS, MAX_ELEMENTS, MAX_SOURCE_BYTES, cells, resolve_image_path,
    tiled::*,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use quick_xml::{Reader, XmlVersion, events::Event};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    str::FromStr,
};

type Parsed<T> = Result<T, Import2dError>;
struct Limits {
    bytes: usize,
    elements: usize,
    attributes: usize,
    cells: usize,
    points: usize,
    // A long TSX directory can be replicated in every file property.
    resolved_path_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: MAX_SOURCE_BYTES,
            elements: MAX_ELEMENTS,
            attributes: MAX_ELEMENTS,
            cells: MAX_ELEMENTS,
            points: MAX_CELLS,
            resolved_path_bytes: MAX_SOURCE_BYTES,
        }
    }
}

fn charge(remaining: &mut usize, n: usize) -> Parsed<()> {
    *remaining = remaining
        .checked_sub(n)
        .ok_or(Invalid("Tiled XML budget exceeded"))?;
    Ok(())
}
struct Xml<'a, 'b> {
    reader: Reader<&'a [u8]>,
    limits: &'b mut Limits,
    depth: usize,
    started: bool,
}
struct Start {
    name: String,
    attrs: BTreeMap<String, String>,
}
impl Start {
    fn get(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).map(String::as_str)
    }
    fn value<T: FromStr>(&self, key: &str) -> Parsed<T> {
        self.opt(key)?.ok_or(Invalid("missing Tiled XML attribute"))
    }
    fn opt<T: FromStr>(&self, key: &str) -> Parsed<Option<T>> {
        self.get(key).map(number).transpose()
    }
    fn flag(&self, key: &str, default: bool) -> Parsed<bool> {
        match self.get(key) {
            Some("true" | "1") => Ok(true),
            Some("false" | "0") => Ok(false),
            None => Ok(default),
            _ => Err(Invalid("invalid Tiled boolean")),
        }
    }
    fn name(&self) -> String {
        self.get("name").unwrap_or_default().to_owned()
    }
}
fn number<T: FromStr>(value: &str) -> Parsed<T> {
    value
        .parse()
        .map_err(|_| Invalid("invalid Tiled XML value"))
}
fn utf8(bytes: &[u8]) -> Parsed<&str> {
    std::str::from_utf8(bytes).map_err(|_| Invalid("invalid XML UTF-8"))
}

impl<'a, 'b> Xml<'a, 'b> {
    fn new(bytes: &'a [u8], limits: &'b mut Limits) -> Parsed<Self> {
        limits.bytes = limits
            .bytes
            .checked_sub(bytes.len())
            .ok_or(Import2dError::SourceTooLarge)?;
        let mut reader = Reader::from_str(utf8(bytes)?);
        reader.config_mut().expand_empty_elements = true;
        reader.config_mut().check_comments = true;
        Ok(Self {
            reader,
            limits,
            depth: 0,
            started: false,
        })
    }
    // Return a child start, or consume this element's matching end. Text never
    // crosses element boundaries. Even skipped extensions pass through here.
    fn next(&mut self, text: &mut String) -> Parsed<Option<Start>> {
        loop {
            match self.reader.read_event()? {
                Event::Start(s) => {
                    charge(&mut self.limits.elements, 1)?;
                    self.depth += 1;
                    if self.depth > 32 {
                        return Err(Invalid("Tiled XML nesting limit"));
                    }
                    self.started = true;
                    let mut attrs = BTreeMap::new();
                    for item in s.attributes() {
                        if attrs.len() >= 64 {
                            return Err(Invalid("too many XML attributes"));
                        }
                        charge(&mut self.limits.attributes, 1)?;
                        let a = item.map_err(|_| Invalid("invalid XML attribute"))?;
                        attrs.insert(
                            a.key.as_ref().to_owned(),
                            a.normalized_value(XmlVersion::Implicit1_0)?.into_owned(),
                        );
                    }
                    return Ok(Some(Start {
                        name: s.name().as_ref().to_owned(),
                        attrs,
                    }));
                }
                Event::End(_) => {
                    self.depth = self
                        .depth
                        .checked_sub(1)
                        .ok_or(Invalid("unexpected XML end"))?;
                    return Ok(None);
                }
                Event::Eof if self.depth == 0 => return Ok(None),
                Event::Text(t) => text.push_str(t.as_ref()),
                Event::CData(t) if self.depth > 0 => text.push_str(t.as_ref()),
                Event::GeneralRef(r) if self.depth > 0 => {
                    if let Some(c) = r.resolve_char_ref()? {
                        text.push(c);
                    } else {
                        text.push_str(
                            quick_xml::escape::resolve_xml_entity(r.as_ref())
                                .ok_or(Invalid("unknown XML entity"))?,
                        );
                    }
                }
                Event::Decl(_) if !self.started => {
                    self.started = true;
                }
                Event::Comment(_) => (),
                Event::DocType(_) => return Err(Invalid("Tiled XML forbids DTDs")),
                _ => return Err(Invalid("unexpected or truncated Tiled XML")),
            }
        }
    }
    fn child(&mut self) -> Parsed<Option<Start>> {
        let mut text = String::new();
        let result = self.next(&mut text)?;
        if !text.trim().is_empty() {
            return Err(Invalid("unexpected XML text"));
        }
        Ok(result)
    }
    fn root(&mut self, name: &str) -> Parsed<Start> {
        self.child()?
            .filter(|tag| tag.name == name)
            .ok_or(Invalid("unexpected XML root"))
    }
    fn end(&mut self) -> Parsed<()> {
        if self.child()?.is_some() {
            return Err(Invalid("unexpected XML child"));
        }
        Ok(())
    }
    fn skip(&mut self) -> Parsed<()> {
        let depth = self.depth;
        while self.depth >= depth {
            self.next(&mut String::new())?;
        }
        Ok(())
    }
    fn properties(&mut self, props: &mut TiledProperties) -> Parsed<()> {
        while let Some(p) = self.child()? {
            if p.name != "property" || props.len() >= 1024 {
                return Err(Invalid("invalid Tiled properties"));
            }
            let mut text = String::new();
            if self.next(&mut text)?.is_some() {
                return Err(Invalid("nested Tiled property"));
            }
            let value = p.get("value").unwrap_or(&text);
            let property = match p.get("type").unwrap_or("string") {
                "string" => TiledPropertyValue::String(value.to_owned()),
                "file" => TiledPropertyValue::File(value.to_owned()),
                "color" => TiledPropertyValue::Color(value.to_owned()),
                "bool" => TiledPropertyValue::Bool(number(value)?),
                "int" => TiledPropertyValue::Int(number(value)?),
                "object" => TiledPropertyValue::Object(number(value)?),
                "float" => {
                    let n: f64 = number(value)?;
                    if !n.is_finite() {
                        return Err(Invalid("non-finite Tiled property"));
                    }
                    TiledPropertyValue::Float(n)
                }
                _ => return Err(Invalid("unsupported Tiled property")),
            };
            if p.name().is_empty() || props.insert(p.name(), property).is_some() {
                return Err(Invalid("empty or duplicate Tiled property"));
            }
        }
        Ok(())
    }
    fn object(&mut self, s: Start) -> Parsed<TiledObject> {
        let mut o = TiledObject {
            id: s.value("id")?,
            name: s.name(),
            object_type: s.opt("type")?.unwrap_or_default(),
            class: s.opt("class")?.unwrap_or_default(),
            x: s.value("x")?,
            y: s.value("y")?,
            width: s.opt("width")?.unwrap_or_default(),
            height: s.opt("height")?.unwrap_or_default(),
            rotation: s.opt("rotation")?.unwrap_or_default(),
            point: false,
            ellipse: false,
            visible: s.flag("visible", true)?,
            tile: s.opt::<u32>("gid")?.map(TiledTile::from),
            properties: BTreeMap::new(),
            polygon: None,
            polyline: None,
        };
        while let Some(tag) = self.child()? {
            match tag.name.as_str() {
                "properties" => {
                    self.properties(&mut o.properties)?;
                    continue;
                }
                "ellipse" => o.ellipse = true,
                "point" => o.point = true,
                "polygon" | "polyline" => {
                    let mut points = Vec::new();
                    for pair in tag
                        .get("points")
                        .unwrap_or_default()
                        .split_ascii_whitespace()
                    {
                        charge(&mut self.limits.points, 1)?;
                        let (x, y) = pair.split_once(',').ok_or(Invalid("invalid Tiled point"))?;
                        points.push([number(x)?, number(y)?]);
                    }
                    let slot = if tag.name == "polygon" {
                        &mut o.polygon
                    } else {
                        &mut o.polyline
                    };
                    if slot.replace(points).is_some() {
                        return Err(Invalid("duplicate Tiled shape"));
                    }
                }
                _ => return Err(Invalid("unsupported Tiled object shape")),
            }
            self.end()?;
        }
        Ok(o)
    }
    fn wangsets(&mut self) -> Parsed<Vec<TiledWangSet>> {
        let mut sets = Vec::new();
        while let Some(s) = self.child()? {
            if s.name != "wangset" {
                return Err(Invalid("invalid Wang set"));
            }
            let mut set = TiledWangSet {
                name: s.name(),
                kind: s.opt("type")?.unwrap_or_default(),
                tile: s.opt("tile")?,
                colors: vec![],
                wang_tiles: vec![],
            };
            while let Some(tag) = self.child()? {
                match tag.name.as_str() {
                    "wangcolor" => set.colors.push(TiledWangColor {
                        name: tag.name(),
                        color: tag.value("color")?,
                        tile: tag.opt("tile")?,
                        probability: tag.opt("probability")?,
                    }),
                    "wangtile" => {
                        let mut ids = tag.get("wangid").unwrap_or_default().split(',');
                        let mut wang_id = [0; 8];
                        for id in &mut wang_id {
                            *id = number(ids.next().unwrap_or_default().trim())?;
                        }
                        if ids.next().is_some() {
                            return Err(Invalid("invalid Wang ID length"));
                        }
                        set.wang_tiles.push(TiledWangTile {
                            probability: None,
                            tile_id: tag.value("tileid")?,
                            wang_id,
                        });
                    }
                    "properties" => (),
                    _ => return Err(Invalid("unsupported Wang descriptor")),
                }
                self.skip()?;
            }
            sets.push(set);
        }
        Ok(sets)
    }
    fn tileset(&mut self, s: Start, firstgid: u32) -> Parsed<Tileset> {
        if s.get("source").is_some() {
            return Err(Invalid("cyclic or nested TSX reference"));
        }
        let mut set = Tileset {
            firstgid,
            objectalignment: s.opt("objectalignment")?,
            name: s.name(),
            image: None,
            tilewidth: s.value("tilewidth")?,
            tileheight: s.value("tileheight")?,
            columns: s.value("columns")?,
            tilecount: s.value("tilecount")?,
            imagewidth: None,
            imageheight: None,
            margin: s.opt("margin")?.unwrap_or_default(),
            spacing: s.opt("spacing")?.unwrap_or_default(),
            tiles: vec![],
            wangsets: vec![],
            properties: BTreeMap::new(),
        };
        while let Some(tag) = self.child()? {
            match tag.name.as_str() {
                "image" => {
                    if set.image.replace(tag.value("source")?).is_some() {
                        return Err(Invalid("duplicate TSX image"));
                    }
                    set.imagewidth = tag.opt("width")?;
                    set.imageheight = tag.opt("height")?;
                    self.end()?;
                }
                "properties" => self.properties(&mut set.properties)?,
                "wangsets" => set.wangsets.extend(self.wangsets()?),
                "tile" => {
                    let mut tile = TileMetadata {
                        properties: BTreeMap::new(),
                        probability: tag.opt("probability")?,
                        id: tag.value("id")?,
                        animation: None,
                    };
                    while let Some(child) = self.child()? {
                        if child.name == "properties" {
                            self.properties(&mut tile.properties)?;
                            continue;
                        }
                        if child.name != "animation" {
                            self.skip()?;
                            continue;
                        }
                        let mut frames = Vec::new();
                        while let Some(f) = self.child()? {
                            if f.name != "frame" {
                                return Err(Invalid("invalid Tiled animation"));
                            }
                            frames.push(TiledFrame {
                                tileid: f.value("tileid")?,
                                duration: f.value("duration")?,
                            });
                            self.end()?;
                        }
                        if tile.animation.replace(frames).is_some() {
                            return Err(Invalid("duplicate Tiled animation"));
                        }
                    }
                    set.tiles.push(tile);
                }
                "tileset" => return Err(Invalid("nested TSX reference")),
                _ => self.skip()?,
            }
        }
        Ok(set)
    }
    fn data(&mut self, data: &Start, width: u32, height: u32) -> Parsed<Vec<TiledTile>> {
        let count = cells(width, height)?;
        charge(&mut self.limits.cells, count)?;
        let mut text = String::new();
        let encoding = data.get("encoding");
        let mut tiles = Vec::new();
        while let Some(tag) = self.next(&mut text)? {
            if encoding.is_some() || tag.name != "tile" || tiles.len() >= count {
                return Err(Invalid("unexpected XML tile"));
            }
            tiles.push(TiledTile::from(tag.value::<u32>("gid")?));
            self.end()?;
        }
        let compression = data.get("compression");
        match (encoding, compression) {
            (None, None) if text.trim().is_empty() => (),
            (Some("csv"), None) => {
                for item in text.trim().split_terminator(',') {
                    if tiles.len() >= count {
                        return Err(Invalid("excess CSV tiles"));
                    }
                    tiles.push(TiledTile::from(number::<u32>(item.trim())?));
                }
            }
            (Some("base64"), codec) => {
                text.retain(|ch| !ch.is_ascii_whitespace());
                let bytes = decode(STANDARD.decode(text)?, codec, count * 4)?;
                tiles.extend(
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| TiledTile::from(u32::from_le_bytes(*b))),
                );
            }
            _ => return Err(Invalid("unsupported Tiled data encoding")),
        }
        if tiles.len() != count {
            return Err(Invalid("wrong XML tile count"));
        }
        Ok(tiles)
    }
    fn layer(&mut self, s: Start, map: &Map) -> Parsed<Layer> {
        let mut layer = Layer {
            id: s.opt("id")?,
            kind: if s.name == "layer" {
                "tilelayer".into()
            } else {
                s.name.clone()
            },
            name: s.name(),
            visible: s.flag("visible", true)?,
            opacity: s.opt("opacity")?.unwrap_or(1.0),
            offsetx: s.opt("offsetx")?.unwrap_or_default(),
            offsety: s.opt("offsety")?.unwrap_or_default(),
            width: s.opt("width")?,
            height: s.opt("height")?,
            data: None,
            chunks: None,
            objects: (s.name == "objectgroup").then(Vec::new),
            layers: (s.name == "group").then(Vec::new),
            properties: BTreeMap::new(),
        };
        while let Some(tag) = self.child()? {
            match tag.name.as_str() {
                "properties" => self.properties(&mut layer.properties)?,
                "data" if s.name == "layer" && layer.data.is_none() && layer.chunks.is_none() => {
                    if map.infinite {
                        let mut chunks = Vec::new();
                        while let Some(c) = self.child()? {
                            if c.name != "chunk" {
                                return Err(Invalid("expected XML chunk"));
                            }
                            let width = c.value("width")?;
                            let height = c.value("height")?;
                            chunks.push(TiledTileChunk {
                                x: c.value("x")?,
                                y: c.value("y")?,
                                width,
                                height,
                                tiles: self.data(&tag, width, height)?,
                            });
                        }
                        layer.chunks = Some(chunks);
                    } else {
                        layer.data = Some(self.data(
                            &tag,
                            layer.width.unwrap_or(map.width),
                            layer.height.unwrap_or(map.height),
                        )?);
                    }
                }
                "object" => {
                    let objects = layer
                        .objects
                        .as_mut()
                        .ok_or(Invalid("expected objectgroup"))?;
                    if objects.len() >= 16_384 {
                        return Err(Invalid("too many Tiled objects"));
                    }
                    objects.push(self.object(tag)?);
                }
                "layer" | "objectgroup" | "group" => {
                    let layers = layer.layers.as_mut().ok_or(Invalid("expected group"))?;
                    if layers.len() >= 1024 {
                        return Err(Invalid("too many Tiled layers"));
                    }
                    layers.push(self.layer(tag, map)?);
                }
                _ => return Err(Invalid("unexpected Tiled layer element")),
            }
        }
        Ok(layer)
    }
}

fn bounded_read(reader: &mut dyn Read, length: usize) -> Parsed<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(length as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| Invalid("corrupt Tiled compressed data"))?;
    Ok(out)
}
fn decode(bytes: Vec<u8>, codec: Option<&str>, length: usize) -> Parsed<Vec<u8>> {
    let data = match codec {
        None => bytes,
        Some("zlib") => super::zlib::decode_exact(&bytes, length, "invalid Tiled zlib payload")?,
        Some("gzip") => {
            let mut reader = flate2::bufread::GzDecoder::new(bytes.as_slice());
            let out = bounded_read(&mut reader, length)?;
            if !reader.into_inner().is_empty() {
                return Err(Invalid("trailing Tiled gzip data"));
            }
            out
        }
        Some("zstd") => {
            let mut reader = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(
                bytes.as_slice(),
                MAX_SOURCE_BYTES as u64,
            )
            .map_err(|_| Invalid("invalid Tiled zstd frame"))?;
            let out = bounded_read(&mut reader, length)?;
            let (rest, decoder) = reader.into_parts();
            if !rest.is_empty()
                || (decoder.content_size() != 0 && decoder.content_size() != length as u64)
                || decoder
                    .get_checksum_from_data()
                    .is_some_and(|c| Some(c) != decoder.get_calculated_checksum())
            {
                return Err(Invalid("invalid Tiled zstd payload"));
            }
            out
        }
        _ => return Err(Invalid("unsupported Tiled compression")),
    };
    if data.len() != length {
        return Err(Invalid("wrong Tiled tile byte length"));
    }
    Ok(data)
}

fn relative(entry: &str, path: &str) -> Parsed<String> {
    resolve_image_path(entry, path)
        .map(|p| p.to_string())
        .map_err(|_| Invalid("invalid TSX path"))
}
fn external(bytes: &[u8], path: &str, firstgid: u32, limits: &mut Limits) -> Parsed<Tileset> {
    let mut xml = Xml::new(bytes, limits)?;
    let root = xml.root("tileset")?;
    let mut set = xml.tileset(root, firstgid)?;
    xml.end()?;
    let mut resolve = |value: &mut String| -> Parsed<()> {
        let resolved = relative(path, value)?;
        charge(&mut limits.resolved_path_bytes, resolved.len())?;
        *value = resolved;
        Ok(())
    };
    if let Some(image) = &mut set.image {
        resolve(image)?;
    }
    for (name, value) in &mut set.properties {
        match value {
            TiledPropertyValue::File(v) => resolve(v)?,
            TiledPropertyValue::String(v)
                if matches!(
                    name.as_str(),
                    "normal_map" | "specular_roughness_map" | "mask_map"
                ) =>
            {
                resolve(v)?
            }
            _ => (),
        }
    }
    Ok(set)
}

/// Parse a TMX map. The callback receives normalized map-relative TSX
/// names. Returned tileset images and file properties are also map-relative.
pub fn import_tiled_tmx(
    bytes: &[u8],
    resolve_external: &mut dyn FnMut(&str) -> Result<Vec<u8>, Import2dError>,
) -> Result<ImportedTiledMap, Import2dError> {
    parse_scoped("", bytes, resolve_external)
}

pub(super) fn parse_scoped(
    entry: &str,
    bytes: &[u8],
    resolve_external: &mut dyn FnMut(&str) -> Result<Vec<u8>, Import2dError>,
) -> Result<ImportedTiledMap, Import2dError> {
    let mut limits = Limits::default();
    let mut xml = Xml::new(bytes, &mut limits)?;
    let s = xml.root("map")?;
    let mut map = Map {
        orientation: s.get("orientation").into(),
        staggeraxis: s.get("staggeraxis").map(Into::into),
        staggerindex: s.get("staggerindex").map(Into::into),
        hexsidelength: s
            .opt::<u32>("hexsidelength")
            .map_err(|_| Invalid("Tiled hexsidelength must be a nonnegative integer"))?
            .map(Into::into),
        infinite: s.flag("infinite", false)?,
        width: s.value("width")?,
        height: s.value("height")?,
        tilewidth: s.value("tilewidth")?,
        tileheight: s.value("tileheight")?,
        tilesets: vec![],
        layers: vec![],
        properties: BTreeMap::new(),
    };
    let mut seen = BTreeSet::new();
    while let Some(tag) = xml.child()? {
        match tag.name.as_str() {
            "tileset" if map.tilesets.len() < 1024 => {
                let gid = tag.value("firstgid")?;
                let set = if let Some(path) = tag.get("source") {
                    xml.end()?;
                    let path = relative(entry, path)?;
                    if !seen.insert(path.clone()) {
                        return Err(Invalid("duplicate TSX dependency"));
                    }
                    let mut set = external(&resolve_external(&path)?, &path, gid, xml.limits)?;
                    // Return paths relative to the map, just like embedded definitions.
                    let prefix = "../".repeat(entry.matches('/').count());
                    if let Some(image) = &mut set.image {
                        charge(&mut xml.limits.resolved_path_bytes, prefix.len())?;
                        image.insert_str(0, &prefix);
                    }
                    for (key, value) in &mut set.properties {
                        if matches!(
                            key.as_str(),
                            "normal_map" | "specular_roughness_map" | "mask_map"
                        ) && let TiledPropertyValue::File(v) | TiledPropertyValue::String(v) =
                            value
                        {
                            charge(&mut xml.limits.resolved_path_bytes, prefix.len())?;
                            v.insert_str(0, &prefix);
                        }
                    }
                    set
                } else {
                    xml.tileset(tag, gid)?
                };
                map.tilesets.push(set);
            }
            "layer" | "objectgroup" | "group" if map.layers.len() < 1024 => {
                map.layers.push(xml.layer(tag, &map)?)
            }
            "properties" => xml.properties(&mut map.properties)?,
            "editorsettings" => xml.skip()?,
            _ => return Err(Invalid("unexpected or excessive Tiled map element")),
        }
    }
    xml.end()?;
    finish_map(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsx_path_expansion_charges_every_repeated_directory() {
        let data = br#"<tileset tilewidth="1" tileheight="1" columns="1" tilecount="1">
            <image source="a.png"/><properties>
            <property name="normal_map" type="file" value="b.png"/>
            </properties></tileset>"#;
        let mut limits = Limits {
            resolved_path_bytes: 2 * "art/a.png".len(),
            ..Limits::default()
        };
        external(data, "art/base.tsx", 1, &mut limits).unwrap();
        assert_eq!(limits.resolved_path_bytes, 0);
        assert!(external(data, "art/other.tsx", 2, &mut limits).is_err());
    }
}
