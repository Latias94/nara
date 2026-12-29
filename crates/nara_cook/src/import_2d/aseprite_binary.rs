//! Aseprite 1.3. Sizes delimit independent readers, including skipped extensions.
use super::{Import2dError, Invalid, aseprite::*, dimensions};
use crate::sprite_atlas::{
    PackedPbrSpriteAtlas, PbrSpriteAtlasInput, SpriteAtlasInput, SpriteAtlasPackConfig,
    pack_source_pages,
};
use nara_sprite_anim::{
    Frame, FrameLayout, MAX_CLIPS, MAX_SPRITE_ANIMATION_SOURCE_BYTES, MAX_TOTAL_FRAMES,
    SpriteAnimationSet, TextureRegion,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    rc::Rc,
    time::Duration,
};

type Parsed<T> = Result<T, Import2dError>;
const MAX_LAYERS: usize = 1024;
const MAX_CELS: usize = 65_536;
const MAX_KEYS: usize = 16_384;
const MAX_PIXELS: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AsepriteLayerRole {
    Albedo,
    Normal,
    Emissive,
    Mask,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsepriteLayerKind {
    Normal,
    Group,
    Tilemap(u32),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsepriteBlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    Difference,
    Exclusion,
    Addition,
    Subtract,
    Divide,
}
#[derive(Debug)]
pub struct AsepriteLayer {
    pub name: String,
    pub kind: AsepriteLayerKind,
    pub flags: u16,
    pub child_level: u16,
    pub blend: AsepriteBlendMode,
    pub opacity: u8,
    pub role: AsepriteLayerRole,
    pub visible: bool,
    pub parent: Option<usize>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AsepriteDataTarget {
    Layer(usize),
    Cel { frame: usize, layer: usize },
    Tag(usize),
    Slice(usize),
}
#[derive(Debug)]
pub struct AsepriteUserData {
    pub text: Option<String>,
    pub color: Option<[u8; 4]>,
}
#[derive(Debug)]
pub struct AsepriteBinaryFrame {
    /// Full-canvas straight-alpha RGBA8. All frames contain the same roles.
    pub images: BTreeMap<AsepriteLayerRole, Vec<u8>>,
    pub timing: Frame,
}
#[derive(Debug)]
pub struct ImportedAsepriteBinary {
    pub size: [u32; 2],
    pub layers: Vec<AsepriteLayer>,
    pub frames: Vec<AsepriteBinaryFrame>,
    pub tags: Vec<AsepriteTag>,
    pub slices: Vec<AsepriteSliceInfo>,
    pub user_data: BTreeMap<AsepriteDataTarget, AsepriteUserData>,
    /// Regions cover each individual canvas until packing.
    pub animation: SpriteAnimationSet,
}
impl ImportedAsepriteBinary {
    /// Pack a single animation page using the albedo crop for every role. Mask
    /// pixels travel unchanged in the atlas packer's ORM channel.
    pub fn pack_atlas(
        &self,
        mut config: SpriteAtlasPackConfig,
    ) -> Parsed<(PackedPbrSpriteAtlas, SpriteAnimationSet)> {
        use AsepriteLayerRole::*;
        let [w, h] = self.size;
        let mut inputs = Vec::new();
        for (index, frame) in self.frames.iter().enumerate() {
            let albedo = frame.images.get(&Albedo).ok_or(Invalid("missing albedo"))?;
            let mut item = PbrSpriteAtlasInput::new(SpriteAtlasInput::new(
                index.to_string(),
                w,
                h,
                albedo.clone(),
            ));
            item.normal = frame.images.get(&Normal).cloned();
            item.emissive = frame.images.get(&Emissive).cloned();
            item.orm = frame.images.get(&Mask).cloned();
            inputs.push(item);
        }
        config.max_pages = 1;
        let atlas = pack_source_pages(&inputs, config, false)
            .map_err(|_| Invalid("cannot pack Aseprite animation onto one page"))?;
        let mut timed = Vec::new();
        for (index, frame) in self.frames.iter().enumerate() {
            let entry = atlas
                .albedo
                .entries
                .get(&index.to_string())
                .ok_or(Invalid("missing packed Aseprite frame"))?;
            let mut layout = frame
                .timing
                .layout()
                .map(|l| l.as_ref().clone())
                .unwrap_or_default();
            layout.source_size = self.size;
            layout.sprite_source_offset = entry.trimmed_offset;
            layout.trimmed_size = entry.trimmed_size;
            timed.push(
                frame
                    .timing
                    .clone()
                    .with_region(entry.uv_region)?
                    .with_layout(layout)?,
            );
        }
        Ok((atlas, lower_tags(timed, &self.tags)?))
    }
}

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Parsed<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(n)
            .ok_or(Invalid("truncated Aseprite data"))?;
        self.0 = tail;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Parsed<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| Invalid("truncated Aseprite field"))
    }
    fn byte(&mut self) -> Parsed<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn word(&mut self) -> Parsed<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn dword(&mut self) -> Parsed<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn string(&mut self) -> Parsed<String> {
        let len = self.word()? as usize;
        std::str::from_utf8(self.take(len)?)
            .map(str::to_owned)
            .map_err(|_| Invalid("invalid Aseprite UTF-8"))
    }
    fn block(&mut self) -> Parsed<Input<'a>> {
        let len = self
            .dword()?
            .checked_sub(4)
            .ok_or(Invalid("invalid Aseprite block size"))?;
        Ok(Input(self.take(len as usize)?))
    }
    fn end(&self) -> Parsed<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Invalid("unexpected Aseprite trailing bytes"))
        }
    }
}
fn charge(budget: &mut usize, amount: usize) -> Parsed<()> {
    *budget = budget
        .checked_sub(amount)
        .ok_or(Invalid("Aseprite budget exceeded"))?;
    Ok(())
}
struct Image {
    width: usize,
    pixels: Vec<u8>,
}
struct Cel {
    x: i16,
    y: i16,
    z: i16,
    opacity: u8,
    image: Rc<Image>,
}
struct Sprite {
    size: [u32; 2],
    bpp: usize,
    flags: u32,
    transparent: u8,
    palette: Vec<[u8; 4]>,
    layers: Vec<AsepriteLayer>,
    images: BTreeMap<(usize, usize), Rc<Image>>,
    tags: Vec<AsepriteTag>,
    slices: Vec<Slice>,
    user_data: BTreeMap<AsepriteDataTarget, AsepriteUserData>,
    keys_left: usize,
    chunks_left: usize,
    bytes_left: usize,
    work_left: usize,
}
impl Sprite {
    fn layer(&mut self, r: &mut Input<'_>) -> Parsed<usize> {
        if self.layers.len() >= MAX_LAYERS {
            return Err(Invalid("too many Aseprite layers"));
        }
        let flags = r.word()?;
        let kind = r.word()?;
        let child_level = r.word()?;
        if child_level > 32 {
            return Err(Invalid("Aseprite group depth"));
        }
        r.take(4)?;
        let blend_code = r.word()?;
        let group = kind == 1;
        let blend = if group && self.flags & 2 == 0 {
            AsepriteBlendMode::Normal
        } else {
            AsepriteBlendMode::read(blend_code)?
        };
        let opacity = r.byte()?;
        r.take(3)?;
        let name = r.string()?;
        let kind = match kind {
            0 => AsepriteLayerKind::Normal,
            1 => AsepriteLayerKind::Group,
            2 => AsepriteLayerKind::Tilemap(r.dword()?),
            _ => return Err(Invalid("unknown Aseprite layer type")),
        };
        if self.flags & 4 != 0 {
            r.take(16)?;
        }
        let parent = if child_level == 0 {
            None
        } else {
            let i = self
                .layers
                .iter()
                .rposition(|l| l.child_level < child_level)
                .ok_or(Invalid("missing Aseprite group"))?;
            if self.layers[i].kind != AsepriteLayerKind::Group
                || self.layers[i].child_level + 1 != child_level
            {
                return Err(Invalid("invalid Aseprite group hierarchy"));
            }
            Some(i)
        };
        let visible = flags & 1 != 0 && parent.is_none_or(|p| self.layers[p].visible);
        use AsepriteLayerRole::*;
        let lower = name.to_ascii_lowercase();
        let role = if lower.ends_with("_normal") {
            Normal
        } else if lower.ends_with("_emissive") {
            Emissive
        } else if lower.ends_with("_mask") {
            Mask
        } else {
            parent.map_or(Albedo, |p| self.layers[p].role)
        };
        let index = self.layers.len();
        self.layers.push(AsepriteLayer {
            name,
            kind,
            flags,
            child_level,
            blend,
            opacity: if self.flags & (if group { 2 } else { 1 }) == 0 {
                255
            } else {
                opacity
            },
            role,
            visible,
            parent,
        });
        Ok(index)
    }
    fn cel(&mut self, r: &mut Input<'_>, frame: usize) -> Parsed<(usize, Cel)> {
        if self.images.len() >= MAX_CELS {
            return Err(Invalid("too many Aseprite cels"));
        }
        let layer = r.word()? as usize;
        if !matches!(
            self.layers.get(layer).map(|l| l.kind),
            Some(AsepriteLayerKind::Normal)
        ) {
            return Err(Invalid(
                "missing image layer or unsupported Aseprite tilemap cel",
            ));
        }
        let x = r.word()? as i16;
        let y = r.word()? as i16;
        let opacity = r.byte()?;
        let kind = r.word()?;
        let z = r.word()? as i16;
        r.take(5)?;
        let image = match kind {
            1 => {
                let prior = r.word()? as usize;
                if prior >= frame {
                    return Err(Invalid("Aseprite link must target a previous frame"));
                }
                self.images
                    .get(&(prior, layer))
                    .ok_or(Invalid("missing linked Aseprite cel"))?
                    .clone()
            }
            0 | 2 => {
                let w = u32::from(r.word()?);
                let h = u32::from(r.word()?);
                dimensions(w, h)?;
                let size = (w * h) as usize * self.bpp;
                charge(&mut self.bytes_left, size)?;
                let pixels = if kind == 0 {
                    r.take(size)?.to_vec()
                } else {
                    let src = r.take(r.0.len())?;
                    let mut decoder = flate2::read::ZlibDecoder::new(src);
                    let mut out = Vec::new();
                    decoder
                        .by_ref()
                        .take(size as u64 + 1)
                        .read_to_end(&mut out)
                        .map_err(|_| Invalid("corrupt Aseprite zlib stream"))?;
                    if out.len() != size || decoder.total_in() != src.len() as u64 {
                        return Err(Invalid("wrong Aseprite cel payload length"));
                    }
                    out
                };
                Rc::new(Image {
                    width: w as usize,
                    pixels,
                })
            }
            _ => return Err(Invalid("unsupported Aseprite cel type")),
        };
        r.end()?;
        if self
            .images
            .insert((frame, layer), Rc::clone(&image))
            .is_some()
        {
            return Err(Invalid("duplicate Aseprite cel"));
        }
        Ok((
            layer,
            Cel {
                x,
                y,
                z,
                opacity,
                image,
            },
        ))
    }
    fn palette(&mut self, r: &mut Input<'_>) -> Parsed<()> {
        let size = r.dword()? as usize;
        let first = r.dword()? as usize;
        let last = r.dword()? as usize;
        if size > 256 || first > last || last >= size {
            return Err(Invalid("invalid Aseprite palette range"));
        }
        r.take(8)?;
        self.palette.resize(size, [0; 4]);
        for entry in &mut self.palette[first..=last] {
            let flags = r.word()?;
            *entry = r.array()?;
            if flags & 1 != 0 {
                r.string()?;
            }
        }
        Ok(())
    }
    fn legacy_palette(&mut self, r: &mut Input<'_>, six_bit: bool) -> Parsed<()> {
        let mut cursor = 0;
        for _ in 0..r.word()? {
            cursor += usize::from(r.byte()?);
            let count = match r.byte()? {
                0 => 256,
                n => n as usize,
            };
            let end = cursor + count;
            if end > 256 {
                return Err(Invalid("legacy Aseprite palette range"));
            }
            if self.palette.len() < end {
                self.palette.resize(end, [0; 4]);
            }
            for entry in &mut self.palette[cursor..end] {
                let mut rgb = r.array::<3>()?;
                if six_bit {
                    for c in &mut rgb {
                        if *c > 63 {
                            return Err(Invalid("invalid six-bit color"));
                        }
                        *c = (*c << 2) | (*c >> 4);
                    }
                }
                *entry = [rgb[0], rgb[1], rgb[2], 255];
            }
            cursor = end;
        }
        Ok(())
    }
    fn tags(&mut self, r: &mut Input<'_>) -> Parsed<()> {
        let count = r.word()? as usize;
        if self.tags.len() + count > MAX_CLIPS {
            return Err(Invalid("too many Aseprite tags"));
        }
        r.take(8)?;
        for _ in 0..count {
            let from = r.word()? as usize;
            let to = r.word()? as usize;
            let direction = match r.byte()? {
                0 => "forward",
                1 => "reverse",
                2 => "pingpong",
                3 => "pingpong_reverse",
                _ => return Err(Invalid("unknown Aseprite direction")),
            };
            r.take(12)?;
            self.tags.push(AsepriteTag {
                name: r.string()?,
                from,
                to,
                direction: Some(direction.into()),
            });
        }
        Ok(())
    }
    fn slice(&mut self, r: &mut Input<'_>) -> Parsed<()> {
        let count = r.dword()? as usize;
        if self.slices.len() >= 4096 || count > 4096 {
            return Err(Invalid("too many Aseprite slices or keys"));
        }
        charge(&mut self.keys_left, count)?;
        let flags = r.dword()?;
        r.take(4)?;
        let name = r.string()?;
        let mut keys = Vec::new();
        for _ in 0..count {
            let frame = r.dword()? as usize;
            let bounds = Bounds {
                x: r.dword()?,
                y: r.dword()?,
                w: r.dword()?,
                h: r.dword()?,
            };
            if flags & 1 != 0 {
                r.take(16)?;
            }
            let pivot = if flags & 2 != 0 {
                Some(Point {
                    x: r.dword()? as i32,
                    y: r.dword()? as i32,
                })
            } else {
                None
            };
            keys.push(Key {
                frame,
                bounds,
                pivot,
            });
        }
        self.slices.push(Slice { name, keys });
        Ok(())
    }
}

