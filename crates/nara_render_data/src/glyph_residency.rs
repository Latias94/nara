//! CPU-side page ownership and submission leases. Page IDs are never recycled.
#![forbid(unsafe_code)]

use nara_core::MemoryPressureLevel;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlyphFontInstanceKey(pub [u8; 32]);

impl<T: Into<[u8; 32]>> From<T> for GlyphFontInstanceKey {
    fn from(id: T) -> Self {
        Self(id.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GlyphRasterLane {
    HintedCoverage,
    UnhintedCoverage,
    SignedDistanceField(SdfRaster),
    PixelCrisp,
    BitmapFont,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SdfRaster {
    distance_range_px_q6: u16,
    padding_px_q6: u16,
}
impl SdfRaster {
    pub fn distance_range_px_q6(self) -> u16 {
        self.distance_range_px_q6
    }
    pub fn padding_px_q6(self) -> u16 {
        self.padding_px_q6
    }
}
impl GlyphRasterLane {
    pub fn sdf(distance_range_px: f32, padding_px: f32) -> Result<Self, GlyphResidencyError> {
        let value = Self::SignedDistanceField(SdfRaster {
            distance_range_px_q6: q6(distance_range_px)?,
            padding_px_q6: q6(padding_px)?,
        });
        value.validate()?;
        Ok(value)
    }
    fn validate(self) -> Result<(), GlyphResidencyError> {
        if matches!(self, Self::SignedDistanceField(s) if s.distance_range_px_q6 == 0) {
            return Err(GlyphResidencyError::InvalidRaster);
        }
        Ok(())
    }
}

fn q6(px: f32) -> Result<u16, GlyphResidencyError> {
    let scaled = (px * 64.).round();
    if px >= 0. && scaled <= u16::MAX as f32 {
        Ok(scaled as u16)
    } else {
        Err(GlyphResidencyError::InvalidRaster)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlyphCacheKey {
    pub instance: GlyphFontInstanceKey,
    pub glyph_id: u32,
    pub lane: GlyphRasterLane,
    pub size_px_q6: u16,
    pub subpixel_phase: u8,
}
impl GlyphCacheKey {
    pub fn new(
        instance: GlyphFontInstanceKey,
        glyph_id: u32,
        lane: GlyphRasterLane,
        size_px: f32,
        subpixel_phase: u8,
    ) -> Result<Self, GlyphResidencyError> {
        lane.validate()?;
        let size_px_q6 = q6(size_px)?;
        if size_px_q6 == 0 {
            return Err(GlyphResidencyError::InvalidRaster);
        }
        Ok(Self {
            instance,
            glyph_id,
            lane,
            size_px_q6,
            subpixel_phase,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GlyphSubmissionId {
    pub epoch: u64,
    pub serial: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphPageRef {
    pub page_id: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlyphLaneMetrics {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub upload_bytes: u64,
    pub resident_bytes: u64,
    pub peak_resident_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlyphResidencyMetrics {
    pub generation: u64,
    pub resident_bytes: u64,
    pub peak_resident_bytes: u64,
    pub upload_bytes: u64,
    pub evictions: u64,
    pub active_submissions: usize,
    pub pinned_bytes: u64,
    pub peak_pinned_bytes: u64,
    pub retired_submissions: u64,
    lanes: [GlyphLaneMetrics; 5],
}

impl GlyphRasterLane {
    fn index(self) -> usize {
        match self {
            Self::HintedCoverage => 0,
            Self::SignedDistanceField(_) => 1,
            Self::UnhintedCoverage => 4,
            Self::PixelCrisp => 2,
            Self::BitmapFont => 3,
        }
    }
}
impl GlyphResidencyMetrics {
    /// All distance ranges share a single telemetry bucket.
    pub fn lane(&self, lane: GlyphRasterLane) -> &GlyphLaneMetrics {
        &self.lanes[lane.index()]
    }
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum GlyphResidencyError {
    #[error("invalid or unrepresentable glyph raster parameters")]
    InvalidRaster,
    #[error("a nonempty page must have unique keys from one instance and lane")]
    InvalidPage,
    #[error("glyph is already resident")]
    Duplicate,
    #[error("insufficient unpinned dynamic capacity")]
    Budget,
    #[error("page is absent or invalidated")]
    StalePage,
}

#[derive(Debug)]
struct Page {
    keys: BTreeSet<GlyphCacheKey>,
    bytes: u64,
    digest: Option<[u8; 32]>,
    last_use: u64,
    leases: usize,
    invalid: bool,
}

#[derive(Debug, Clone, Copy)]
struct PageCharge {
    bytes: u64,
    lane: usize,
    dynamic: bool,
}

/// Tracks immutable, single-instance pages in the owner's backing store.
/// Registration counts one upload per page. The dynamic limit excludes cooked
/// pages, but both contribute to resident bytes until their final lease retires.
/// A generation change invalidates all outstanding references. A fresh lookup
/// can recover a surviving page without a second upload.
#[derive(Debug, Clone, nara_ecs::Resource)]
pub struct GlyphResidencyCache(std::sync::Arc<std::sync::Mutex<GlyphPageStore>>);
impl Default for GlyphResidencyCache {
    fn default() -> Self {
        Self::new(32 * 1024 * 1024)
    }
}
impl GlyphResidencyCache {
    pub fn new(dynamic_budget_bytes: u64) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(
            GlyphPageStore::new(dynamic_budget_bytes),
        )))
    }
    /// Keep lookup, admission and pinning atomic with respect to GPU completions.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, GlyphPageStore> {
        loop {
            let mut store = match self.0.lock() {
                Ok(store) => return store,
                Err(error) => error.into_inner(),
            };
            let retired = store.recover_poison();
            self.0.clear_poison();
            drop(store);
            drop(retired);
        }
    }
    pub fn same_store(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn metrics(&self) -> GlyphResidencyMetrics {
        self.lock().metrics.clone()
    }
    pub fn generation(&self) -> u64 {
        self.lock().generation()
    }
    /// Atomically validate a reference and acquire its lease, even when completion
    /// callbacks and the next extraction are running on different threads.
    pub fn pin_page_for_submission(
        &self,
        page: GlyphPageRef,
        id: GlyphSubmissionId,
    ) -> Result<(), GlyphResidencyError> {
        self.lock().pin_page_for_submission(page, id)
    }
    pub fn retire_submission(&self, id: GlyphSubmissionId) {
        self.lock().retire_submission(id);
    }
    pub fn invalidate_for_device_recovery(&self) {
        self.lock().invalidate_for_device_recovery();
    }
    pub fn apply_memory_pressure(&self, level: MemoryPressureLevel) {
        self.lock().apply_memory_pressure(level);
    }
}

#[derive(Debug)]
pub struct GlyphPageStore {
    budget: u64,
    limit: u64,
    dynamic_bytes: u64,
    device_epoch: Option<u64>,
    clock: u64,
    metrics: GlyphResidencyMetrics,
    pages: BTreeMap<u64, Page>,
    glyphs: BTreeMap<GlyphCacheKey, u64>,
    // Only unleased dynamic pages appear here.
    lru: BTreeSet<(u64, u64)>,
    // A single insert publishes the lease and all metadata needed for retirement.
    submissions: BTreeMap<GlyphSubmissionId, BTreeMap<u64, PageCharge>>,
    quarantined: BTreeMap<u64, usize>,
    admission_blocked: bool,
}

impl GlyphPageStore {
    fn new(dynamic_budget_bytes: u64) -> Self {
        Self {
            budget: dynamic_budget_bytes,
            limit: dynamic_budget_bytes,
            dynamic_bytes: 0,
            device_epoch: None,
            clock: 0,
            metrics: Default::default(),
            pages: Default::default(),
            glyphs: Default::default(),
            lru: Default::default(),
            submissions: Default::default(),
            quarantined: Default::default(),
            admission_blocked: false,
        }
    }
    fn recover_poison(&mut self) -> Self {
        let old = self.quarantine_submissions();
        // Missing leases cannot be released by a known callback. Keep conservative
        // byte bounds until device invalidation, even across repeated recovery.
        if old.admission_blocked
            || old.metrics.active_submissions > self.metrics.active_submissions
            || old.metrics.pinned_bytes > self.metrics.pinned_bytes
        {
            self.admission_blocked = true;
            self.metrics.pinned_bytes = self.metrics.pinned_bytes.max(old.metrics.pinned_bytes);
            self.metrics.resident_bytes = self.metrics.pinned_bytes;
            self.dynamic_bytes = self.dynamic_bytes.max(old.dynamic_bytes);
        }
        old
    }
    // Discard the entire index. Only submissions can prove that a page is still live.
    fn quarantine_submissions(&mut self) -> Self {
        let mut recovered = Self::new(self.budget);
        recovered.limit = self.limit;
        recovered.device_epoch = self.device_epoch;
        recovered.clock = self.clock;
        recovered.metrics = self.metrics.clone();
        let m = &mut recovered.metrics;
        m.generation = m.generation.wrapping_add(1);
        m.active_submissions = self.submissions.len();
        m.pinned_bytes = 0;
        for lane in &mut m.lanes {
            lane.resident_bytes = 0;
        }
        for (&id, charge) in self.submissions.values().flatten() {
            let leases = recovered.quarantined.entry(id).or_default();
            *leases += 1;
            if *leases == 1 {
                m.pinned_bytes += charge.bytes;
                m.lanes[charge.lane].resident_bytes += charge.bytes;
                if charge.dynamic {
                    recovered.dynamic_bytes += charge.bytes;
                }
            }
        }
        m.resident_bytes = m.pinned_bytes;
        recovered.submissions = std::mem::take(&mut self.submissions);
        std::mem::replace(self, recovered)
    }
    pub fn metrics(&self) -> &GlyphResidencyMetrics {
        &self.metrics
    }
    pub fn generation(&self) -> u64 {
        self.metrics.generation
    }
    pub fn validate(&self, page: GlyphPageRef) -> bool {
        page.generation == self.generation()
            && self.pages.get(&page.page_id).is_some_and(|p| !p.invalid)
    }
    pub fn reference(&self, key: &GlyphCacheKey) -> Option<GlyphPageRef> {
        Some(GlyphPageRef {
            page_id: *self.glyphs.get(key)?,
            generation: self.generation(),
        })
    }
    pub fn static_digest(&self, page: GlyphPageRef) -> Option<[u8; 32]> {
        if !self.validate(page) {
            return None;
        }
        self.pages[&page.page_id].digest
    }
    pub fn lookup(&mut self, key: &GlyphCacheKey) -> Option<GlyphPageRef> {
        let stats = &mut self.metrics.lanes[key.lane.index()];
        let Some(&page_id) = self.glyphs.get(key) else {
            stats.misses += 1;
            return None;
        };
        stats.hits += 1;
        let page = self.pages.get_mut(&page_id)?;
        if page.digest.is_none() {
            self.clock += 1;
            if page.leases == 0 {
                self.lru.remove(&(page.last_use, page_id));
                self.lru.insert((self.clock, page_id));
            }
            page.last_use = self.clock;
        }
        Some(GlyphPageRef {
            page_id,
            generation: self.generation(),
        })
    }
    pub fn register_static_page(
        &mut self,
        keys: &[GlyphCacheKey],
        bytes: u64,
        digest: [u8; 32],
    ) -> Result<GlyphPageRef, GlyphResidencyError> {
        self.insert(keys, bytes, Some(digest))
    }
    pub fn insert_dynamic_page(
        &mut self,
        keys: &[GlyphCacheKey],
        bytes: u64,
    ) -> Result<GlyphPageRef, GlyphResidencyError> {
        self.insert(keys, bytes, None)
    }
    fn insert(
        &mut self,
        keys: &[GlyphCacheKey],
        bytes: u64,
        digest: Option<[u8; 32]>,
    ) -> Result<GlyphPageRef, GlyphResidencyError> {
        use GlyphResidencyError as Error;
        let first = keys.first().ok_or(Error::InvalidPage)?;
        if bytes == 0 {
            return Err(Error::InvalidPage);
        }
        if digest.is_none() && (self.admission_blocked || bytes > self.limit) {
            return Err(Error::Budget);
        }
        first.lane.validate()?;
        let unique: BTreeSet<_> = keys.iter().copied().collect();
        if unique.len() != keys.len()
            || keys
                .iter()
                .any(|k| k.instance != first.instance || k.lane != first.lane || k.size_px_q6 == 0)
        {
            return Err(Error::InvalidPage);
        }
        if keys.iter().any(|k| self.glyphs.contains_key(k)) {
            return Err(Error::Duplicate);
        }
        if self.metrics.resident_bytes.checked_add(bytes).is_none() {
            return Err(Error::Budget);
        }
        self.clock += 1;
        let page_id = self.clock;
        if digest.is_none() {
            let target = self.limit.checked_sub(bytes).ok_or(Error::Budget)?;
            // Preflight atomically, so a blocked admission never flushes useful pages.
            let mut remaining = self.dynamic_bytes;
            for &(_, id) in &self.lru {
                if remaining <= target {
                    break;
                }
                remaining -= self.pages[&id].bytes;
            }
            if remaining > target {
                return Err(Error::Budget);
            }
            self.trim(target);
            self.dynamic_bytes += bytes;
            self.lru.insert((self.clock, page_id));
        }
        self.glyphs.extend(keys.iter().map(|&key| (key, page_id)));
        self.pages.insert(
            page_id,
            Page {
                keys: unique,
                bytes,
                digest,
                last_use: self.clock,
                leases: 0,
                invalid: false,
            },
        );
        let m = &mut self.metrics;
        m.upload_bytes = m.upload_bytes.saturating_add(bytes);
        m.resident_bytes += bytes;
        m.peak_resident_bytes = m.peak_resident_bytes.max(m.resident_bytes);
        let lane = &mut m.lanes[first.lane.index()];
        lane.upload_bytes = lane.upload_bytes.saturating_add(bytes);
        lane.resident_bytes += bytes;
        lane.peak_resident_bytes = lane.peak_resident_bytes.max(lane.resident_bytes);
        Ok(GlyphPageRef {
            page_id,
            generation: self.generation(),
        })
    }

    pub fn pin_page_for_submission(
        &mut self,
        reference: GlyphPageRef,
        submission_seq: GlyphSubmissionId,
    ) -> Result<(), GlyphResidencyError> {
        if !self.validate(reference) {
            return Err(GlyphResidencyError::StalePage);
        }
        let page_id = reference.page_id;
        let page = self
            .pages
            .get_mut(&page_id)
            .ok_or(GlyphResidencyError::StalePage)?;
        if self
            .submissions
            .entry(submission_seq)
            .or_default()
            .insert(
                page_id,
                PageCharge {
                    bytes: page.bytes,
                    lane: page.keys.first().unwrap().lane.index(),
                    dynamic: page.digest.is_none(),
                },
            )
            .is_none()
        {
            self.lru.remove(&(page.last_use, page_id));
            if page.leases == 0 {
                self.metrics.pinned_bytes += page.bytes;
                self.metrics.peak_pinned_bytes = self
                    .metrics
                    .peak_pinned_bytes
                    .max(self.metrics.pinned_bytes);
            }
            page.leases += 1;
            self.metrics.active_submissions = self.submissions.len();
        }
        Ok(())
    }
    /// Release exactly this submission. Completions may arrive out of order.
    pub fn retire_submission(&mut self, submission_seq: GlyphSubmissionId) {
        if let Some(ids) = self.submissions.remove(&submission_seq) {
            self.metrics.retired_submissions += 1;
            self.metrics.active_submissions = self.submissions.len();
            for (id, charge) in ids {
                if let Some(leases) = self.quarantined.get_mut(&id) {
                    *leases -= 1;
                    if *leases == 0 {
                        self.quarantined.remove(&id);
                        self.metrics.pinned_bytes -= charge.bytes;
                        self.metrics.resident_bytes -= charge.bytes;
                        self.metrics.lanes[charge.lane].resident_bytes -= charge.bytes;
                        if charge.dynamic {
                            self.dynamic_bytes -= charge.bytes;
                        }
                    }
                    continue;
                }
                let p = self.pages.get_mut(&id).unwrap();
                p.leases -= 1;
                if p.leases == 0 {
                    self.metrics.pinned_bytes -= p.bytes;
                    if p.invalid {
                        self.remove(id);
                    } else if p.digest.is_none() {
                        self.lru.insert((p.last_use, id));
                    }
                }
            }
            self.trim(self.limit);
        }
    }
    pub fn apply_memory_pressure(&mut self, level: MemoryPressureLevel) {
        self.limit = self.budget
            / match level {
                MemoryPressureLevel::Nominal => 1,
                MemoryPressureLevel::Elevated => 2,
                MemoryPressureLevel::Critical => 4,
            };
        self.trim(self.limit);
    }
    fn trim(&mut self, target: u64) {
        while self.dynamic_bytes > target {
            let Some((_, id)) = self.lru.pop_first() else {
                break;
            };
            self.remove(id);
            self.metrics.generation += 1;
        }
    }
    pub fn invalidate_font(&mut self, instance: GlyphFontInstanceKey) {
        self.invalidate(Some(instance));
    }
    /// A new renderer may begin recording before the old owner is dropped.
    pub fn attach_device(&mut self, epoch: u64) {
        if self
            .device_epoch
            .replace(epoch)
            .is_some_and(|previous| previous != epoch)
        {
            self.invalidate(None);
        }
    }
    pub fn detach_device(&mut self, epoch: u64) {
        if self.device_epoch == Some(epoch) {
            self.device_epoch = None;
            self.invalidate(None);
        }
    }
    pub fn invalidate_for_device_recovery(&mut self) {
        self.invalidate(None);
    }
    fn invalidate(&mut self, instance: Option<GlyphFontInstanceKey>) {
        if instance.is_none() && self.admission_blocked {
            self.quarantine_submissions();
            return;
        }
        self.metrics.generation += 1;
        let mut free = Vec::new();
        for (&id, p) in &mut self.pages {
            if p.invalid || instance.is_some_and(|i| p.keys.first().unwrap().instance != i) {
                continue;
            }
            p.invalid = true;
            for k in &p.keys {
                self.glyphs.remove(k);
            }
            if p.leases == 0 {
                free.push(id);
            }
        }
        for id in free {
            self.remove(id);
        }
    }
    fn remove(&mut self, id: u64) {
        let p = self.pages.remove(&id).unwrap();
        debug_assert_eq!(p.leases, 0);
        if !p.invalid {
            for key in &p.keys {
                self.glyphs.remove(key);
            }
        }
        if p.digest.is_none() {
            self.dynamic_bytes -= p.bytes;
            self.lru.remove(&(p.last_use, id));
        }
        let lane = &mut self.metrics.lanes[p.keys.first().unwrap().lane.index()];
        lane.resident_bytes -= p.bytes;
        self.metrics.resident_bytes -= p.bytes;
        // Reload and device loss are invalidations, not capacity evictions.
        if !p.invalid {
            lane.evictions += 1;
            self.metrics.evictions += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GlyphRasterLane::*;
    use MemoryPressureLevel::*;
    fn ticket(serial: u64) -> GlyphSubmissionId {
        GlyphSubmissionId { epoch: 1, serial }
    }
    #[test]
    #[cfg(panic = "unwind")]
    fn poison_quarantines_in_flight_pages_until_retirement() {
        let cache = GlyphResidencyCache::new(100);
        let glyph = key(1, PixelCrisp);
        let page = cache.lock().insert_dynamic_page(&[glyph], 80).unwrap();
        cache.pin_page_for_submission(page, ticket(1)).unwrap();
        assert!(
            std::panic::catch_unwind(|| {
                let mut store = cache.lock();
                store.pages.clear();
                panic!("interrupted retirement");
            })
            .is_err()
        );
        let mut store = cache.lock();
        assert!(!cache.0.is_poisoned());
        assert_ne!(store.generation(), page.generation);
        assert!(!store.validate(page));
        assert!(store.reference(&glyph).is_none());
        assert_eq!(store.metrics().active_submissions, 1);
        assert_eq!(store.metrics().pinned_bytes, 80);
        assert_eq!(store.dynamic_bytes, 80);
        assert_eq!(
            store.insert_dynamic_page(&[glyph], 80),
            Err(GlyphResidencyError::Budget)
        );
        store.retire_submission(ticket(1));
        assert_eq!(store.metrics().resident_bytes, 0);
        let fresh = store.insert_dynamic_page(&[glyph], 80).unwrap();
        store.pin_page_for_submission(fresh, ticket(2)).unwrap();
        store.retire_submission(ticket(1));
        assert_eq!(store.metrics().pinned_bytes, 80);
        assert!(store.validate(fresh));
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn repeated_poison_counts_shared_cooked_and_dynamic_pages_once() {
        let cache = GlyphResidencyCache::new(100);
        let dynamic = cache
            .lock()
            .insert_dynamic_page(&[key(1, PixelCrisp)], 80)
            .unwrap();
        let cooked = cache
            .lock()
            .register_static_page(&[key(2, BitmapFont)], 60, [0; 32])
            .unwrap();
        for id in [ticket(1), ticket(2)] {
            cache.pin_page_for_submission(dynamic, id).unwrap();
            cache.pin_page_for_submission(cooked, id).unwrap();
        }
        for id in [ticket(2), ticket(1)] {
            assert!(
                std::panic::catch_unwind(|| {
                    let _store = cache.lock();
                    panic!("interrupted lookup");
                })
                .is_err()
            );
            let mut store = cache.lock();
            assert_eq!(store.metrics().pinned_bytes, 140);
            assert_eq!(store.metrics().resident_bytes, 140);
            assert_eq!(store.metrics().lane(BitmapFont).resident_bytes, 60);
            assert_eq!(store.dynamic_bytes, 80);
            store.retire_submission(id);
        }
        assert_eq!(cache.metrics().resident_bytes, 0);
        assert_eq!(cache.metrics().pinned_bytes, 0);
        assert_eq!(cache.lock().dynamic_bytes, 0);
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn missing_submission_blocks_admission_until_device_invalidation() {
        let cache = GlyphResidencyCache::new(100);
        let glyph = key(1, PixelCrisp);
        cache.apply_memory_pressure(Elevated);
        let page = cache.lock().insert_dynamic_page(&[glyph], 40).unwrap();
        cache.pin_page_for_submission(page, ticket(1)).unwrap();
        assert!(
            std::panic::catch_unwind(|| {
                let mut store = cache.lock();
                store.submissions.clear();
                panic!("lost lease");
            })
            .is_err()
        );
        let mut store = cache.lock();
        assert_eq!(
            store.insert_dynamic_page(&[glyph], 1),
            Err(GlyphResidencyError::Budget)
        );
        store.invalidate_for_device_recovery();
        assert_eq!(
            store.insert_dynamic_page(&[glyph], 51),
            Err(GlyphResidencyError::Budget)
        );
        store.insert_dynamic_page(&[glyph], 50).unwrap();
    }

    #[test]
    fn late_device_drop_cannot_invalidate_a_new_renderer() {
        let cache = GlyphResidencyCache::new(100);
        let mut store = cache.lock();
        let glyph = key(1, BitmapFont);
        store.attach_device(1);
        let old = store.register_static_page(&[glyph], 40, [0; 32]).unwrap();
        store.attach_device(2);
        assert!(!store.validate(old));
        let new = store.register_static_page(&[glyph], 40, [0; 32]).unwrap();
        store.detach_device(1);
        assert!(store.validate(new));
        store.detach_device(2);
        assert_eq!(store.metrics().resident_bytes, 0);
    }
    #[test]
    fn epoch_scopes_retirement_and_generation_is_checked_at_pin() {
        let cache = GlyphResidencyCache::new(100);
        let mut c = cache.lock();
        let a = key(1, PixelCrisp);
        let p = c.insert_dynamic_page(&[a], 40).unwrap();
        let old = ticket(1);
        let new = GlyphSubmissionId {
            epoch: 2,
            serial: 1,
        };
        c.pin_page_for_submission(p, old).unwrap();
        c.invalidate_for_device_recovery();
        let q = c.insert_dynamic_page(&[a], 40).unwrap();
        c.invalidate_font(GlyphFontInstanceKey([2; 32]));
        assert_eq!(
            c.pin_page_for_submission(q, new),
            Err(GlyphResidencyError::StalePage)
        );
        let fresh = c.lookup(&a).unwrap();
        c.pin_page_for_submission(fresh, new).unwrap();
        c.apply_memory_pressure(Critical);
        c.retire_submission(old);
        assert_eq!(c.metrics().resident_bytes, 40);
        assert!(c.validate(fresh));
        c.retire_submission(new);
        assert_eq!(c.metrics().resident_bytes, 0);
    }
    fn key(id: u32, lane: GlyphRasterLane) -> GlyphCacheKey {
        GlyphCacheKey::new(GlyphFontInstanceKey([1; 32]), id, lane, 16., 0).unwrap()
    }
    #[test]
    fn lanes_lru_and_pressure_are_measured_per_page() {
        let store = GlyphResidencyCache::new(400);
        let mut c = store.lock();
        let sdf = GlyphRasterLane::sdf(4., 2.).unwrap();
        let [a, b, d, e] = [HintedCoverage, sdf, PixelCrisp, BitmapFont].map(|lane| key(1, lane));
        let static_key = key(2, BitmapFont);
        let cooked = c
            .register_static_page(&[static_key, key(3, BitmapFont)], 60, [42; 32])
            .unwrap();
        assert_eq!(c.static_digest(cooked), Some([42; 32]));
        for k in [a, b, d, e] {
            assert_eq!(c.lookup(&k), None);
            let p = c.insert_dynamic_page(&[k], 100).unwrap();
            assert_eq!(c.lookup(&k), Some(p));
        }
        let old = c.lookup(&a).unwrap();
        c.apply_memory_pressure(Elevated);
        assert_eq!(c.metrics().generation, 2);
        assert!(!c.validate(old));
        assert_eq!(c.metrics().resident_bytes, 260);
        assert_eq!(c.lookup(&b), None);
        assert_eq!(c.lookup(&d), None);
        c.apply_memory_pressure(Critical);
        let m = c.metrics();
        assert_eq!(
            (
                m.resident_bytes,
                m.peak_resident_bytes,
                m.upload_bytes,
                m.evictions,
                m.generation
            ),
            (160, 460, 460, 3, 3)
        );
        assert_eq!(
            *m.lane(a.lane),
            GlyphLaneMetrics {
                hits: 2,
                misses: 1,
                evictions: 0,
                upload_bytes: 100,
                resident_bytes: 100,
                peak_resident_bytes: 100
            }
        );
        for k in [b, d] {
            assert_eq!(
                *m.lane(k.lane),
                GlyphLaneMetrics {
                    hits: 1,
                    misses: 2,
                    evictions: 1,
                    upload_bytes: 100,
                    resident_bytes: 0,
                    peak_resident_bytes: 100
                }
            );
        }
        assert_eq!(
            *m.lane(e.lane),
            GlyphLaneMetrics {
                hits: 1,
                misses: 1,
                evictions: 1,
                upload_bytes: 160,
                resident_bytes: 60,
                peak_resident_bytes: 160
            }
        );
        let static_page = c.lookup(&static_key).unwrap();
        assert_eq!(static_page.page_id, cooked.page_id);
        assert_eq!(c.static_digest(static_page), Some([42; 32]));
        c.apply_memory_pressure(Nominal);
        c.insert_dynamic_page(&[b, key(2, sdf)], 300).unwrap();
        assert_eq!(c.metrics().resident_bytes, 460);
    }
    #[test]
    fn unretired_submissions_hold_storage_across_pressure_reload_and_recovery() {
        let store = GlyphResidencyCache::new(100);
        let mut c = store.lock();
        let a = key(1, PixelCrisp);
        let p = c.insert_dynamic_page(&[a], 80).unwrap();
        for seq in [10, 11, 10] {
            c.pin_page_for_submission(p, ticket(seq)).unwrap();
        }
        c.apply_memory_pressure(Critical);
        c.retire_submission(ticket(11));
        assert_eq!(c.lookup(&a), Some(p));
        assert_eq!(
            c.insert_dynamic_page(&[key(2, PixelCrisp)], 20),
            Err(GlyphResidencyError::Budget)
        );
        c.retire_submission(ticket(10));
        assert!(!c.validate(p));
        assert_eq!(c.metrics().resident_bytes, 0);
        c.apply_memory_pressure(Nominal);
        let old = c.insert_dynamic_page(&[a], 40).unwrap();
        c.pin_page_for_submission(old, ticket(12)).unwrap();
        c.invalidate_font(a.instance);
        assert_eq!(c.generation(), 2);
        assert!(!c.validate(old));
        assert_eq!(c.lookup(&a), None);
        let new = c.insert_dynamic_page(&[a], 40).unwrap();
        assert_ne!(new.page_id, old.page_id);
        assert_eq!(c.metrics().resident_bytes, 80);
        c.retire_submission(ticket(12));
        assert_eq!(c.lookup(&a), Some(new));
        c.pin_page_for_submission(new, ticket(13)).unwrap();
        c.invalidate_for_device_recovery();
        assert_eq!(c.generation(), 3);
        assert!(!c.validate(new));
        assert_eq!(c.lookup(&a), None);
        assert_eq!(c.metrics().resident_bytes, 40);
        c.retire_submission(ticket(13));
        assert_eq!(c.metrics().resident_bytes, 0);
    }
    #[test]
    fn blocked_admission_is_atomic_and_eviction_removes_the_whole_page() {
        let store = GlyphResidencyCache::new(100);
        let mut cache = store.lock();
        let keys = [1, 2, 3, 4].map(|id| key(id, BitmapFont));
        let cold = cache.insert_dynamic_page(&keys[..2], 40).unwrap();
        let pinned = cache.insert_dynamic_page(&keys[2..3], 60).unwrap();
        cache.pin_page_for_submission(pinned, ticket(5)).unwrap();
        let before = cache.metrics().clone();
        assert_eq!(
            cache.insert_dynamic_page(&keys[3..], 41),
            Err(GlyphResidencyError::Budget)
        );
        assert_eq!(
            cache.register_static_page(&keys[..1], 10, [1; 32]),
            Err(GlyphResidencyError::Duplicate)
        );
        assert_eq!(*cache.metrics(), before);
        assert!(cache.validate(cold));
        cache.insert_dynamic_page(&keys[3..], 40).unwrap();
        assert!(!cache.validate(cold));
        assert_eq!(cache.lookup(&keys[0]), None);
        assert_eq!(cache.lookup(&keys[1]), None);
        assert_eq!(cache.lookup(&keys[2]).unwrap().page_id, pinned.page_id);
        assert_eq!(cache.metrics().evictions, 1);
        cache.retire_submission(ticket(5));
    }
    #[test]
    fn raster_identity_is_canonical_and_finite() {
        let sdf = |p| GlyphRasterLane::sdf(4., p).unwrap();
        let invalid = GlyphCacheKey {
            lane: SignedDistanceField(SdfRaster {
                distance_range_px_q6: 0,
                padding_px_q6: 0,
            }),
            ..key(1, BitmapFont)
        };
        let cache = GlyphResidencyCache::new(128);
        assert_eq!(
            cache.lock().insert_dynamic_page(&[invalid], 64),
            Err(GlyphResidencyError::InvalidRaster)
        );
        for (d, p) in [
            (0., 0.),
            (-1., 0.),
            (f32::INFINITY, 0.),
            (f32::NAN, 0.),
            (4., -0.001),
            (4., f32::INFINITY),
            (4., f32::NAN),
        ] {
            assert!(GlyphRasterLane::sdf(d, p).is_err());
        }
        assert_eq!(GlyphRasterLane::sdf(3.999, 0.).unwrap(), sdf(0.));
        assert_eq!(key(1, sdf(0.)), key(1, sdf(-0.)));
        assert_ne!(key(1, sdf(0.)), key(1, sdf(1.)));

        let k = key(1, sdf(1.));
        assert_ne!(
            k,
            GlyphCacheKey {
                subpixel_phase: 1,
                ..k
            }
        );
        assert_ne!(k, GlyphCacheKey { size_px_q6: 1, ..k });
        assert_ne!(
            k,
            GlyphCacheKey {
                instance: GlyphFontInstanceKey([0; 32]),
                ..k
            }
        );
    }
}
