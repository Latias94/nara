use super::{
    OriginHistory, PickOriginLease, PickUnavailable, Stamp,
    types::{Capture, CapturedView},
};
#[cfg(feature = "2d")]
use crate::picking2d::presented::{FlatFrame, TileCapture};
use nara_ecs::{Res, ResMut, SystemParam};
use nara_render_frame::{
    RenderFramePacket, RenderImageTargets, RenderTarget, RenderViewId, ViewOverrides,
};
use std::{collections::HashMap, sync::Arc};

#[derive(SystemParam)]
pub(super) struct Receipts<'w, 's> {
    pointer: nara_render_frame::WorldPointer<'w, 's>,
    committed: Res<'w, ViewOverrides<Arc<Capture>>>,
    images: Option<Res<'w, RenderImageTargets>>,
}

pub(super) fn reconcile(
    mut history: ResMut<OriginHistory>,
    receipts: Receipts,
    #[cfg(feature = "2d")] tiles: TileCapture,
) {
    history.reconcile(&receipts);
    // Manually bound packets have no extraction overrides. Freeze on first
    // observation, before pointer edges can mutate the scene.
    #[cfg(feature = "2d")]
    for (stamp, capture) in history.displayed.values().chain(history.retained.values()) {
        if stamp.submission_id.is_some() {
            for view in capture.views.values() {
                if let CapturedView::Flat(frame) = view {
                    frame.freeze(&tiles);
                }
            }
        }
    }
}

impl OriginHistory {
    pub(super) fn reconcile(&mut self, receipts: &Receipts) {
        // A retained image can become active again before its next successful render.
        // In either state its last successful capture is the one that owns the lease.
        let retained = |target| {
            receipts
                .images
                .as_ref()
                .is_some_and(|r| r.is_retained_target(target))
        };
        self.displayed
            .extend(self.retained.extract_if(|target, _| !retained(*target)));
        self.retained.retain(|_, (_, c)| c.live());
        self.displayed.retain(|target, (stamp, c)| match target {
            RenderTarget::Window(id) => {
                c.live() && receipts.pointer.presentation_stamp(*id) == Some(*stamp)
            }
            _ => c.live(),
        });
        let generation = receipts.committed.generation();
        self.candidates.retain(|&(target, stamp), weak| {
            let Some(c) = weak.upgrade().filter(|c| c.live()) else {
                return false;
            };
            match target {
                RenderTarget::Window(id) => {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        self.displayed.entry(target)
                        && let Some(actual) = receipts
                            .pointer
                            .presentation_stamp(id)
                            .filter(|s| s.extracted() == stamp)
                    {
                        entry.insert((actual, c));
                    }
                }
                RenderTarget::Image(_)
                    if generation != self.committed_generation
                        && self
                            .displayed
                            .get(&target)
                            .or_else(|| self.retained.get(&target))
                            .is_none_or(|(_, current)| current.generation < generation)
                        && c.views.keys().any(|id| {
                            receipts
                                .committed
                                .get(*id)
                                .is_some_and(|other| Arc::ptr_eq(other, &c))
                        }) =>
                {
                    self.displayed.insert(target, (stamp, c));
                }
                _ => {}
            }
            true
        });
        self.committed_generation = generation;
        self.retained
            .extend(self.displayed.extract_if(|target, _| retained(*target)));
    }

    /// Register a successful host presentation, including independently numbered streams.
    /// For manual packets supply the lease taken when the camera views were captured.
    pub fn bind_presentation(
        &mut self,
        packet: &RenderFramePacket,
        lease: &PickOriginLease,
    ) -> Result<(), PickUnavailable> {
        if !Arc::ptr_eq(&self.epoch, &lease.0)
            && !self.samples.iter().any(|s| Arc::ptr_eq(&s.epoch, &lease.0))
        {
            return Err(PickUnavailable::RetiredOrigin);
        }
        let mut views = HashMap::new();
        for v in packet.composited_views() {
            if let Some(frozen) = packet.view_override::<PickOriginLease>(v.id)
                && !Arc::ptr_eq(&frozen.0, &lease.0)
            {
                return Err(PickUnavailable::RetiredOrigin);
            }
            let policy = packet
                .view_override::<Arc<Capture>>(v.id)
                .and_then(|c| c.views.get(&v.id))
                .cloned()
                .unwrap_or_else(|| CapturedView::new(v, true));
            views.insert(v.id, policy);
        }
        let c = Arc::new(Capture {
            generation: packet.override_generation(),
            lease: lease.clone(),
            #[cfg(feature = "2d")]
            offset: packet.world_origin_offset(),
            #[cfg(feature = "2d")]
            canvas: packet.world_canvas(),
            views,
            registration: packet.image_registration().cloned(),
            gpu_epoch: packet.presentation_epoch().cloned(),
        });
        if !c.live() {
            return Err(PickUnavailable::MissingPresentation);
        }
        self.retained.remove(&packet.presentation_target());
        self.displayed.insert(
            packet.presentation_target(),
            (packet.presentation_stamp(), c),
        );
        Ok(())
    }

