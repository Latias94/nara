//! Unified CPU/GPU/browser memory accounting, hard-cap admission, and pressure hysteresis.

use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

/// Broad address-space class separating linear RAM, GPU VRAM, and external browser allocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryDomainClass {
    /// Process-local linear heap allocations (shared by Wasm32's 4 GiB address space).
    CpuLinear,
    /// Resident GPU buffers, sampled textures, render targets, and pools.
    GpuResident,
    /// Browser-managed external allocations outside Wasm linear memory (e.g., WebAudio / codecs).
    BrowserExternal,
}

/// Subsystem memory domain tracked by [`MemoryLedger`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MemoryDomain {
    CpuSegmentCache = 0,
    CpuAudioPcm = 1,
    CpuImageDecode = 2,
    CpuSceneStaging = 3,
    GpuSampledImages = 4,
    GpuTransientTargets = 5,
    GpuMeshPool = 6,
    GpuFrameRing = 7,
    GpuScalarAtlas = 8,
    BrowserMediaBuffer = 9,
}

impl MemoryDomain {
    pub const COUNT: usize = 10;

    pub const ALL: [Self; Self::COUNT] = [
        Self::CpuSegmentCache,
        Self::CpuAudioPcm,
        Self::CpuImageDecode,
        Self::CpuSceneStaging,
        Self::GpuSampledImages,
        Self::GpuTransientTargets,
        Self::GpuMeshPool,
        Self::GpuFrameRing,
        Self::GpuScalarAtlas,
        Self::BrowserMediaBuffer,
    ];

    #[must_use]
    pub const fn class(self) -> MemoryDomainClass {
        match self {
            Self::CpuSegmentCache
            | Self::CpuAudioPcm
            | Self::CpuImageDecode
            | Self::CpuSceneStaging => MemoryDomainClass::CpuLinear,
            Self::GpuSampledImages
            | Self::GpuTransientTargets
            | Self::GpuMeshPool
            | Self::GpuFrameRing
            | Self::GpuScalarAtlas => MemoryDomainClass::GpuResident,
            Self::BrowserMediaBuffer => MemoryDomainClass::BrowserExternal,
        }
    }

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Memory pressure tier with hysteresis bands to prevent streaming oscillation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum MemoryPressureLevel {
    /// Below 75% (exits Elevated below 65%).
    #[default]
    Nominal = 0,
    /// Between 75% and 90% (exits Critical below 80%).
    Elevated = 1,
    /// At or above 90% of class cap.
    Critical = 2,
}

impl MemoryPressureLevel {
    const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Elevated,
            2 => Self::Critical,
            _ => Self::Nominal,
        }
    }

    /// Evaluates the next pressure tier using hysteresis thresholds:
    /// - Enter `Critical` at `>= 90%`, exit below `80%`.
    /// - Enter `Elevated` at `>= 75%`, exit below `65%`.
    #[must_use]
    pub const fn transition(self, used: u64, cap: u64) -> Self {
        if cap == 0 {
            return if used > 0 {
                Self::Critical
            } else {
                Self::Nominal
            };
        }
        // Use u128 to avoid overflow for large byte caps.
        let used_pct_x100 = (used as u128).saturating_mul(100);
        let c = cap as u128;
        if used_pct_x100 >= c.saturating_mul(90) {
            return Self::Critical;
        }
        match self {
            Self::Critical => {
                if used_pct_x100 >= c.saturating_mul(80) {
                    Self::Critical
                } else if used_pct_x100 >= c.saturating_mul(65) {
                    Self::Elevated
                } else {
                    Self::Nominal
                }
            }
            Self::Elevated => {
                if used_pct_x100 >= c.saturating_mul(65) {
                    Self::Elevated
                } else {
                    Self::Nominal
                }
            }
            Self::Nominal => {
                if used_pct_x100 >= c.saturating_mul(75) {
                    Self::Elevated
                } else {
                    Self::Nominal
                }
            }
        }
    }
}

/// Platform-tiered hard caps for CPU linear heap and GPU resident budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryCeilingProfile {
    /// Native desktop ceiling (4 GiB CPU linear, 2 GiB GPU resident).
    Desktop,
    /// Standard WebGPU browser ceiling (512 MiB CPU linear, 512 MiB GPU resident = 1 GiB).
    WasmStandard,
    /// Constrained mobile/Safari Wasm ceiling (256 MiB CPU linear, 256 MiB GPU resident = 512 MiB).
    WasmConstrained,
    /// Compact deterministic test profile (64 MiB CPU linear, 64 MiB GPU resident).
    MinimalTest,
    /// Explicit host-defined ceilings.
    Custom {
        cpu_linear_cap_bytes: u64,
        gpu_resident_cap_bytes: u64,
    },
}

