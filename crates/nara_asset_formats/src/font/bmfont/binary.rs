use super::*;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (chunk, rest) = self.0.split_first_chunk().ok_or(Error::Malformed)?;
        self.0 = rest;
        Ok(*chunk)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn block(&mut self, kind: u8) -> Result<Self> {
        if self.take::<1>()? != [kind] {
            return Err(Error::Malformed);
        }
        let len = self.u32()? as usize;
        Ok(Self(self.0.split_off(..len).ok_or(Error::Malformed)?))
    }
    fn name(&mut self) -> Result<&'a str> {
        let end = self
            .0
            .iter()
            .take(MAX_STRING + 1)
            .position(|&b| b == 0)
            .ok_or(Error::Malformed)?;
        let name = std::str::from_utf8(&self.0[..end]).map_err(|_| Error::Malformed)?;
        self.0 = &self.0[end + 1..];
        Ok(name)
    }
    fn end(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Malformed)
        }
    }
    fn records<const N: usize>(self, max: usize) -> Result<impl Iterator<Item = Self>> {
        let (records, tail) = self.0.as_chunks::<N>();
        if !tail.is_empty() {
            return Err(Error::Malformed);
        }
        if records.len() > max {
            return Err(Error::Limit("records"));
        }
        Ok(records.iter().map(|bytes| Self(bytes)))
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<BitmapFontMetrics> {
    let mut file = Reader(bytes.strip_prefix(b"BMF\x03").ok_or(Error::Malformed)?);
    let mut info = file.block(1)?;
    let size = info.i16()?;
    let [flags, charset] = info.take()?;
    if flags & 0x04 == 0 || charset != 0 {
        return Err(Error::UnsupportedEncoding);
    }
    info.take::<10>()?; // stretch, AA, padding, spacing, outline
    let face = info.name()?;
    info.end()?;
    let mut common = file.block(2)?;
    let line_height = common.u16()?;
    let baseline = common.u16()?;
    let width = common.u16()?;
    let height = common.u16()?;
    let count = usize::from(common.u16()?);
    let [flags] = common.take()?;
    if flags & 0x7f != 0 {
        return Err(Error::Field("packed"));
    }
    let mut metrics = BitmapFontMetrics::new(Header {
        face,
        size,
        line_height,
        baseline,
        width,
        height,
        pages: count,
        packed: flags & 0x80 != 0,
        channels: common.take()?,
    })?;
    common.end()?;
    let mut pages = file.block(3)?;
    for id in 0..count {
        metrics.page(id as u8, pages.name()?, count)?;
    }
    pages.end()?;
    for mut glyph in file.block(4)?.records::<20>(MAX_GLYPHS)? {
        metrics.glyph(BmFontGlyph {
            id: glyph.u32()?,
            x: glyph.u16()?,
            y: glyph.u16()?,
            width: glyph.u16()?,
            height: glyph.u16()?,
            xoffset: glyph.i16()?,
            yoffset: glyph.i16()?,
            xadvance: glyph.i16()?,
            page: glyph.take::<1>()?[0],
            chnl: glyph.take::<1>()?[0],
        })?;
    }
    if !file.0.is_empty() {
        for mut pair in file.block(5)?.records::<10>(MAX_KERNINGS)? {
            metrics.kerning(pair.u32()?, pair.u32()?, pair.i16()?)?;
        }
    }
    file.end()?;
    Ok(metrics)
}
