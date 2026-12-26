//! Positional byte-range readers, reopenable streams, and bounded sub-range views.

use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

const BUFFERED_READ_AHEAD: usize = 16 * 1024;

/// Thread-safe random-access byte source using explicit offsets rather than a shared cursor.
pub trait PositionalRead: Send + Sync + 'static {
    /// Total accessible byte length.
    fn byte_len(&self) -> u64;

    /// Reads exactly `buf.len()` bytes starting at `offset` without mutating any shared position.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

impl PositionalRead for Arc<[u8]> {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "offset exceeds usize"))?;
        let end = start
            .checked_add(buf.len())
            .filter(|&end| end <= self.len())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "range exceeds byte slice")
            })?;
        buf.copy_from_slice(&self[start..end]);
        Ok(())
    }
}

impl PositionalRead for Vec<u8> {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "offset exceeds usize"))?;
        let end = start
            .checked_add(buf.len())
            .filter(|&end| end <= self.len())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "range exceeds byte buffer")
            })?;
        buf.copy_from_slice(&self[start..end]);
        Ok(())
    }
}

/// Object-safe sequential + seekable byte reader owned by one decoder/consumer at a time.
pub trait SeekableRead: Read + Seek + Send + 'static {}

impl<T: Read + Seek + Send + 'static> SeekableRead for T {}

/// Factory opening independent [`SeekableRead`] streams over a fixed byte sequence (for example,
/// a single uncompressed NPAK entry opened concurrently by multiple audio decoders or loops).
pub trait ReopenableBytes: Send + Sync + 'static {
    /// Total logical byte length of every opened reader.
    fn byte_len(&self) -> u64;

    /// Opens a fresh independent reader positioned at logical offset `0`.
    fn open_reader(&self) -> io::Result<Box<dyn SeekableRead>>;
}

/// Adapts any [`PositionalRead`] into a [`ReopenableBytes`] with per-reader read-ahead buffering.
pub struct PositionalBytes {
    source: Arc<dyn PositionalRead>,
}

impl PositionalBytes {
    #[must_use]
    pub fn new(source: Arc<dyn PositionalRead>) -> Self {
        Self { source }
    }
}

impl ReopenableBytes for PositionalBytes {
    fn byte_len(&self) -> u64 {
        self.source.byte_len()
    }

    fn open_reader(&self) -> io::Result<Box<dyn SeekableRead>> {
        Ok(Box::new(BufferedPositionalReader::new(Arc::clone(
            &self.source,
        ))))
    }
}

/// Per-reader buffered cursor over a [`PositionalRead`] source.
pub struct BufferedPositionalReader {
    source: Arc<dyn PositionalRead>,
    len: u64,
    pos: u64,
    buf: Vec<u8>,
    buf_origin: u64,
    buf_len: usize,
}

impl BufferedPositionalReader {
    #[must_use]
    pub fn new(source: Arc<dyn PositionalRead>) -> Self {
        let len = source.byte_len();
        Self {
            source,
            len,
            pos: 0,
            buf: Vec::new(),
            buf_origin: 0,
            buf_len: 0,
        }
    }

    fn fill_window(&mut self, at: u64) -> io::Result<()> {
        // Invalidate the cached window before mutating `self.buf` so a mid-read I/O error
        // never leaves partially overwritten bytes exposed to subsequent reads.
        self.buf_len = 0;
        let remaining = self.len.saturating_sub(at);
        let to_read = remaining.min(BUFFERED_READ_AHEAD as u64) as usize;
        if to_read == 0 {
            self.buf_origin = at;
            return Ok(());
        }
        if self.buf.len() < to_read {
            self.buf.resize(to_read, 0);
        }
        self.source.read_exact_at(at, &mut self.buf[..to_read])?;
        self.buf_origin = at;
        self.buf_len = to_read;
        Ok(())
    }
}

