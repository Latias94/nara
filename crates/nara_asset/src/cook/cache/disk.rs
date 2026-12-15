use std::{
    fs::{File, Metadata, TryLockError},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    time::{Duration, SystemTime},
};

use nara_core::AssetId;

use crate::{
    ImportedBundle,
    importer::project_dependencies::DependencyManifest,
    source::{
        SourceDirectory,
        directory::{CacheFileAccess, same_file, single_link},
    },
};

use super::{
    ImportCacheKey, ImportCacheOptions, STAGING_PREFIX, bundle, lock_with_stop, manifest,
    missing_as_none,
};

const MAGIC: &[u8; 4] = b"NIC1";
const HEADER_BYTES: usize = MAGIC.len() + blake3::OUT_LEN;
const MAX_PAYLOAD_BYTES: u64 = bundle::MAX_BUNDLE_BYTES + manifest::MAX_MANIFEST_BYTES;

pub(super) struct Staging<'a> {
    directory: &'a SourceDirectory,
    name: String,
    file: File,
    published: bool,
}

impl<'a> Staging<'a> {
    fn create(directory: &'a SourceDirectory) -> io::Result<Self> {
        for _ in 0..8 {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            let name = format!("{STAGING_PREFIX}{:032x}", u128::from_ne_bytes(random));
            let file = match directory.open_file_with(&name, CacheFileAccess::Stage) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                result => result?,
            };
            let staging = Self {
                directory,
                name,
                file,
                published: false,
            };
            staging.file.try_lock().map_err(|error| match error {
                TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
                TryLockError::Error(error) => error,
            })?;
            return Ok(staging);
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    pub(super) fn write(
        directory: &'a SourceDirectory,
        key: ImportCacheKey,
        dependencies: &DependencyManifest,
        bundle: &ImportedBundle,
    ) -> io::Result<Self> {
        let mut staging = Self::create(directory)?;
        let file = &mut staging.file;
        file.write_all(&[0; HEADER_BYTES])?;
        let checksum = {
            let mut output = Checksummed {
                inner: BufWriter::new(&mut *file),
                hash: key.checksum(),
            };
            manifest::write(&mut output, dependencies)?;
            bundle::write(&mut output, bundle)?;
            output.flush()?;
            output.hash.finalize()
        };
        file.rewind()?;
        file.write_all(MAGIC)?;
        file.write_all(checksum.as_bytes())?;
        file.sync_all()?;
        Ok(staging)
    }

    pub(super) fn publish(&mut self, name: &str, replace: bool) -> io::Result<()> {
        if replace {
            missing_as_none(self.directory.file_entry(name))?;
        }
        self.directory
            .publish_staging(&self.file, &self.name, name, replace)?;
        self.published = true;
        let _ = self.file.unlock();
        self.directory.sync_entries()
    }

    pub(super) fn publish_if_absent(&mut self, name: &str) -> io::Result<bool> {
        match self.publish(name, false) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.directory.remove_staging(&self.file, &self.name);
        }
    }
}