fn mul(a: u8, b: u8) -> u8 {
    ((a as u32 * b as u32 + 127) / 255) as u8
}
impl AsepriteBlendMode {
    fn read(code: u16) -> Parsed<Self> {
        use AsepriteBlendMode::*;
        Ok(match code {
            0 => Normal,
            1 => Multiply,
            2 => Screen,
            3 => Overlay,
            4 => Darken,
            5 => Lighten,
            6 => ColorDodge,
            7 => ColorBurn,
            8 => HardLight,
            10 => Difference,
            11 => Exclusion,
            16 => Addition,
            17 => Subtract,
            18 => Divide,
            _ => return Err(Invalid("unsupported Aseprite blend mode")),
        })
    }
    fn component(self, d: u8, s: u8) -> u8 {
        use AsepriteBlendMode::*;
        let hard = |a: u8, b: u8| {
            if b < 128 {
                mul(a, 2 * b)
            } else {
                255 - mul(255 - a, 2 * (255 - b))
            }
        };
        let divide = |a: u8, b: u8| {
            if a == 0 {
                0
            } else if a >= b {
                255
            } else {
                ((a as u32 * 255 + b as u32 / 2) / b as u32) as u8
            }
        };
        match self {
            Normal => s,
            Multiply => mul(d, s),
            Screen => 255 - mul(255 - d, 255 - s),
            Overlay => hard(s, d),
            HardLight => hard(d, s),
            Darken => d.min(s),
            Lighten => d.max(s),
            ColorDodge => divide(d, 255 - s),
            ColorBurn => 255 - divide(255 - d, s),
            Difference => d.abs_diff(s),
            Exclusion => mul(d, 255 - s) + mul(s, 255 - d),
            Addition => d.saturating_add(s),
            Subtract => d.saturating_sub(s),
            Divide => divide(d, s),
        }
    }
    // Straight alpha source-over, with the blend function restricted to overlap.
    fn over(self, d: &mut [u8], s: [u8; 4], opacity: u8) {
        let a = u32::from(mul(s[3], opacity));
        if a == 0 {
            return;
        }
        let b = u32::from(d[3]);
        let total = a * 255 + b * (255 - a);
        for i in 0..3 {
            let color = u32::from(d[i]) * b * (255 - a)
                + u32::from(s[i]) * a * (255 - b)
                + u32::from(self.component(d[i], s[i])) * a * b;
            d[i] = ((color + total / 2) / total) as u8;
        }
        d[3] = ((total + 127) / 255) as u8;
    }
}

