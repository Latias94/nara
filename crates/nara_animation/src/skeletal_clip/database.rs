use super::*;

/// Validated `PBCK` bulk transform page mounted into a [`PoseDatabaseAsset`] stream.
#[derive(Clone, Debug)]
pub struct BulkChunkAsset {
    bytes: Arc<[u8]>,
    limits: DatabaseLimits,
    chunk_id: u32,
    tier: BulkTier,
    database_hash: u32,
    content_hash: u32,
}

impl PartialEq for BulkChunkAsset {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.chunk_id == other.chunk_id
            && self.tier == other.tier
            && self.database_hash == other.database_hash
            && self.content_hash == other.content_hash
    }
}

impl Eq for BulkChunkAsset {}

impl BulkChunkAsset {
    /// Parses and validates an owned `PBCK` chunk page using default limits.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, DatabaseError> {
        Self::from_bytes_with_limits(bytes, DatabaseLimits::default())
    }

    /// Parses and validates an owned `PBCK` chunk page under explicit limits.
    pub fn from_bytes_with_limits(
        bytes: impl Into<Arc<[u8]>>,
        limits: DatabaseLimits,
    ) -> Result<Self, DatabaseError> {
        let bytes = bytes.into();
        let view = BulkChunkView::parse_with_limits(&bytes, limits)?;
        Ok(Self {
            chunk_id: view.chunk_id(),
            tier: view.tier(),
            database_hash: view.database_hash(),
            content_hash: view.content_hash(),
            limits: DatabaseLimits {
                verify_checksum: false,
                ..limits
            },
            bytes,
        })
    }

    /// Borrows a zero-copy validated [`prepose::BulkChunkView`].
    #[inline]
    #[must_use]
    pub fn view(&self) -> BulkChunkView<'_> {
        BulkChunkView::parse_with_limits(&self.bytes, self.limits)
            .expect("BulkChunkAsset bytes were validated on construction")
    }

    #[must_use]
    pub const fn chunk_id(&self) -> u32 {
        self.chunk_id
    }

    #[must_use]
    pub const fn tier(&self) -> BulkTier {
        self.tier
    }

    #[must_use]
    pub const fn database_hash(&self) -> u32 {
        self.database_hash
    }

    #[must_use]
    pub const fn content_hash(&self) -> u32 {
        self.content_hash
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Deterministic resident-page table implementing [`prepose::ChunkProvider`].
#[derive(Clone, Debug, Default)]
pub struct MountedChunkProvider {
    chunks: BTreeMap<u32, BulkChunkAsset>,
}

impl MountedChunkProvider {
    /// Creates an empty resident-chunk cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            chunks: BTreeMap::new(),
        }
    }

    /// Mounts a validated bulk chunk under its `chunk_id()`.
    pub fn mount(&mut self, chunk: BulkChunkAsset) -> Option<BulkChunkAsset> {
        self.chunks.insert(chunk.chunk_id(), chunk)
    }

    /// Evicts a mounted chunk page (hot anchors remain available for seamless fallback).
    pub fn evict(&mut self, chunk_id: u32) -> Option<BulkChunkAsset> {
        self.chunks.remove(&chunk_id)
    }

    /// Number of currently resident bulk pages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Whether no bulk pages are currently mounted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
}

impl ChunkProvider for MountedChunkProvider {
    fn get_chunk(&self, chunk_id: u32) -> Option<BulkChunkView<'_>> {
        self.chunks.get(&chunk_id).map(BulkChunkAsset::view)
    }
}

/// Four-byte magic for Nara's cooked pose-database envelope (`NPDB` v1) carrying ordered hot
/// fallback `PCLIP` product references alongside the validated `PDB0` directory payload.
pub const POSE_DATABASE_COOKED_MAGIC: &[u8; 4] = b"NPDB";
/// Current cooked pose-database envelope format version.
pub const POSE_DATABASE_COOKED_VERSION: u16 = 1;

/// Validated `PDB0` streaming pose database directory backed by `prepose 0.3.0`, optionally paired
/// with its ordered cooked hot fallback `PCLIP` product references (`NPDB` v1).
#[derive(Clone, Debug)]
pub struct PoseDatabaseAsset {
    bytes: Arc<[u8]>,
    hot_clips: Arc<[nara_asset::AssetProductRef]>,
    limits: DatabaseLimits,
    clip_count: u32,
    chunk_count: u32,
    content_hash: u32,
}

impl PartialEq for PoseDatabaseAsset {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.hot_clips == other.hot_clips
            && self.clip_count == other.clip_count
            && self.chunk_count == other.chunk_count
            && self.content_hash == other.content_hash
    }
}

impl Eq for PoseDatabaseAsset {}

impl PoseDatabaseAsset {
    /// Zero-copy validation of either a cooked `NPDB` v1 envelope or a raw `PDB0` directory using
    /// default limits.
    pub fn validate_bytes(bytes: &[u8]) -> Result<(), DatabaseError> {
        Self::validate_bytes_with_limits(bytes, DatabaseLimits::default())
    }

