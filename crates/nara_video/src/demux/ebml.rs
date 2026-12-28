use super::*;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
pub(super) fn read(r: &mut (impl Read + Seek), offset: u64, b: &mut [u8]) -> Result<()> {
    r.seek(SeekFrom::Start(offset))
        .map_err(|e| DemuxError::Io(e.kind()))?;
    let mut n = 0;
    while n < b.len() {
        match r.read(&mut b[n..]) {
            Ok(0) => return Err(DemuxError::Malformed(offset + n as u64)),
            Ok(count) => n += count,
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
pub(super) fn header(
    r: &mut (impl Read + Seek),
    at: u64,
    end: u64,
) -> Result<(u64, u64, u64, bool)> {
    let mut pos = at;
    let mut field = |max| {
        let mut b = [0; 8];
        if pos >= end {
            return Err(DemuxError::Malformed(pos));
        }
        read(r, pos, &mut b[..1])?;
        let n = b[0].leading_zeros() as usize + 1;
        if n > max || end - pos < n as u64 {
            return Err(DemuxError::Malformed(pos));
        }
        read(r, pos + 1, &mut b[1..n])?;
        pos += n as u64;
        Ok((uint(&b[..n]), n))
    };
    let (id, _) = field(4)?;
    let (v, n) = field(8)?;
    let mask = (1u64 << (7 * n)) - 1;
    let len = v & mask;
    let unknown = len == mask;
    if unknown && !matches!(id, 0x18538067 | 0x1f43b675) || !unknown && len > end - pos {
        return Err(DemuxError::Malformed(at));
    }
    Ok((id, pos, if unknown { end } else { pos + len }, unknown))
}
