use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

impl WindowGeneration {
    pub fn allocate() -> Result<Self, LifecycleError> {
        static LAST: AtomicU64 = AtomicU64::new(0);
        LAST.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()
            .and_then(|n| NonZeroU64::new(n + 1))
            .map(Self::new)
            .ok_or(LifecycleError::SerialExhausted)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationRejection {
    Closing,
    Suspended,
    NotDrawable,
    Window,
    Binding,
    Geometry,
    Gpu,
    Duplicate,
    Discarded,
    Order,
    Busy,
    Exhausted,
}

/// Private outstanding acquisition for one logical target. The operation owner
/// serializes issue, cancellation, validation and the physical submission.
#[derive(Debug, Default)]
#[cfg_attr(test, derive(Clone))]
pub struct PresentationOwner {
    active: Option<PresentationPermit>,
    consumed: Option<NonZeroU64>,
    last: Option<WindowPresentationStamp>,
}
impl PresentationOwner {
    // Consumption advances the ordering floor even if the physical handoff is
    // later withdrawn. Invalidating a binding only revokes outstanding work.
    pub(crate) fn is_newer(&self, stamp: WindowPresentationStamp) -> bool {
        let key =
            |s: WindowPresentationStamp| (s.gpu_epoch, s.frame_index, s.presentation_sequence);
        self.last.is_none_or(|last| key(stamp) > key(last))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn next_sequence(&self) -> u64 {
        // Sequence breaks ties within a frame. After MAX, only a newer frame
        // or GPU epoch can advance the full key checked by consume.
        self.last
            .and_then(|stamp| stamp.presentation_sequence.checked_add(1))
            .unwrap_or(1)
    }

    pub fn acquire(
        &mut self,
        generation: WindowGeneration,
        surface: WindowSurfaceStamp,
        epoch: NonZeroU64,
    ) -> Result<PresentationPermit, PresentationRejection> {
        if self.active.is_some() {
            return Err(PresentationRejection::Busy);
        }
        // A second owner cannot manufacture a permit for the same stamp.
        static LAST: AtomicU64 = AtomicU64::new(0);
        let serial = LAST
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()
            .and_then(|n| NonZeroU64::new(n + 1))
            .ok_or(PresentationRejection::Exhausted)?;
        let permit = PresentationPermit::new(generation, surface, epoch, serial)
            .map_err(|_| PresentationRejection::Binding)?;
        self.active = Some(permit);
        Ok(permit)
    }
    #[cfg(feature = "runtime")]
    pub(super) fn admit_native(&mut self, permit: PresentationPermit) -> bool {
        if self.active.is_some() || self.was_consumed(permit) {
            return false;
        }
        self.active = Some(permit);
        true
    }
    #[cfg(feature = "runtime")]
    pub(crate) fn was_consumed(&self, p: PresentationPermit) -> bool {
        self.consumed == Some(p.acquisition_serial)
    }
    pub fn discard(&mut self, permit: PresentationPermit) -> bool {
        if self.active != Some(permit) {
            return false;
        }
        self.active = None;
        true
    }
    pub fn invalidate(&mut self) {
        self.active = None;
        self.consumed = None;
    }
    pub fn consume(
        &mut self,
        permit: PresentationPermit,
        generation: WindowGeneration,
        current: WindowSurfaceStamp,
        epoch: NonZeroU64,
        stamp: WindowPresentationStamp,
    ) -> Result<(), PresentationRejection> {
        use PresentationRejection::*;
        if permit.window_generation != generation
            || permit.surface.window != current.window
            || stamp.surface.window != current.window
        {
            return Err(Window);
        }
        if permit.gpu_epoch != epoch || stamp.gpu_epoch != epoch {
            return Err(Gpu);
        }
        if permit.surface.binding != current.binding || stamp.surface.binding != current.binding {
            return Err(Binding);
        }
        if permit.surface.geometry != current.geometry || stamp.surface.geometry != current.geometry
        {
            return Err(Geometry);
        }
        if self.consumed == Some(permit.acquisition_serial) {
            return Err(Duplicate);
        }
        if self.active != Some(permit) {
            return Err(Discarded);
        }
        if !self.is_newer(stamp) {
            return Err(Order);
        }
        self.active = None;
        self.consumed = Some(permit.acquisition_serial);
        self.last = Some(stamp);
        Ok(())
    }
}

impl Reducer {
    fn drawable(
        &self,
        id: WindowId,
    ) -> Result<(WindowGeneration, WindowSurfaceStamp, NonZeroU64), PresentationRejection> {
        use PresentationRejection::*;
        if matches!(
            self.application,
            ApplicationPhase::Closing | ApplicationPhase::Closed
        ) {
            return Err(Closing);
        }
        let w = self.windows.get(&id).ok_or(Window)?;
        if w.closing {
            return Err(Closing);
        }
        if self.application != ApplicationPhase::Active {
            return Err(Suspended);
        }
        if self.gpu.phase != RecoveryPhase::Available {
            return Err(Gpu);
        }
        if w.surface != WindowSurfaceState::Ready {
            return Err(NotDrawable);
        }
        Ok((
            w.generation,
            WindowSurfaceStamp::offscreen(
                id,
                w.surface_generation.ok_or(Binding)?,
                w.geometry_revision,
            ),
            self.gpu_epoch.ok_or(Gpu)?,
        ))
    }
    pub fn acquire(&mut self, id: WindowId) -> Result<PresentationPermit, PresentationRejection> {
        let (generation, surface, epoch) = self.drawable(id)?;
        self.presentations
            .entry(id)
            .or_default()
            .acquire(generation, surface, epoch)
    }
    pub fn discard(&mut self, p: PresentationPermit) -> bool {
        self.presentations
            .get_mut(&p.surface.window)
            .is_some_and(|owner| owner.discard(p))
    }
    pub fn present(
        &mut self,
        p: PresentationPermit,
        stamp: WindowPresentationStamp,
    ) -> Result<(), PresentationRejection> {
        let id = stamp.surface.window;
        let (generation, surface, epoch) = self.drawable(id)?;
        self.presentations
            .entry(id)
            .or_default()
            .consume(p, generation, surface, epoch, stamp)?;
        let w = self.windows.get_mut(&id).expect("validated target");
        w.last_presented = Some(stamp);
        w.recovery.attempts = 0;
        self.gpu.attempts = 0;
        Ok(())
    }
}