    /// Zero-copy validation of either a cooked `NPDB` v1 envelope or a raw `PDB0` directory under
    /// explicit resource limits.
    pub fn validate_bytes_with_limits(
        bytes: &[u8],
        limits: DatabaseLimits,
    ) -> Result<(), DatabaseError> {
        if bytes.starts_with(POSE_DATABASE_COOKED_MAGIC) {
            Self::decode_cooked_parts(bytes, limits).map(|_| ())
        } else {
            DatabaseView::parse_with_limits(bytes, limits).map(|_| ())
        }
    }

    /// Parses and validates an owned raw `PDB0` directory using default limits.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, DatabaseError> {
        Self::from_bytes_with_limits(bytes, DatabaseLimits::default())
    }

    /// Parses and validates an owned raw `PDB0` directory under explicit limits.
    pub fn from_bytes_with_limits(
        bytes: impl Into<Arc<[u8]>>,
        limits: DatabaseLimits,
    ) -> Result<Self, DatabaseError> {
        let bytes = bytes.into();
        let view = DatabaseView::parse_with_limits(&bytes, limits)?;
        Ok(Self {
            clip_count: view.clip_count(),
            chunk_count: view.chunk_count(),
            content_hash: view.content_hash(),
            hot_clips: Arc::from([]),
            limits: DatabaseLimits {
                verify_checksum: false,
                ..limits
            },
            bytes,
        })
    }

    /// Parses a cooked `NPDB` v1 envelope (carrying ordered hot fallback `PCLIP` product
    /// references) using default limits.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, DatabaseError> {
        Self::from_cooked_with_limits(bytes, DatabaseLimits::default())
    }

    /// Parses a cooked `NPDB` v1 envelope under explicit resource limits.
    ///
    /// Raw `PDB0` payloads must use [`Self::from_bytes`] or [`Self::from_bytes_with_limits`].
    pub fn from_cooked_with_limits(
        bytes: &[u8],
        limits: DatabaseLimits,
    ) -> Result<Self, DatabaseError> {
        let (hot_clips, pdb0_slice) = Self::decode_cooked_parts(bytes, limits)?;
        let db = Self::from_bytes_with_limits(pdb0_slice, limits)?;
        db.with_hot_clips(hot_clips)
    }

    fn decode_cooked_parts(
        bytes: &[u8],
        limits: DatabaseLimits,
    ) -> Result<(Vec<nara_asset::AssetProductRef>, &[u8]), DatabaseError> {
        if bytes.len() > limits.max_bytes {
            return Err(DatabaseError::LimitExceeded);
        }
        use DatabaseError::{InvalidLayout, InvalidLength};
        if bytes.len() < 14 {
            return Err(InvalidLength);
        }
        let mut reader = nara_core::wire::ByteReader::new(bytes);
        let length_error = |_| InvalidLength;
        if reader.take(4).map_err(length_error)? != POSE_DATABASE_COOKED_MAGIC {
            return Err(DatabaseError::InvalidMagic);
        }
        if reader.u16().map_err(length_error)? != POSE_DATABASE_COOKED_VERSION {
            return Err(DatabaseError::UnsupportedVersion);
        }
        let count = reader.u32().map_err(length_error)?;
        if count > limits.max_clips {
            return Err(DatabaseError::LimitExceeded);
        }
        let len = (count as usize).checked_mul(32).ok_or(InvalidLength)?;
        let products = reader.take(len).map_err(length_error)?;
        let size = reader.u32().map_err(length_error)? as usize;
        let directory = reader.take(size).map_err(length_error)?;
        reader.finish().map_err(length_error)?;
        if DatabaseView::parse_with_limits(directory, limits)?.clip_count() != count {
            return Err(InvalidLayout);
        }
        let mut clips = Vec::new();
        clips
            .try_reserve_exact(count as usize)
            .map_err(|_| DatabaseError::LimitExceeded)?;
        for &raw in products.as_chunks::<32>().0 {
            clips.push(nara_asset::AssetProductRef::from_bytes(raw).map_err(|_| InvalidLayout)?);
        }
        Ok((clips, directory))
    }

    /// Attaches the ordered hot fallback `PCLIP` product references (`0..clip_count()`) to this
    /// pose database. Returns [`DatabaseError::InvalidLayout`] if the count does not match
    /// [`Self::clip_count`].
    pub fn with_hot_clips(
        mut self,
        hot_clips: impl Into<Arc<[nara_asset::AssetProductRef]>>,
    ) -> Result<Self, DatabaseError> {
        let hot_clips = hot_clips.into();
        if hot_clips.len() != self.clip_count as usize {
            return Err(DatabaseError::InvalidLayout);
        }
        self.hot_clips = hot_clips;
        Ok(self)
    }

    /// Encodes this pose database and its ordered hot fallback `PCLIP` product references as an
    /// `NPDB` v1 cooked payload. Requires `self.hot_clips().len() == self.clip_count() as usize`.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, DatabaseError> {
        if self.hot_clips.len() != self.clip_count as usize {
            return Err(DatabaseError::InvalidLayout);
        }
        let pdb0_len = u32::try_from(self.bytes.len()).map_err(|_| DatabaseError::LimitExceeded)?;
        let total = 14_usize
            .checked_add(self.hot_clips.len().saturating_mul(32))
            .and_then(|n| n.checked_add(self.bytes.len()))
            .ok_or(DatabaseError::LimitExceeded)?;
        if total > self.limits.max_bytes {
            return Err(DatabaseError::LimitExceeded);
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(POSE_DATABASE_COOKED_MAGIC);
        out.extend_from_slice(&POSE_DATABASE_COOKED_VERSION.to_le_bytes());
        out.extend_from_slice(&self.clip_count.to_le_bytes());
        for product in self.hot_clips.iter() {
            out.extend_from_slice(&product.to_bytes());
        }
        out.extend_from_slice(&pdb0_len.to_le_bytes());
        out.extend_from_slice(&self.bytes);
        Ok(out)
    }

    /// Ordered hot fallback `PCLIP` product references indexed by `clip_id` (`0..clip_count()`).
    /// Empty for bare raw `PDB0` assets decoded without an `NPDB` envelope.
    #[must_use]
    pub fn hot_clips(&self) -> &[nara_asset::AssetProductRef] {
        &self.hot_clips
    }

    /// Expected `PCLIP` header `content_hash` stored in the `PDB0` clip table for `clip_id`.
    #[must_use]
    pub fn clip_content_hash(&self, clip_id: u32) -> Option<u32> {
        self.clip_word(clip_id, 0)
    }

    /// Expected `PCLIP` `segment_count` stored in the `PDB0` clip table for `clip_id`.
    #[must_use]
    pub fn clip_segment_count(&self, clip_id: u32) -> Option<u32> {
        self.clip_word(clip_id, 2)
    }

    fn clip_word(&self, id: u32, word: usize) -> Option<u32> {
        if id >= self.clip_count {
            return None;
        }
        let entry = (id as usize).checked_mul(16)?.checked_add(64)?;
        let bytes = self
            .bytes
            .get(entry..)?
            .get(word * 4..)?
            .first_chunk::<4>()?;
        Some(u32::from_le_bytes(*bytes))
    }

    /// Verifies that `hot_clip` matches the `PDB0` directory entry (`content_hash` and
    /// `segment_count`) for `clip_id`, matching `prepose::DatabaseView`'s runtime binding contract.
    pub fn validate_hot_clip(
        &self,
        clip_id: u32,
        hot_clip: &SkeletalClipAsset,
    ) -> Result<(), SampleError> {
        let Some(expected_hash) = self.clip_content_hash(clip_id) else {
            return Err(SampleError::IncompatibleBinding);
        };
        let Some(expected_segments) = self.clip_segment_count(clip_id) else {
            return Err(SampleError::IncompatibleBinding);
        };
        let header = hot_clip.header();
        if header.content_hash != expected_hash || header.segment_count != expected_segments {
            return Err(SampleError::IncompatibleBinding);
        }
        Ok(())
    }

    /// Borrows a zero-copy validated [`prepose::DatabaseView`].
    #[inline]
    #[must_use]
    pub fn view(&self) -> DatabaseView<'_> {
        DatabaseView::parse_with_limits(&self.bytes, self.limits)
            .expect("PoseDatabaseAsset bytes were validated on construction")
    }

    /// Underlying immutable `PDB0` directory bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Number of hot clips indexed in this database.
    #[must_use]
    pub const fn clip_count(&self) -> u32 {
        self.clip_count
    }

    /// Number of independently streamable `PBCK` bulk pages.
    #[must_use]
    pub const fn chunk_count(&self) -> u32 {
        self.chunk_count
    }

    /// Database directory CRC32C checksum referenced by every `PBCK` page.
    #[must_use]
    pub const fn content_hash(&self) -> u32 {
        self.content_hash
    }

    /// Returns the streaming priority tier for `chunk_id`.
    #[must_use]
    pub fn chunk_tier(&self, chunk_id: u32) -> Option<BulkTier> {
        self.view().chunk_tier(chunk_id)
    }

    /// Returns the padded byte length of `chunk_id` for I/O scheduling.
    #[must_use]
    pub fn chunk_byte_len(&self, chunk_id: u32) -> Option<usize> {
        self.view().chunk_byte_len(chunk_id)
    }

    /// Returns the chunk ID owning `(clip_id, segment)`.
    #[must_use]
    pub fn segment_chunk_id(&self, clip_id: u32, segment: u32) -> Option<u32> {
        self.view().segment_chunk_id(clip_id, segment)
    }

    /// Samples a database clip directly into a contiguous 48-byte `afterpose::Transform` buffer,
    /// seamlessly using resident `PBCK` chunks or falling back to `hot_clip` anchors.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_into_afterpose(
        &self,
        clip_id: u32,
        hot_clip: &SkeletalClipAsset,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        chunks: &(impl ChunkProvider + ?Sized),
        out: &mut [afterpose::Transform],
    ) -> Result<SampleTier, SampleError> {
        let time = hot_clip.sample_time(seconds)?;
        let mut writer = AfterposePoseWriter(out);
        self.view().sample_pose_writer(
            clip_id,
            hot_clip.view(),
            time,
            binding,
            rest,
            chunks,
            &mut writer,
        )
    }
}