    /// Bind the exact receipt to the lease frozen by the picking plugin during extraction.
    pub fn bind_extracted_presentation(
        &mut self,
        packet: &RenderFramePacket,
    ) -> Result<(), PickUnavailable> {
        let lease = packet
            .views()
            .iter()
            .find_map(|v| packet.view_override::<PickOriginLease>(v.id))
            .ok_or(PickUnavailable::RetiredOrigin)?;
        self.bind_presentation(packet, lease)
    }

    /// Withdraw a host receipt without affecting a newer output on this target.
    pub fn retire_presentation(&mut self, target: RenderTarget, stamp: Stamp) {
        self.candidates.remove(&(target, stamp.extracted()));
        for table in [&mut self.displayed, &mut self.retained] {
            if table.get(&target).is_some_and(|(s, _)| *s == stamp) {
                table.remove(&target);
            }
        }
    }
    // Only called after WorldPointer or PresentedMeshes3d has checked the full
    // receipt. The frozen extraction key includes the producer and physical target.
    pub(super) fn capture(
        &self,
        target: RenderTarget,
        stamp: Stamp,
        view: RenderViewId,
    ) -> Option<Arc<Capture>> {
        self.displayed
            .get(&target)
            .or_else(|| self.retained.get(&target))
            .filter(|(s, _)| {
                *s == stamp
                    || (matches!(target, RenderTarget::Image(_))
                        && *s == stamp.extracted()
                        && s.source_generation.runtime_generation().is_some())
            })
            .map(|(_, c)| c.clone())
            .or_else(|| self.candidates.get(&(target, stamp.extracted()))?.upgrade())
            .filter(|c| c.live() && c.views.contains_key(&view))
    }

    #[cfg(feature = "2d")]
    pub(crate) fn validate(
        &self,
        target: RenderTarget,
        stamp: Stamp,
        view: RenderViewId,
        epoch: u64,
    ) -> Result<(), PickUnavailable> {
        let (actual, c) = self
            .displayed
            .get(&target)
            .or_else(|| self.retained.get(&target))
            .ok_or(PickUnavailable::MissingPresentation)?;
        if *actual != stamp
            || !c.live()
            || !matches!(c.views.get(&view), Some(CapturedView::Flat(_)))
        {
            return Err(PickUnavailable::MissingPresentation);
        }
        if c.lease.epoch() != epoch {
            return Err(PickUnavailable::RetiredOrigin);
        }
        self.require_epoch(epoch)
    }

    #[cfg(feature = "2d")]
    pub(crate) fn flat_frame(
        &self,
        target: RenderTarget,
        stamp: Stamp,
        view: RenderViewId,
    ) -> Option<(Arc<FlatFrame>, Option<nara_render_frame::WorldCanvasFrame>)> {
        // Direct picks have no independent renderer-side receipt check for tiles.
        // Never fall back to a pending extraction or a different submission.
        let (actual, c) = self
            .displayed
            .get(&target)
            .or_else(|| self.retained.get(&target))?;
        if *actual != stamp || !c.live() {
            return None;
        }
        let CapturedView::Flat(frame) = c.views.get(&view)? else {
            return None;
        };
        Some((frame.clone(), c.canvas))
    }

    #[cfg(feature = "2d")]
    pub(crate) fn window_origin(
        &self,
        window: nara_window::WindowId,
        stamp: Stamp,
        view: RenderViewId,
    ) -> Option<(u64, [f64; 3], Arc<FlatFrame>)> {
        let c = self.capture(RenderTarget::Window(window), stamp, view)?;
        let epoch = c.lease.epoch();
        let CapturedView::Flat(frame) = &c.views[&view] else {
            return None;
        };
        Some((epoch, c.offset, frame.clone()))
    }
}