impl Default for MemoryCeilingProfile {
    fn default() -> Self {
        Self::for_target()
    }
}

impl MemoryCeilingProfile {
    /// Returns [`Self::WasmStandard`] on `wasm32` and [`Self::Desktop`] on native targets.
    #[must_use]
    pub const fn for_target() -> Self {
        #[cfg(target_family = "wasm")]
        {
            Self::WasmStandard
        }
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Desktop
        }
    }

    #[must_use]
    pub const fn cpu_linear_cap_bytes(self) -> u64 {
        const MIB: u64 = 1024 * 1024;
        match self {
            Self::Desktop => 4096 * MIB,
            Self::WasmStandard => 512 * MIB,
            Self::WasmConstrained => 256 * MIB,
            Self::MinimalTest => 64 * MIB,
            Self::Custom {
                cpu_linear_cap_bytes,
                ..
            } => cpu_linear_cap_bytes,
        }
    }

    #[must_use]
    pub const fn gpu_resident_cap_bytes(self) -> u64 {
        const MIB: u64 = 1024 * 1024;
        match self {
            Self::Desktop => 2048 * MIB,
            Self::WasmStandard => 512 * MIB,
            Self::WasmConstrained => 256 * MIB,
            Self::MinimalTest => 64 * MIB,
            Self::Custom {
                gpu_resident_cap_bytes,
                ..
            } => gpu_resident_cap_bytes,
        }
    }
}

/// Returns committed Wasm32 linear memory bytes via `memory.size(0)` (64 KiB pages), or `None` on
/// native targets. Zero `web-sys` dependency.
#[must_use]
pub fn wasm32_linear_heap_committed_bytes() -> Option<u64> {
    #[cfg(target_arch = "wasm32")]
    {
        let pages = core::arch::wasm32::memory_size(0) as u64;
        Some(pages.saturating_mul(65_536))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

/// Point-in-time read-only snapshot of [`MemoryLedger`] totals, caps, and pressure tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryLedgerSnapshot {
    pub profile: MemoryCeilingProfile,
    pub domain_bytes: [u64; MemoryDomain::COUNT],
    pub cpu_linear_used: u64,
    pub cpu_linear_cap: u64,
    pub cpu_pressure: MemoryPressureLevel,
    pub gpu_resident_used: u64,
    pub gpu_resident_cap: u64,
    pub gpu_pressure: MemoryPressureLevel,
    pub browser_external_used: u64,
    pub wasm32_linear_committed_bytes: Option<u64>,
}

impl MemoryLedgerSnapshot {
    #[must_use]
    pub const fn domain_bytes(&self, domain: MemoryDomain) -> u64 {
        self.domain_bytes[domain.index()]
    }
}

struct MemoryLedgerInner {
    profile: MemoryCeilingProfile,
    cpu_linear_cap: u64,
    gpu_resident_cap: u64,
    domains: [AtomicU64; MemoryDomain::COUNT],
    cpu_linear_used: AtomicU64,
    gpu_resident_used: AtomicU64,
    browser_external_used: AtomicU64,
    cpu_pressure: AtomicU8,
    gpu_pressure: AtomicU8,
}

impl MemoryLedgerInner {
    fn class_counter(&self, class: MemoryDomainClass) -> &AtomicU64 {
        match class {
            MemoryDomainClass::CpuLinear => &self.cpu_linear_used,
            MemoryDomainClass::GpuResident => &self.gpu_resident_used,
            MemoryDomainClass::BrowserExternal => &self.browser_external_used,
        }
    }

    fn refresh_pressure(&self, class: MemoryDomainClass) -> MemoryPressureLevel {
        let (used_atom, cap, pressure_atom) = match class {
            MemoryDomainClass::CpuLinear => (
                &self.cpu_linear_used,
                self.cpu_linear_cap,
                &self.cpu_pressure,
            ),
            MemoryDomainClass::GpuResident => (
                &self.gpu_resident_used,
                self.gpu_resident_cap,
                &self.gpu_pressure,
            ),
            MemoryDomainClass::BrowserExternal => return MemoryPressureLevel::Nominal,
        };
        let mut current = pressure_atom.load(Ordering::Acquire);
        loop {
            let used = used_atom.load(Ordering::Acquire);
            let next = MemoryPressureLevel::from_u8(current).transition(used, cap) as u8;
            if next == current {
                return MemoryPressureLevel::from_u8(current);
            }
            match pressure_atom.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return MemoryPressureLevel::from_u8(next),
                Err(observed) => current = observed,
            }
        }
    }
}