struct Composite<'a> {
    sprite: &'a Sprite,
    cels: &'a BTreeMap<usize, Cel>,
    children: BTreeMap<Option<usize>, Vec<usize>>,
    role: AsepriteLayerRole,
}
impl Composite<'_> {
    fn paint(&self, parent: Option<usize>, out: &mut [u8], work: &mut usize) -> Parsed<()> {
        let Some(children) = self.children.get(&parent) else {
            return Ok(());
        };
        let [w, h] = self.sprite.size;
        for &index in children {
            let layer = &self.sprite.layers[index];
            if layer.kind == AsepriteLayerKind::Group {
                if self.sprite.flags & 2 == 0 {
                    self.paint(Some(index), out, work)?;
                } else {
                    charge(work, out.len() / 4)?;
                    let mut group = vec![0; out.len()];
                    self.paint(Some(index), &mut group, work)?;
                    for (d, &s) in out
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(group.as_chunks::<4>().0)
                    {
                        layer.blend.over(d, s, layer.opacity);
                    }
                }
                continue;
            }
            if layer.role != self.role {
                continue;
            }
            let Some(cel) = self.cels.get(&index) else {
                continue;
            };
            let opacity = mul(cel.opacity, layer.opacity);
            let image = &cel.image;
            charge(work, image.pixels.len() / self.sprite.bpp)?;
            for (i, p) in image.pixels.chunks_exact(self.sprite.bpp).enumerate() {
                let x = i as i32 % image.width as i32 + i32::from(cel.x);
                let y = i as i32 / image.width as i32 + i32::from(cel.y);
                if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                    continue;
                }
                let rgba = match *p {
                    [r, g, b, a] => [r, g, b, a],
                    [g, a] => [g, g, g, a],
                    [idx] if idx == self.sprite.transparent && layer.flags & 8 == 0 => continue,
                    [idx] => *self
                        .sprite
                        .palette
                        .get(idx as usize)
                        .ok_or(Invalid("Aseprite palette index"))?,
                    _ => return Err(Invalid("invalid Aseprite color depth")),
                };
                let pos = ((y as u32 * w + x as u32) * 4) as usize;
                layer.blend.over(&mut out[pos..pos + 4], rgba, opacity);
            }
        }
        Ok(())
    }
}