impl Read for BufferedPositionalReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let remaining = self.len - self.pos;
        let want = remaining.min(out.len() as u64) as usize;
        let buf_end = self.buf_origin.saturating_add(self.buf_len as u64);
        if self.pos >= self.buf_origin && self.pos < buf_end {
            let offset = (self.pos - self.buf_origin) as usize;
            let avail = self.buf_len - offset;
            let take = want.min(avail);
            out[..take].copy_from_slice(&self.buf[offset..offset + take]);
            self.pos += take as u64;
            return Ok(take);
        }
        // Large reads bypass the small read-ahead buffer.
        if want >= BUFFERED_READ_AHEAD {
            self.source.read_exact_at(self.pos, &mut out[..want])?;
            self.pos += want as u64;
            return Ok(want);
        }
        self.fill_window(self.pos)?;
        let take = want.min(self.buf_len);
        out[..take].copy_from_slice(&self.buf[..take]);
        self.pos += take as u64;
        Ok(take)
    }
}

impl Seek for BufferedPositionalReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next = compute_seek_target(self.pos, self.len, style)?;
        self.pos = next;
        Ok(next)
    }
}

/// Bounded sub-stream presenting `[base_offset, base_offset + len)` as logical offsets `0..=len`.
pub struct SubRangeReader<R> {
    inner: R,
    base_offset: u64,
    len: u64,
    pos: u64,
}

impl<R: Read + Seek> SubRangeReader<R> {
    /// Creates a sub-range reader positioned at logical offset `0` (`base_offset` in `inner`).
    pub fn new(mut inner: R, base_offset: u64, len: u64) -> io::Result<Self> {
        let _end = base_offset.checked_add(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "sub-range offset overflow")
        })?;
        inner.seek(SeekFrom::Start(base_offset))?;
        Ok(Self {
            inner,
            base_offset,
            len,
            pos: 0,
        })
    }

    #[must_use]
    pub const fn byte_len(&self) -> u64 {
        self.len
    }
}

impl<R: Read + Seek> Read for SubRangeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let max_read = (self.len - self.pos).min(buf.len() as u64) as usize;
        let read = self.inner.read(&mut buf[..max_read])?;
        self.pos = self.pos.saturating_add(read as u64);
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for SubRangeReader<R> {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next = compute_seek_target(self.pos, self.len, style)?;
        let physical = self.base_offset.checked_add(next).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "sub-range seek overflow")
        })?;
        self.inner.seek(SeekFrom::Start(physical))?;
        self.pos = next;
        Ok(next)
    }
}

/// Reopenable slice over `[base_offset, base_offset + len)` of another [`ReopenableBytes`].
pub struct SubRangeReopenable {
    parent: Arc<dyn ReopenableBytes>,
    base_offset: u64,
    len: u64,
}

impl SubRangeReopenable {
    pub fn new(parent: Arc<dyn ReopenableBytes>, base_offset: u64, len: u64) -> io::Result<Self> {
        let end = base_offset.checked_add(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "sub-range offset overflow")
        })?;
        if end > parent.byte_len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "sub-range exceeds parent byte length",
            ));
        }
        Ok(Self {
            parent,
            base_offset,
            len,
        })
    }
}

impl ReopenableBytes for SubRangeReopenable {
    fn byte_len(&self) -> u64 {
        self.len
    }

    fn open_reader(&self) -> io::Result<Box<dyn SeekableRead>> {
        let inner = self.parent.open_reader()?;
        Ok(Box::new(SubRangeReader::new(
            inner,
            self.base_offset,
            self.len,
        )?))
    }
}

fn compute_seek_target(pos: u64, len: u64, style: SeekFrom) -> io::Result<u64> {
    match style {
        SeekFrom::Start(offset) => Ok(offset),
        SeekFrom::End(delta) => checked_add_signed(len, delta),
        SeekFrom::Current(delta) => checked_add_signed(pos, delta),
    }
}