/// Process- or app-scoped unified memory admission ledger with RAII reservations.
#[derive(Clone)]
pub struct MemoryLedger(Arc<MemoryLedgerInner>);

impl Default for MemoryLedger {
    fn default() -> Self {
        Self::new(MemoryCeilingProfile::for_target())
    }
}

impl std::fmt::Debug for MemoryLedger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryLedger")
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl MemoryLedger {
    #[must_use]
    pub fn new(profile: MemoryCeilingProfile) -> Self {
        Self(Arc::new(MemoryLedgerInner {
            profile,
            cpu_linear_cap: profile.cpu_linear_cap_bytes(),
            gpu_resident_cap: profile.gpu_resident_cap_bytes(),
            domains: std::array::from_fn(|_| AtomicU64::new(0)),
            cpu_linear_used: AtomicU64::new(0),
            gpu_resident_used: AtomicU64::new(0),
            browser_external_used: AtomicU64::new(0),
            cpu_pressure: AtomicU8::new(MemoryPressureLevel::Nominal as u8),
            gpu_pressure: AtomicU8::new(MemoryPressureLevel::Nominal as u8),
        }))
    }

    #[must_use]
    pub fn profile(&self) -> MemoryCeilingProfile {
        self.0.profile
    }

    /// Atomically reserves `bytes` under `domain`, failing with `None` if the domain's class cap
    /// would be exceeded. `BrowserExternal` allocations have no linear-heap cap and always admit.
    #[must_use]
    pub fn try_reserve(&self, domain: MemoryDomain, bytes: u64) -> Option<MemoryReservation> {
        let class = domain.class();
        let cap = match class {
            MemoryDomainClass::CpuLinear => Some(self.0.cpu_linear_cap),
            MemoryDomainClass::GpuResident => Some(self.0.gpu_resident_cap),
            MemoryDomainClass::BrowserExternal => None,
        };
        if let Some(cap) = cap {
            let counter = self.0.class_counter(class);
            counter
                .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(bytes).filter(|&next| next <= cap)
                })
                .ok()?;
        } else {
            self.0
                .browser_external_used
                .fetch_add(bytes, Ordering::AcqRel);
        }
        self.0.domains[domain.index()].fetch_add(bytes, Ordering::AcqRel);
        self.0.refresh_pressure(class);
        Some(MemoryReservation(Arc::new(ReservedMemory {
            ledger: Arc::clone(&self.0),
            domain,
            bytes,
        })))
    }

    /// Records already-committed allocations (for telemetry/pressure visibility without rejecting).
    #[must_use]
    pub fn record_unbounded(&self, domain: MemoryDomain, bytes: u64) -> MemoryReservation {
        let class = domain.class();
        self.0
            .class_counter(class)
            .fetch_add(bytes, Ordering::AcqRel);
        self.0.domains[domain.index()].fetch_add(bytes, Ordering::AcqRel);
        self.0.refresh_pressure(class);
        MemoryReservation(Arc::new(ReservedMemory {
            ledger: Arc::clone(&self.0),
            domain,
            bytes,
        }))
    }

    #[must_use]
    pub fn domain_used(&self, domain: MemoryDomain) -> u64 {
        self.0.domains[domain.index()].load(Ordering::Acquire)
    }

    #[must_use]
    pub fn class_used(&self, class: MemoryDomainClass) -> u64 {
        self.0.class_counter(class).load(Ordering::Acquire)
    }

    #[must_use]
    pub fn pressure(&self, class: MemoryDomainClass) -> MemoryPressureLevel {
        self.0.refresh_pressure(class)
    }

    #[must_use]
    pub fn snapshot(&self) -> MemoryLedgerSnapshot {
        let mut domain_bytes = [0u64; MemoryDomain::COUNT];
        for domain in MemoryDomain::ALL {
            domain_bytes[domain.index()] = self.domain_used(domain);
        }
        let cpu_pressure = self.0.refresh_pressure(MemoryDomainClass::CpuLinear);
        let gpu_pressure = self.0.refresh_pressure(MemoryDomainClass::GpuResident);
        MemoryLedgerSnapshot {
            profile: self.0.profile,
            domain_bytes,
            cpu_linear_used: self.0.cpu_linear_used.load(Ordering::Acquire),
            cpu_linear_cap: self.0.cpu_linear_cap,
            cpu_pressure,
            gpu_resident_used: self.0.gpu_resident_used.load(Ordering::Acquire),
            gpu_resident_cap: self.0.gpu_resident_cap,
            gpu_pressure,
            browser_external_used: self.0.browser_external_used.load(Ordering::Acquire),
            wasm32_linear_committed_bytes: wasm32_linear_heap_committed_bytes(),
        }
    }
}

