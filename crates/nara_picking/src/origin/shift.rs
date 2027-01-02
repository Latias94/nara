use super::{OriginHistory, PickUnavailable, domains::OriginDomain, types::Checkpoint};
use nara_ecs::{Entity, EntityHashSet};

#[derive(Clone, Copy, Default)]
pub(crate) struct PresentationShift<'a> {
    sample: Option<&'a Checkpoint>,
    captured: Option<&'a EntityHashSet>,
    nominal: [f64; 3],
    recorded: [f64; 3],
}

impl OriginHistory {
    pub(crate) fn since(
        &self,
        epoch: u64,
        nominal: [f64; 3],
    ) -> Result<PresentationShift<'_>, PickUnavailable> {
        let sample = if epoch == self.cursor() {
            None
        } else {
            Some(
                self.samples
                    .iter()
                    .find(|s| *s.epoch == epoch)
                    .ok_or(PickUnavailable::RetiredOrigin)?,
            )
        };
        Ok(PresentationShift {
            sample,
            captured: Some(&self.captured),
            nominal,
            recorded: sample.map_or([0.; 3], |s| subtract(self.prefix, s.prefix)),
        })
    }

    #[cfg(feature = "2d")]
    pub(crate) fn has_rebased(&self) -> bool {
        self.cursor() != 0
    }

    #[cfg(feature = "2d")]
    pub(crate) fn flat_shift(
        &self,
        target: nara_render_frame::RenderTarget,
        stamp: super::Stamp,
        view: nara_render_frame::RenderViewId,
        current: [f64; 3],
    ) -> Result<Option<PresentationShift<'_>>, PickUnavailable> {
        // Sprite geometry validates its own submission, including before receipt reconciliation.
        let Some(capture) = self.capture(target, stamp, view) else {
            return Ok(None);
        };
        self.since(capture.lease.epoch(), subtract(capture.offset, current))
            .map(Some)
    }

    #[cfg(feature = "3d")]
    pub(crate) fn for_packet(
        &self,
        ray: nara_render_frame::PresentedRay3d,
        presented: [f64; 3],
        current: [f64; 3],
    ) -> Result<PresentationShift<'_>, PickUnavailable> {
        let epoch = self
            .capture(ray.target, ray.presentation, ray.view)
            .ok_or(PickUnavailable::RetiredOrigin)?
            .lease
            .epoch();
        self.since(epoch, subtract(presented, current))
    }
}
impl<'a> PresentationShift<'a> {
    #[cfg(feature = "3d")]
    pub(crate) fn without_history(presented: [f64; 3], current: [f64; 3]) -> Self {
        Self {
            nominal: subtract(presented, current),
            ..Default::default()
        }
    }

    #[cfg(feature = "physics-3d")]
    pub(crate) fn movable(self) -> [f64; 3] {
        self.nominal
    }

    #[cfg(feature = "physics-3d")]
    pub(crate) fn has_exceptions(self) -> bool {
        self.sample.is_some_and(|s| !s.changes.is_empty())
    }

    #[cfg(feature = "physics-3d")]
    pub(crate) fn exceptions(self) -> impl Iterator<Item = Entity> + 'a {
        self.sample
            .into_iter()
            .flat_map(|s| s.changes.keys().copied())
    }

    pub(crate) fn for_entity(self, entity: Entity, domains: &impl OriginDomain) -> [f64; 3] {
        let change = self.sample.and_then(|s| s.changes.get(&entity));
        let mut delta = if self.captured.is_some_and(|c| c.contains(&entity)) {
            self.recorded
        } else {
            [0.; 3]
        };
        if let Some(c) = change {
            delta = add(delta, c.lifecycle);
        }
        if delta != self.nominal && !domains.exempt(entity) {
            delta = self.nominal;
        }
        change.map_or(delta, |c| add(delta, c.exception))
    }
}

pub(crate) fn subtract(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] - b[axis])
}

pub(crate) fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] + b[axis])
}