pub(super) fn read_cached(
    directory: &SourceDirectory,
    key: ImportCacheKey,
    min_touch_interval: Duration,
    expected_source: Option<AssetId>,
    options: &mut ImportCacheOptions<'_>,
    accept_manifest: impl FnOnce(&DependencyManifest) -> io::Result<bool>,
) -> io::Result<Option<(ImportedBundle, DependencyManifest)>> {
    let name = key.filename();
    let Some(mut file) = missing_as_none(directory.open_file_with(&name, CacheFileAccess::Read))?
    else {
        return Ok(None);
    };
    lock_with_stop(|| file.try_lock_shared(), options)?;
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid cached import artifact '{name}': {reason}"),
        )
    };
    let metadata = file.metadata()?;
    let len = metadata
        .len()
        .checked_sub(HEADER_BYTES as u64)
        .filter(|len| *len <= MAX_PAYLOAD_BYTES)
        .ok_or_else(|| invalid("invalid length"))?;
    let mut header = [0; HEADER_BYTES];
    file.read_exact(&mut header).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid("truncated header")
        } else {
            error
        }
    })?;
    let (magic, checksum) = header.split_at(MAGIC.len());
    if magic != MAGIC {
        return Err(invalid("unknown format"));
    }
    // Verify the complete payload before consulting dependencies, using fixed-size scratch.
    let mut hash = key.checksum();
    let mut scratch = [0; 64 * 1024];
    let mut remaining = len;
    while remaining != 0 {
        options.check_stop()?;
        let count = file.read(&mut scratch[..remaining.min(64 * 1024) as usize])?;
        if count == 0 {
            return Err(invalid("payload length changed"));
        }
        hash.update(&scratch[..count]);
        remaining -= count as u64;
    }
    if file.read(&mut [0])? != 0 {
        return Err(invalid("payload length changed"));
    }
    if checksum != hash.finalize().as_bytes() {
        return Err(invalid("checksum mismatch"));
    }
    file.seek(SeekFrom::Start(HEADER_BYTES as u64))?;
    let mut decoded = Checksummed {
        inner: BufReader::new(&mut file),
        hash: key.checksum(),
    };
    let mut input = PayloadReader::new(&mut decoded, len);
    let decode_error = |error: io::Error| match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => invalid(&error.to_string()),
        _ => error,
    };
    let dependencies = manifest::read(&mut input).map_err(decode_error)?;
    if !accept_manifest(&dependencies)? {
        return Ok(None);
    }
    let bundle = bundle::read(&mut input, options).map_err(decode_error)?;
    if input.remaining() != 0 {
        return Err(invalid("trailing payload bytes"));
    }
    if checksum != decoded.hash.finalize().as_bytes() || decoded.read(&mut [0])? != 0 {
        return Err(invalid("payload changed during decode"));
    }
    if expected_source.is_some_and(|id| id != bundle.source_id()) {
        return Ok(None);
    }
    let now = SystemTime::now();
    if needs_touch(&metadata, now, min_touch_interval) && file.unlock().is_ok() {
        let _ = touch(directory, &name, &file, now, min_touch_interval);
    }
    Ok(Some((bundle, dependencies)))
}

fn touch(
    directory: &SourceDirectory,
    name: &str,
    read: &File,
    now: SystemTime,
    interval: Duration,
) -> io::Result<()> {
    let file = directory.open_file_with(name, CacheFileAccess::Touch)?;
    if same_file(read, &file)?
        && file.try_lock().is_ok()
        && single_link(&file)?
        && needs_touch(&file.metadata()?, now, interval)
    {
        file.set_modified(now)?;
    }
    Ok(())
}

fn needs_touch(metadata: &Metadata, now: SystemTime, min_interval: Duration) -> bool {
    metadata.modified().is_ok_and(|modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= min_interval)
    })
}

pub(super) struct PayloadReader<'a> {
    inner: &'a mut dyn Read,
    remaining: u64,
}

impl<'a> PayloadReader<'a> {
    pub(super) fn new(inner: &'a mut dyn Read, remaining: u64) -> Self {
        Self { inner, remaining }
    }

    pub(super) fn remaining(&self) -> u64 {
        self.remaining
    }

    fn read_exact(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() as u64)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        self.inner.read_exact(bytes)
    }
}

pub(super) fn read_array<const N: usize>(input: &mut PayloadReader<'_>) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn read_bytes(input: &mut PayloadReader<'_>, len: usize) -> io::Result<Vec<u8>> {
    if len as u64 > input.remaining() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(io::Error::other)?;
    bytes.resize(len, 0);
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

struct Checksummed<T> {
    inner: T,
    hash: blake3::Hasher,
}

impl<T: Read> Read for Checksummed<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(bytes)?;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }
}

impl<T: Write> Write for Checksummed<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