/// RAII memory reservation. Clones share one underlying charge until the final clone drops.
#[derive(Clone)]
pub struct MemoryReservation(Arc<ReservedMemory>);

impl MemoryReservation {
    #[must_use]
    pub fn domain(&self) -> MemoryDomain {
        self.0.domain
    }

    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.0.bytes
    }
}

impl std::fmt::Debug for MemoryReservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryReservation")
            .field("domain", &self.0.domain)
            .field("bytes", &self.0.bytes)
            .finish()
    }
}

struct ReservedMemory {
    ledger: Arc<MemoryLedgerInner>,
    domain: MemoryDomain,
    bytes: u64,
}

impl Drop for ReservedMemory {
    fn drop(&mut self) {
        let class = self.domain.class();
        self.ledger.domains[self.domain.index()].fetch_sub(self.bytes, Ordering::AcqRel);
        self.ledger
            .class_counter(class)
            .fetch_sub(self.bytes, Ordering::AcqRel);
        self.ledger.refresh_pressure(class);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_hysteresis_prevents_boundary_oscillation() {
        let cap = 1000;
        let mut p = MemoryPressureLevel::Nominal;
        p = p.transition(749, cap);
        assert_eq!(p, MemoryPressureLevel::Nominal);
        p = p.transition(750, cap);
        assert_eq!(p, MemoryPressureLevel::Elevated);
        // Dropping to 70% stays Elevated (above 65% exit threshold).
        p = p.transition(700, cap);
        assert_eq!(p, MemoryPressureLevel::Elevated);
        // Dropping below 65% returns to Nominal.
        p = p.transition(649, cap);
        assert_eq!(p, MemoryPressureLevel::Nominal);
        // Entering Critical at >= 90%.
        p = p.transition(900, cap);
        assert_eq!(p, MemoryPressureLevel::Critical);
        // Dropping to 85% stays Critical (above 80% exit threshold).
        p = p.transition(850, cap);
        assert_eq!(p, MemoryPressureLevel::Critical);
        // Dropping to 79% steps down to Elevated.
        p = p.transition(790, cap);
        assert_eq!(p, MemoryPressureLevel::Elevated);
    }

    #[test]
    fn ledger_enforces_hard_cap_and_releases_on_last_clone_drop() {
        let ledger = MemoryLedger::new(MemoryCeilingProfile::Custom {
            cpu_linear_cap_bytes: 1000,
            gpu_resident_cap_bytes: 500,
        });
        let a = ledger
            .try_reserve(MemoryDomain::CpuSegmentCache, 750)
            .unwrap();
        assert_eq!(
            ledger.pressure(MemoryDomainClass::CpuLinear),
            MemoryPressureLevel::Elevated
        );
        // Rejects overshoot beyond hard cap without mutating counters.
        assert!(ledger.try_reserve(MemoryDomain::CpuAudioPcm, 251).is_none());
        assert_eq!(ledger.class_used(MemoryDomainClass::CpuLinear), 750);

        // GPU cap is strictly separate from CPU cap.
        let g = ledger
            .try_reserve(MemoryDomain::GpuSampledImages, 450)
            .unwrap();
        assert_eq!(
            ledger.pressure(MemoryDomainClass::GpuResident),
            MemoryPressureLevel::Critical
        );
        assert!(ledger.try_reserve(MemoryDomain::GpuMeshPool, 51).is_none());

        // Cloning shares one charge until final drop.
        let a_clone = a.clone();
        drop(a);
        assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), 750);
        drop(a_clone);
        assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), 0);
        assert_eq!(
            ledger.pressure(MemoryDomainClass::CpuLinear),
            MemoryPressureLevel::Nominal
        );
        drop(g);
        assert_eq!(ledger.class_used(MemoryDomainClass::GpuResident), 0);
    }
}
