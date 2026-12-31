use super::*;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
pub(super) fn read(r: &mut (impl Read + Seek), offset: u64, b: &mut [u8]) -> Result<()> {
    r.seek(SeekFrom::Start(offset))
        .map_err(|e| DemuxError::Io(e.kind()))?;
    let mut n = 0;
    while n < b.len() {
        match r.read(&mut b[n..]) {
            Ok(0) => return Err(DemuxError::Malformed(offset + n as u64)),
            Ok(count) if count <= b.len() - n => n += count,
            Ok(_) => return Err(DemuxError::Io(ErrorKind::InvalidData)),
            Err(e) => match e.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => return Err(DemuxError::NeedSegment(offset + n as u64)),
                k => return Err(DemuxError::Io(k)),
            },
        }
    }
    Ok(())
}
pub(super) fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |v, &x| (v << 8) | u64::from(x))
}
pub(super) fn vint(b: &mut &[u8], at: u64) -> Result<(u64, usize)> {
    let first = *b.first().ok_or(DemuxError::Malformed(at))?;
    let n = first.leading_zeros() as usize + 1;
    if n > 8 || n > b.len() {
        return Err(DemuxError::Malformed(at));
    }
    let v = uint(&b[..n]) & ((1u64 << (7 * n)) - 1);
    *b = &b[n..];
    Ok((v, n))
}
#[derive(Default)]
pub(super) struct PartialHeader {
    start_offset: u64,
    bytes_read: usize,
    bytes: [u8; 16],
}
impl PartialHeader {
    fn fill(&mut self, r: &mut (impl Read + Seek), count: usize, end: u64) -> Result<()> {
        if end.saturating_sub(self.start_offset) < count as u64 {
            return Err(DemuxError::Malformed(self.start_offset));
        }
        if count <= self.bytes_read {
            return Ok(());
        }
        let at = self.start_offset + self.bytes_read as u64;
        match read(r, at, &mut self.bytes[self.bytes_read..count]) {
            Ok(()) => self.bytes_read = count,
            Err(DemuxError::NeedSegment(offset)) => {
                self.bytes_read = (offset - self.start_offset) as usize;
                return Err(DemuxError::NeedSegment(offset));
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
    pub(super) fn header(
        &mut self,
        r: &mut (impl Read + Seek),
        at: u64,
        end: u64,
    ) -> Result<(u64, u64, u64, bool)> {
        if self.start_offset != at {
            self.start_offset = at;
            self.bytes_read = 0;
        }
        self.fill(r, 1, end)?;
        let width = self.bytes[0].leading_zeros() as usize + 1;
        if width > 4 {
            return Err(DemuxError::Malformed(at));
        }
        self.fill(r, width + 1, end)?;
        let n = self.bytes[width].leading_zeros() as usize + 1;
        if n > 8 {
            return Err(DemuxError::Malformed(at + width as u64));
        }
        self.fill(r, width + n, end)?;
        let pos = at + (width + n) as u64;
        let id = uint(&self.bytes[..width]);
        // All-one ID payloads are reserved. Only size VINTs permit an unknown value.
        if id == (1 << (7 * width + 1)) - 1 {
            return Err(DemuxError::Malformed(at));
        }
        let v = uint(&self.bytes[width..width + n]);
        let mask = (1u64 << (7 * n)) - 1;
        let len = v & mask;
        let unknown = len == mask;
        if unknown && !matches!(id, 0x18538067 | 0x1f43b675) || !unknown && len > end - pos {
            return Err(DemuxError::Malformed(at));
        }
        Ok((id, pos, if unknown { end } else { pos + len }, unknown))
    }
}