impl Sprite {
    fn composite(
        &mut self,
        cels: &BTreeMap<usize, Cel>,
    ) -> Parsed<BTreeMap<AsepriteLayerRole, Vec<u8>>> {
        let mut roles = BTreeSet::from([AsepriteLayerRole::Albedo]);
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for (i, layer) in self.layers.iter().enumerate().filter(|(_, l)| l.visible) {
            children.entry(layer.parent).or_default().push(i);
            if layer.kind == AsepriteLayerKind::Normal {
                roles.insert(layer.role);
            }
        }
        for group in children.values_mut() {
            group.sort_by_key(|&i| {
                let z = cels.get(&i).map_or(0, |c| i32::from(c.z));
                (i as i32 + z, z)
            });
        }
        let mut images = BTreeMap::new();
        let mut work = self.work_left;
        let mut composite = Composite {
            sprite: self,
            cels,
            children,
            role: AsepriteLayerRole::Albedo,
        };
        for role in roles {
            composite.role = role;
            let pixels = (self.size[0] * self.size[1]) as usize;
            charge(&mut work, pixels)?;
            let mut out = vec![0; pixels * 4];
            composite.paint(None, &mut out, &mut work)?;
            images.insert(role, out);
        }
        self.work_left = work;
        Ok(images)
    }
    fn frame(&mut self, mut r: Input<'_>, frame: usize, speed: u16) -> Parsed<AsepriteBinaryFrame> {
        use AsepriteDataTarget::*;
        if r.word()? != 0xf1fa {
            return Err(Invalid("invalid Aseprite frame magic"));
        }
        let old_count = r.word()?;
        let duration = r.word()?;
        r.take(2)?;
        let count = match r.dword()? {
            0 => old_count as usize,
            n => n as usize,
        };
        charge(&mut self.chunks_left, count)?;
        let mut cels = BTreeMap::new();
        let mut target = None;
        let mut tag_targets = 0..0;
        let mut modern_palette = false;
        let mut legacy = Vec::new();
        for _ in 0..count {
            let mut chunk = r.block()?;
            let kind = chunk.word()?;
            if kind != 0x2020 {
                tag_targets = 0..0;
            }
            target = match kind {
                0x2004 if frame == 0 => Some(Layer(self.layer(&mut chunk)?)),
                0x2004 => return Err(Invalid("Aseprite layers must precede frame playback")),
                0x2005 => {
                    let (layer, cel) = self.cel(&mut chunk, frame)?;
                    cels.insert(layer, cel);
                    Some(Cel { frame, layer })
                }
                0x2006 => target, // Cel Extra extends the preceding cel.
                0x2019 => {
                    self.palette(&mut chunk)?;
                    modern_palette = true;
                    None
                }
                0x0004 | 0x0011 => {
                    legacy.push((chunk, kind == 0x0011));
                    None
                }
                0x2018 => {
                    let first = self.tags.len();
                    self.tags(&mut chunk)?;
                    tag_targets = first..self.tags.len();
                    tag_targets.next().map(Tag)
                }
                0x2022 => {
                    self.slice(&mut chunk)?;
                    Some(Slice(self.slices.len() - 1))
                }
                0x2020 => {
                    let flags = chunk.dword()?;
                    let text = (flags & 1 != 0).then(|| chunk.string()).transpose()?;
                    let color = (flags & 2 != 0).then(|| chunk.array()).transpose()?;
                    if flags & 4 != 0 {
                        chunk.block()?;
                    }
                    if let Some(key) = target {
                        self.user_data.insert(key, AsepriteUserData { text, color });
                    }
                    tag_targets.next().map(Tag)
                }
                _ => None,
            };
        }
        r.end()?;
        if !modern_palette {
            for (mut data, six_bit) in legacy {
                self.legacy_palette(&mut data, six_bit)?;
            }
        }
        let ms = if duration == 0 { speed } else { duration };
        let mut timing = Frame::new(TextureRegion::FULL, Duration::from_millis(ms.into()))?;
        // A frame has one event slot. The lowest layer index with nonempty text
        // wins, including hidden event layers, independently of chunk/z order.
        for &layer in cels.keys() {
            if let Some(text) = self
                .user_data
                .get(&Cel { frame, layer })
                .and_then(|d| d.text.as_deref())
                .filter(|s| !s.is_empty())
            {
                timing = timing.with_event(text)?;
                break;
            }
        }
        Ok(AsepriteBinaryFrame {
            images: self.composite(&cels)?,
            timing,
        })
    }
}

