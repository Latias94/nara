use std::{collections::BTreeMap, fmt};

use nara_ecs::Resource;

/// Stamps captured together at a diagnostic boundary. Absent stamps are omitted from display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiagnosticCorrelation {
    pub fixed_tick: Option<u64>,
    pub origin_epoch: Option<u64>,
    pub nav_tile_revision: Option<u64>,
    pub gpu_submit_ticket: Option<u64>,
    pub scene_revision: Option<u64>,
    pub document_stamp: Option<u64>,
    pub extra: BTreeMap<String, String>,
}

impl DiagnosticCorrelation {
    #[must_use]
    pub fn with_fixed_tick(mut self, tick: u64) -> Self {
        self.fixed_tick = Some(tick);
        self
    }

    #[must_use]
    pub fn with_origin_epoch(mut self, epoch: u64) -> Self {
        self.origin_epoch = Some(epoch);
        self
    }

    #[must_use]
    pub fn with_nav_tile_revision(mut self, revision: u64) -> Self {
        self.nav_tile_revision = Some(revision);
        self
    }

    #[must_use]
    pub fn with_gpu_submit_ticket(mut self, ticket: u64) -> Self {
        self.gpu_submit_ticket = Some(ticket);
        self
    }

    #[must_use]
    pub fn with_scene_revision(mut self, revision: u64) -> Self {
        self.scene_revision = Some(revision);
        self
    }

    #[must_use]
    pub fn with_document_stamp(mut self, stamp: u64) -> Self {
        self.document_stamp = Some(stamp);
        self
    }

    #[must_use]
    pub fn with_extra(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra.insert(key.into(), value.into());
        self
    }
}

impl fmt::Display for DiagnosticCorrelation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for (name, stamp) in [
            ("fixed_tick", self.fixed_tick),
            ("origin_epoch", self.origin_epoch),
            ("nav_tile_revision", self.nav_tile_revision),
            ("gpu_submit_ticket", self.gpu_submit_ticket),
            ("scene_revision", self.scene_revision),
            ("document_stamp", self.document_stamp),
        ] {
            if let Some(stamp) = stamp {
                write!(f, "{separator}{name}={stamp}")?;
                separator = " ";
            }
        }
        for (key, value) in &self.extra {
            write!(f, "{separator}{key}={value}")?;
            separator = " ";
        }
        Ok(())
    }
}

/// Opt in by installing this resource and updating stamps as each subsystem advances.
#[derive(Debug, Default, Resource)]
pub struct DiagnosticCorrelator {
    pub current: DiagnosticCorrelation,
}

impl DiagnosticCorrelator {
    #[must_use]
    pub fn snapshot(&self) -> DiagnosticCorrelation {
        self.current.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_keep_the_sampled_stamps_and_format_tags_in_key_order() {
        let mut world = nara_ecs::World::new();
        world.init_resource::<DiagnosticCorrelator>();
        let mut correlator = world.resource_mut::<DiagnosticCorrelator>();
        assert_eq!(correlator.current.to_string(), "");
        correlator.current = DiagnosticCorrelation::default()
            .with_fixed_tick(2)
            .with_origin_epoch(0)
            .with_nav_tile_revision(7)
            .with_gpu_submit_ticket(4)
            .with_scene_revision(3)
            .with_document_stamp(9)
            .with_extra("zone", "dock")
            .with_extra("actor", "pilot");
        let sample = correlator.snapshot();
        correlator.current.fixed_tick = Some(3);
        correlator.current.gpu_submit_ticket = None;
        assert_eq!(
            sample.to_string(),
            "fixed_tick=2 origin_epoch=0 nav_tile_revision=7 gpu_submit_ticket=4 scene_revision=3 document_stamp=9 actor=pilot zone=dock"
        );
        assert_eq!(correlator.snapshot().fixed_tick, Some(3));
        assert!(!correlator.current.to_string().contains("gpu_submit_ticket"));
    }
}