fn checked_add_signed(base: u64, delta: i64) -> io::Result<u64> {
    let result = i128::from(base) + i128::from(delta);
    if result < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid seek to a negative position",
        ));
    }
    u64::try_from(result)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek position overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_range_reader_clamps_eof_and_validates_all_seek_modes() {
        let raw: Arc<[u8]> = Arc::from(b"HEADER24____PAYLOAD_DATA____TRAILER".as_slice());
        let parent: Arc<dyn ReopenableBytes> =
            Arc::new(PositionalBytes::new(Arc::new(raw.to_vec())));
        let sub = SubRangeReopenable::new(parent, 12, 12).unwrap();
        assert_eq!(sub.byte_len(), 12);

        let mut r1 = sub.open_reader().unwrap();
        let mut r2 = sub.open_reader().unwrap();

        let mut buf = [0u8; 32];
        assert_eq!(r1.read(&mut buf).unwrap(), 12);
        assert_eq!(&buf[..12], b"PAYLOAD_DATA");
        // Subsequent read at EOF returns 0 without touching trailing bytes.
        assert_eq!(r1.read(&mut buf).unwrap(), 0);

        // Independent second reader starts at 0.
        let mut small = [0u8; 7];
        r2.read_exact(&mut small).unwrap();
        assert_eq!(&small, b"PAYLOAD");

        // SeekFrom::End, Current, Start, and negative rejection.
        assert_eq!(r1.seek(SeekFrom::End(-4)).unwrap(), 8);
        let mut tail = [0u8; 4];
        r1.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, b"DATA");

        assert_eq!(r1.seek(SeekFrom::Current(-12)).unwrap(), 0);
        assert_eq!(
            r1.seek(SeekFrom::Current(-1)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            r1.seek(SeekFrom::End(-13)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // Seeking past EOF is allowed and reads 0 bytes.
        assert_eq!(r1.seek(SeekFrom::Start(99)).unwrap(), 99);
        assert_eq!(r1.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn sub_range_reopenable_rejects_out_of_bounds_parent_slice() {
        let parent: Arc<dyn ReopenableBytes> =
            Arc::new(PositionalBytes::new(Arc::new(vec![1u8; 16])));
        assert!(SubRangeReopenable::new(Arc::clone(&parent), 8, 9).is_err());
        assert!(SubRangeReopenable::new(parent, u64::MAX - 4, 8).is_err());
    }

    #[test]
    fn buffered_positional_reader_invalidates_window_on_mid_read_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct CorruptOnFailSource {
            data: Vec<u8>,
            fail_offset: u64,
            should_fail: AtomicBool,
        }

        impl PositionalRead for CorruptOnFailSource {
            fn byte_len(&self) -> u64 {
                self.data.len() as u64
            }

            fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                if offset == self.fail_offset && self.should_fail.swap(false, Ordering::AcqRel) {
                    buf.fill(0xEE);
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "simulated partial corruption before I/O failure",
                    ));
                }
                let start = offset as usize;
                buf.copy_from_slice(&self.data[start..start + buf.len()]);
                Ok(())
            }
        }

        let mut data = vec![0u8; BUFFERED_READ_AHEAD * 2];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let source = Arc::new(CorruptOnFailSource {
            data: data.clone(),
            fail_offset: BUFFERED_READ_AHEAD as u64,
            should_fail: AtomicBool::new(true),
        });
        let mut reader = BufferedPositionalReader::new(source);

        // Prime cached window [0..BUFFERED_READ_AHEAD).
        let mut head = [0u8; 16];
        reader.read_exact(&mut head).unwrap();
        assert_eq!(&head, &data[..16]);

        // Seek to second window and trigger a mid-read error that scribbles 0xEE into `buf`.
        reader
            .seek(SeekFrom::Start(BUFFERED_READ_AHEAD as u64))
            .unwrap();
        let mut second = [0u8; 16];
        assert_eq!(
            reader.read(&mut second).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );

        // Seek back into the original first window: reader MUST re-read clean bytes rather than
        // returning the 0xEE-corrupted buffer!
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut reread = [0u8; 16];
        reader.read_exact(&mut reread).unwrap();
        assert_eq!(&reread, &data[..16]);
    }
}