/// Import a native .ase or .aseprite without opening any external resources.
/// Both decompressed cel storage and canvas/linked/group pixel work are cumulative.
pub fn import_aseprite_binary(bytes: &[u8]) -> Result<ImportedAsepriteBinary, Import2dError> {
    if bytes.len() > MAX_SPRITE_ANIMATION_SOURCE_BYTES {
        return Err(Import2dError::SourceTooLarge);
    }
    let mut file = Input(bytes);
    let mut header = Input(file.take(128)?);
    if header.dword()? as usize != bytes.len() || header.word()? != 0xa5e0 {
        return Err(Invalid("invalid Aseprite size or magic"));
    }
    let count = header.word()? as usize;
    let w = u32::from(header.word()?);
    let h = u32::from(header.word()?);
    dimensions(w, h)?;
    if !(1..=MAX_TOTAL_FRAMES).contains(&count) || (w * h) as usize > MAX_PIXELS / count {
        return Err(Invalid("invalid Aseprite frame count or canvas budget"));
    }
    let bpp = match header.word()? {
        8 => 1,
        16 => 2,
        32 => 4,
        _ => return Err(Invalid("unsupported Aseprite pixel depth")),
    };
    let flags = header.dword()?;
    let speed = header.word()?;
    header.take(8)?;
    let transparent = header.byte()?;
    header.take(3)?;
    let colors = match header.word()? {
        0 => 256,
        n @ 1..=256 => usize::from(n),
        _ => return Err(Invalid("oversized Aseprite palette")),
    };
    let mut sprite = Sprite {
        size: [w, h],
        bpp,
        flags,
        transparent,
        palette: vec![[0, 0, 0, 255]; colors],
        layers: vec![],
        images: BTreeMap::new(),
        tags: vec![],
        slices: vec![],
        user_data: BTreeMap::new(),
        keys_left: MAX_KEYS,
        chunks_left: super::MAX_ELEMENTS,
        bytes_left: MAX_PIXELS * 4,
        work_left: MAX_PIXELS,
    };
    let mut frames = Vec::new();
    for i in 0..count {
        frames.push(sprite.frame(file.block()?, i, speed)?);
    }
    file.end()?;
    let mut timed: Vec<_> = frames.iter().map(|frame| frame.timing.clone()).collect();
    let layouts = vec![
        (
            true,
            FrameLayout {
                source_size: [w, h],
                trimmed_size: [w, h],
                ..Default::default()
            }
        );
        count
    ];
    let slices = lower_slices(&mut timed, layouts, sprite.slices)?;
    for (frame, timing) in frames.iter_mut().zip(&timed) {
        frame.timing = timing.clone();
    }
    let animation = lower_tags(timed, &sprite.tags)?;
    Ok(ImportedAsepriteBinary {
        size: [w, h],
        layers: sprite.layers,
        frames,
        tags: sprite.tags,
        slices,
        user_data: sprite.user_data,
        animation,
    })
}
