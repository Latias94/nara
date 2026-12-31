//! Encoder-scoped glyph leases. Dropping an unsubmitted encoder cancels the lease.
#![forbid(unsafe_code)]
use crate::sprite_render::GlyphFrame;
use nara_render_core::gpu::RenderPassContext;
use nara_render_data::{GlyphResidencyCache, GlyphSubmissionId};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

struct Lease {
    cache: GlyphResidencyCache,
    id: GlyphSubmissionId,
}
impl Lease {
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
    ) -> std::collections::BTreeSet<usize> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut skipped = std::collections::BTreeSet::new();
        let Some(cache) = &frame.cache else {
            return skipped;
        };
        let active: std::collections::BTreeSet<_> = pages.collect();
        if active.is_empty() {
            return skipped;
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
        let mut rejected = Vec::new();
        let mut store = cache.lock();
        store.attach_device(self.epoch);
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
            nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                severity: nara_core::DiagnosticSeverity::Warning,
                code: Some("render2d.glyph-admission".into()),
                message: format!("Glyph page {index} rejected during submission {id:?}: {error}"),
                location: None,
            });
        }
        self.pending.retain(|lease| lease.strong_count() != 0);
        let lease = Arc::new(Lease {
            cache: cache.clone(),
            id,
        });
        self.pending.push(Arc::downgrade(&lease));
        ctx.encoder.on_submitted_work_done(move || drop(lease));
        skipped
    }
}
