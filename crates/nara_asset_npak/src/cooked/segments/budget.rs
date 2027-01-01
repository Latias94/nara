use super::{SegmentBudgetConfig, SegmentError, SegmentedArchive};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum SegmentMemory {
    Transfer,
    InputDecode,
    ResidentOutput,
    GpuStaging,
}

impl SegmentMemory {
    fn limit(self, config: SegmentBudgetConfig) -> usize {
        match self {
            SegmentMemory::Transfer => config.transfer_bytes,
            SegmentMemory::InputDecode => config.input_decode_bytes,
            SegmentMemory::ResidentOutput => config.resident_output_bytes,
            SegmentMemory::GpuStaging => config.gpu_staging_bytes,
        }
    }
}

struct LedgerBinding {
    ledger: nara_core::MemoryLedger,
    reservation: Option<nara_core::MemoryReservation>,
}

pub(super) struct Budgets {
    pub(super) config: SegmentBudgetConfig,
    used: [AtomicUsize; 4],
    ledger: Mutex<Option<LedgerBinding>>,
}

impl Budgets {
    pub(super) fn new(config: SegmentBudgetConfig) -> Self {
        Self {
            config,
            used: Default::default(),
            ledger: Mutex::new(None),
        }
    }

    fn sync_ledger(&self) {
        let mut guard = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(binding) = guard.as_mut() else {
            return;
        };
        let used = self.used[SegmentMemory::ResidentOutput as usize].load(Ordering::Acquire) as u64;
        if binding.reservation.as_ref().map_or(0, |r| r.bytes()) == used {
            return;
        }
        // Drop the previous reservation BEFORE recording the updated total so
        // MemoryDomain::CpuSegmentCache never transiently double-counts.
        binding.reservation = None;
        if used != 0 {
            binding.reservation = Some(
                binding
                    .ledger
                    .record_unbounded(nara_core::MemoryDomain::CpuSegmentCache, used),
            );
        }
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        memory: SegmentMemory,
        bytes: usize,
    ) -> Result<SegmentBudgetLease, SegmentError> {
        let limit = memory.limit(self.config);
        self.used[memory as usize]
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= limit)
            })
            .map_err(|_| SegmentError::Budget {
                memory,
                requested: bytes,
                limit,
            })?;
        if memory == SegmentMemory::ResidentOutput && bytes != 0 {
            self.sync_ledger();
        }
        Ok(SegmentBudgetLease {
            budgets: self.clone(),
            memory,
            bytes,
        })
    }
}

/// A reservation held until the transfer, resident storage, or GPU upload releases it.
#[must_use]
pub struct SegmentBudgetLease {
    budgets: Arc<Budgets>,
    memory: SegmentMemory,
    pub(super) bytes: usize,
}

impl SegmentBudgetLease {
    pub(super) fn split(&mut self, bytes: usize) -> Self {
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .expect("split bytes must not exceed segment budget lease");
        Self {
            budgets: self.budgets.clone(),
            memory: self.memory,
            bytes,
        }
    }
}

impl Drop for SegmentBudgetLease {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.budgets.used[self.memory as usize].fetch_sub(self.bytes, Ordering::AcqRel);
            if self.memory == SegmentMemory::ResidentOutput {
                self.budgets.sync_ledger();
            }
        }
    }
}

pub(in crate::cooked) struct SharedProductBacking {
    bytes: Box<[u8]>,
    _lease: SegmentBudgetLease,
}

/// Verified product bytes paired with their [`SegmentBudgetLease`].
///
/// Cloning shares one immutable backing and keeps its `ResidentOutput` budget accounted for until
/// the final consumer (including any external audio stream or streamable image mip provider) drops,
/// even after the originating segment is evicted from the archive cache.
#[derive(Clone)]
pub struct SharedProductBytes(Arc<SharedProductBacking>);

impl SharedProductBytes {
    pub(super) fn new(bytes: Vec<u8>, lease: SegmentBudgetLease) -> Self {
        Self(Arc::new(SharedProductBacking {
            bytes: bytes.into_boxed_slice(),
            _lease: lease,
        }))
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0.bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.bytes.is_empty()
    }

    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.0._lease.bytes
    }

    #[must_use]
    pub fn into_reopenable(self) -> Arc<dyn nara_core::ReopenableBytes> {
        Arc::new(self)
    }

    #[must_use]
    pub fn into_positional(self) -> Arc<dyn nara_core::PositionalRead> {
        Arc::new(self)
    }
}

impl AsRef<[u8]> for SharedProductBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::ops::Deref for SharedProductBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl std::fmt::Debug for SharedProductBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedProductBytes")
            .field("len", &self.len())
            .field("reserved_bytes", &self.reserved_bytes())
            .finish()
    }
}

impl nara_core::PositionalRead for SharedProductBytes {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "offset exceeds usize")
        })?;
        let end = start
            .checked_add(buf.len())
            .filter(|&end| end <= self.len())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "range exceeds shared segment product",
                )
            })?;
        buf.copy_from_slice(&self.as_slice()[start..end]);
        Ok(())
    }
}

impl nara_core::ReopenableBytes for SharedProductBytes {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn open_reader(&self) -> std::io::Result<Box<dyn nara_core::SeekableRead>> {
        Ok(Box::new(std::io::Cursor::new(self.clone())))
    }
}

impl SegmentedArchive {
    /// Associates a unified [`nara_core::MemoryLedger`] so resident segment bytes are mirrored
    /// into [`nara_core::MemoryDomain::CpuSegmentCache`] via RAII reservations.
    #[must_use]
    pub fn with_memory_ledger(self, ledger: nara_core::MemoryLedger) -> Self {
        self.attach_memory_ledger(&ledger);
        self
    }

    /// Attaches or replaces the [`nara_core::MemoryLedger`] mirrored by resident segment leases,
    /// rebinding any already-resident segment products without double-counting.
    pub fn attach_memory_ledger(&self, ledger: &nara_core::MemoryLedger) {
        {
            let mut guard = self
                .0
                .budgets
                .ledger
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Drop any previous ledger binding before mirroring into the new ledger.
            *guard = Some(LedgerBinding {
                ledger: ledger.clone(),
                reservation: None,
            });
        }
        self.0.budgets.sync_ledger();
    }

    pub fn budget_used(&self, memory: SegmentMemory) -> usize {
        self.0.budgets.used[memory as usize].load(Ordering::Acquire)
    }

    pub fn reserve_gpu_staging(&self, bytes: usize) -> Result<SegmentBudgetLease, SegmentError> {
        self.0.budgets.reserve(SegmentMemory::GpuStaging, bytes)
    }
}
