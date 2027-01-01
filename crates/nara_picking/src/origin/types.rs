#[cfg(feature = "2d")]
use crate::picking2d::presented::FlatFrame;
use nara_ecs::EntityHashMap;
use nara_render_frame::{RenderImageRegistration, RenderViewId};
use std::{collections::HashMap, sync::Arc};

/// Keep this lease with a pending packet or an externally retained RTT.
#[derive(Clone, Debug)]
pub struct PickOriginLease(pub(super) Arc<u64>);
impl PickOriginLease {
    pub fn epoch(&self) -> u64 {
        *self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickUnavailable {
    RetiredOrigin,
    MissingPresentation,
}

pub(super) struct Capture {
    pub(super) generation: u64,
    pub(super) lease: PickOriginLease,
    #[cfg(feature = "2d")]
    pub(super) offset: [f64; 3],
    #[cfg(feature = "2d")]
    pub(super) canvas: Option<nara_render_frame::WorldCanvasFrame>,
    pub(super) views: HashMap<RenderViewId, CapturedView>,
    pub(super) registration: Option<RenderImageRegistration>,
    pub(super) gpu_epoch: Option<nara_render_frame::frame::PresentationEpoch>,
}

#[derive(Clone)]
pub(super) enum CapturedView {
    #[cfg(feature = "2d")]
    Flat(Arc<FlatFrame>),
    Other,
}

impl CapturedView {
    pub(super) fn new(view: &nara_render_frame::ExtractedView, parallax: bool) -> Self {
        #[cfg(feature = "2d")]
        if view.mapping_2d().is_some() {
            return Self::Flat(Arc::new(FlatFrame::new(*view, parallax)));
        }
        #[cfg(not(feature = "2d"))]
        let _ = (view, parallax);
        Self::Other
    }
}

impl Capture {
    pub(super) fn live(&self) -> bool {
        self.registration
            .as_ref()
            .is_none_or(RenderImageRegistration::is_live)
            && self
                .gpu_epoch
                .as_ref()
                .is_none_or(nara_render_frame::frame::PresentationEpoch::is_live)
    }
}

pub(super) struct Checkpoint {
    pub(super) epoch: Arc<u64>,
    pub(super) before: [f64; 3],
    pub(super) prefix: [f64; 3],
    pub(super) changes: EntityHashMap<Correction>,
}

#[derive(Default)]
pub(super) struct Correction {
    pub(super) exception: [f64; 3],
    pub(super) lifecycle: [f64; 3],
}
