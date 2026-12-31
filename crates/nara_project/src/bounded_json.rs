//! Count the entire JSON document while retaining only its budgeted prefix.
use std::io::{self, Write};

pub(crate) struct BoundedJson {
    pub(crate) bytes: Vec<u8>,
    pub(crate) total_bytes: usize,
    limit: usize,
}

impl BoundedJson {
    pub(crate) fn encode(value: &impl serde::Serialize, limit: usize) -> io::Result<Self> {
        let mut encoded = Self {
            bytes: Vec::new(),
            total_bytes: 0,
            limit,
        };
        serde_json::to_writer(&mut encoded, value)?;
        Ok(encoded)
    }

    pub(crate) fn fits(&self) -> bool {
        self.total_bytes <= self.limit
    }

    pub(crate) fn line(value: &impl serde::Serialize, limit: usize) -> io::Result<Self> {
        let mut encoded = Self::encode(value, limit)?;
        encoded.write_all(b"\n")?;
        Ok(encoded)
    }
}

impl Write for BoundedJson {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.total_bytes = self.total_bytes.saturating_add(buffer.len());
        let remaining = self.limit - self.bytes.len();
        self.bytes
            .extend_from_slice(&buffer[..remaining.min(buffer.len())]);
        Ok(buffer.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
