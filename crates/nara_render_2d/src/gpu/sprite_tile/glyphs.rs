//! Encoder-scoped glyph leases. Dropping an unsubmitted encoder cancels the lease.
#![forbid(unsafe_code)]
use crate::sprite_render::GlyphFrame;
use nara_render_core::gpu::RenderPassContext;
use nara_render_data::{GlyphResidencyCache, GlyphSubmissionId};
use std::collections::BTreeSet;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

struct Lease {
    cache: GlyphResidencyCache,
    id: GlyphSubmissionId,
}
impl Lease {
    fn acquire(
        cache: &GlyphResidencyCache,
        id: GlyphSubmissionId,
        frame: &GlyphFrame,
        active: BTreeSet<usize>,
        mut emit: impl FnMut(&nara_core::Diagnostic),
    ) -> (Arc<Self>, BTreeSet<usize>) {
        let mut skipped = BTreeSet::new();
        // On unwind the store guard must drop before retirement takes the same lock.
        let lease = Arc::new(Lease {
            cache: cache.clone(),
            id,
        });
        let mut rejected = Vec::new();
        let mut store = cache.lock();
        store.attach_device(id.epoch);
        for index in active {
            let page = &frame.pages[index];
            // Pressure can change between extraction and this encoder. Never
            // draw an unleased page, even for a retained camera packet.
            if let Err(error) = page.pin(&mut store, id) {
                rejected.push((index, error));
            }
        }
        drop(store);
        for (index, error) in rejected {
            skipped.insert(index);
            emit(&nara_core::Diagnostic {
                severity: nara_core::DiagnosticSeverity::Warning,
                code: Some("render2d.glyph-admission".into()),
                message: format!("Glyph page {index} rejected during submission {id:?}: {error}"),
                location: None,
            });
        }
        (lease, skipped)
    }
    fn retire(&self) {
        self.cache.retire_submission(self.id);
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.retire();
    }
}

#[derive(Default)]
pub(super) struct DeviceGlyphs {
    cache: Option<GlyphResidencyCache>,
    epoch: u64,
    pending: Vec<Weak<Lease>>,
}
impl Drop for DeviceGlyphs {
    fn drop(&mut self) {
        for lease in self.pending.iter().filter_map(Weak::upgrade) {
            lease.retire();
        }
        if let Some(cache) = &self.cache {
            cache.lock().detach_device(self.epoch);
        }
    }
}
impl DeviceGlyphs {
    pub(super) fn record(
        &mut self,
        ctx: &RenderPassContext<'_>,
        frame: &GlyphFrame,
        pages: impl Iterator<Item = usize>,
    ) -> BTreeSet<usize> {
        static NEXT: AtomicU64 = AtomicU64::new(1);

        let Some(cache) = &frame.cache else {
            return BTreeSet::new();
        };
        let active: BTreeSet<_> = pages.collect();
        if active.is_empty() {
            return BTreeSet::new();
        }
        if self
            .cache
            .as_ref()
            .is_some_and(|old| !old.same_store(cache))
        {
            *self = Self::default();
        }
        self.cache = Some(cache.clone());
        self.epoch = ctx.epoch.get();
        let id = GlyphSubmissionId {
            epoch: ctx.epoch.get(),
            serial: NEXT.fetch_add(1, Ordering::Relaxed),
        };
        let (lease, skipped) = Lease::acquire(
            cache,
            id,
            frame,
            active,
            nara_app::diagnostics::emit_diagnostic_to_tracing,
        );
        self.pending.retain(|lease| lease.strong_count() != 0);
        self.pending.push(Arc::downgrade(&lease));
        ctx.encoder.on_submitted_work_done(move || drop(lease));
        skipped
    }
}

#[test]
#[cfg(panic = "unwind")]
fn panicking_diagnostic_retires_mixed_glyph_submission() {
    let frame = GlyphFrame::dynamic_pages(100, &[101, 80]);
    let cache = frame.cache.as_ref().unwrap();
    let id = GlyphSubmissionId {
        epoch: 1,
        serial: 1,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Lease::acquire(cache, id, &frame, BTreeSet::from([0, 1]), |diagnostic| {
            assert_eq!(diagnostic.code.as_deref(), Some("render2d.glyph-admission"));
            assert_eq!(cache.metrics().pinned_bytes, 80);
            panic!("diagnostic callback failed");
        });
    }));
    let panic = result.unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"diagnostic callback failed")
    );
    let metrics = cache.metrics();
    assert_eq!(metrics.active_submissions, 0);
    assert_eq!(metrics.pinned_bytes, 0);
    assert_eq!(metrics.retired_submissions, 1);
}
