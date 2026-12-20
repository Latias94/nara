/// Ordered startup milestones. Hosts omit phases they cannot observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StartupPhase {
    Download,
    WasmInstantiate,
    AppSetup,
    AssetManifest,
    AssetDecode,
    SceneBuild,
    AdapterRequest,
    DeviceRequest,
    ResourceUpload,
    PipelinePrewarm,
    FirstFrame,
    Interactive,
}

/// Counts refer to the current stage. Elapsed time is measured from host startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupProgress {
    pub phase: StartupPhase,
    pub completed: u64,
    pub total: Option<u64>,
    pub elapsed_ms: u64,
}

impl StartupProgress {
    /// Reject stale async notifications, duplicate milestones and inconsistent ranges.
    pub fn follows(self, previous: Option<Self>) -> bool {
        if self
            .total
            .is_some_and(|total| total == 0 || self.completed > total)
        {
            return false;
        }
        previous.is_none_or(|old| {
            self.elapsed_ms >= old.elapsed_ms
                && old.phase != StartupPhase::Interactive
                && (self.phase > old.phase
                    || (self.phase == old.phase
                        && self.completed >= old.completed
                        && (self.completed > old.completed || self.total > old.total)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_only_advances_through_observed_stages() {
        use StartupPhase::*;
        let mut previous = None;
        for (time, phase) in [
            Download,
            WasmInstantiate,
            AppSetup,
            AssetManifest,
            AssetDecode,
            SceneBuild,
            AdapterRequest,
            DeviceRequest,
            ResourceUpload,
            PipelinePrewarm,
            FirstFrame,
            Interactive,
        ]
        .into_iter()
        .enumerate()
        {
            let next = StartupProgress {
                phase,
                completed: 0,
                total: None,
                elapsed_ms: time as u64,
            };
            assert!(next.follows(previous));
            assert!(!next.follows(Some(next)));
            if let Some(old) = previous {
                assert!(
                    !StartupProgress {
                        elapsed_ms: 100,
                        ..old
                    }
                    .follows(Some(next))
                );
            }
            previous = Some(next);
        }
    }

    #[test]
    fn progress_rejects_regressions_but_can_leave_a_partly_resident_inventory() {
        let p = StartupProgress {
            phase: StartupPhase::PipelinePrewarm,
            completed: 2,
            total: Some(5),
            elapsed_ms: 7,
        };
        let valid = |next: StartupProgress| next.follows(Some(p));
        assert!(!valid(StartupProgress { completed: 1, ..p }));
        assert!(!valid(StartupProgress { completed: 6, ..p }));
        assert!(!valid(StartupProgress {
            total: Some(0),
            ..p
        }));
        assert!(!valid(StartupProgress {
            completed: 3,
            elapsed_ms: 6,
            ..p
        }));
        assert!(valid(StartupProgress { completed: 3, ..p }));
        assert!(valid(StartupProgress {
            phase: StartupPhase::FirstFrame,
            completed: 0,
            total: None,
            ..p
        }));
    }
}
