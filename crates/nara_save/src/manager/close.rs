//! One App participant drives every installed manager. The runtime owns the
//! deadline and retains the world (and active tasks) on DeadlineExceeded.
use super::*;
use nara_app::{
    RuntimeCloseContext, RuntimeCloseParticipant, RuntimeCloseParticipantError,
    RuntimeCloseParticipantId, RuntimeCloseProgress,
};
use nara_ecs::World;

/// Per-slot evidence for an installed manager. A timeout preserves ownership and
/// can become a commit or rejection on a subsequent retirement drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveCloseOutcome {
    Idle,
    Pending,
    Committed(crate::SaveCommitReceipt),
    Rejected,
    Indeterminate,
    TimedOut,
}

impl<T: Schema, B: ManagedBackend> ManagedSaveSlot<T, B> {
    /// Inspect a slot in the retiring world with that runtime's close evidence.
    /// Slots that have not begun closing return None.
    pub fn close_outcome(
        &self,
        evidence: &nara_app::RuntimeCloseEvidence,
    ) -> Option<SaveCloseOutcome> {
        self.closing.then(|| match self.outcome() {
            SaveCloseOutcome::Pending
                if evidence
                    .causes()
                    .contains(&nara_app::RuntimeCloseCause::DeadlineExceeded) =>
            {
                SaveCloseOutcome::TimedOut
            }
            outcome => outcome,
        })
    }
    fn outcome(&self) -> SaveCloseOutcome {
        if self.has_active_task() {
            return SaveCloseOutcome::Pending;
        }
        // Without a worker or an idle session, no queued request can make progress.
        let Some(session) = &self.idle else {
            return SaveCloseOutcome::Rejected;
        };
        if session.recovery_stalled() {
            return SaveCloseOutcome::Indeterminate;
        }
        if self.has_pending_write() {
            return SaveCloseOutcome::Pending;
        }
        // A newer receipt must not erase a background rejection still owed to flush.
        #[cfg(any(unix, windows))]
        if self.unreported_rejection.is_some() {
            return SaveCloseOutcome::Rejected;
        }
        match self.request_state() {
            SaveRequestState::Rejected(_) => SaveCloseOutcome::Rejected,
            SaveRequestState::Indeterminate { .. } => SaveCloseOutcome::Indeterminate,
            SaveRequestState::Committed(receipt) => SaveCloseOutcome::Committed(*receipt),
            _ => SaveCloseOutcome::Idle,
        }
    }
}

type Drive = Box<dyn Fn(&mut World, &mut Outcomes) + Send + Sync>;
#[derive(Default, Resource)]
struct Managers(Vec<Drive>);
#[derive(Default)]
struct Outcomes {
    elapsed: Duration,
    pending: bool,
    rejected: bool,
    indeterminate: bool,
}
struct Close {
    last_poll: Option<nara_app::Instant>,
    callbacks: Vec<Drive>,
}

pub(super) fn register<T: Schema, B: ManagedBackend>(app: &mut App) -> Result<(), PluginError> {
    register_driver(app, Box::new(drive::<T, B>))
}

pub(super) fn standalone<R, T: Schema, B: ManagedBackend>(
    app: &mut App,
    slot: fn(&mut R) -> Option<&mut ManagedSaveSlot<T, B>>,
) -> Result<(), PluginError>
where
    R: Resource<Mutability = nara_ecs::bevy_ecs::component::Mutable>,
{
    register_driver(
        app,
        Box::new(move |world, out| {
            if let Some(mut owner) = world.get_resource_mut::<R>()
                && let Some(slot) = slot(&mut owner)
            {
                drive_slot(slot, out);
            }
        }),
    )
}

fn register_driver(app: &mut App, driver: Drive) -> Result<(), PluginError> {
    if !app.world().contains_resource::<Managers>() {
        app.register_close_participant(
            RuntimeCloseParticipantId::new("nara.save"),
            Close {
                last_poll: None,
                callbacks: Vec::new(),
            },
        )?;
        app.init_resource::<Managers>()?;
    }
    app.world_mut()?.resource_mut::<Managers>().0.push(driver);
    Ok(())
}

fn drive<T: Schema, B: ManagedBackend>(world: &mut World, out: &mut Outcomes) {
    let Some(mut manager) = world.get_resource_mut::<SaveManager<T, B>>() else {
        out.rejected = true;
        return;
    };
    manager.closing = true;
    for slot in manager.slots.values_mut() {
        drive_slot(slot, out);
    }
}

#[cfg(all(
    test,
    feature = "web-save",
    target_arch = "wasm32",
    target_os = "unknown"
))]
pub(super) fn poll_test_close<T: Schema, B: ManagedBackend>(
    slot: &mut ManagedSaveSlot<T, B>,
) -> SaveCloseOutcome {
    drive_slot(slot, &mut Outcomes::default());
    slot.outcome()
}

fn drive_slot<T: Schema, B: ManagedBackend>(slot: &mut ManagedSaveSlot<T, B>, out: &mut Outcomes) {
    if !slot.closing {
        slot.retry_in = Duration::ZERO;
        slot.closing = true;
    }
    // Poll even while another schema is blocked. Do not report the receipt for
    // A until poll has had a chance to dispatch its queued successor B.
    if slot.outcome() == SaveCloseOutcome::Pending {
        // A poll is not a second of host time. Keep the web wait clock honest.
        slot.poll(out.elapsed);
    }
    match slot.outcome() {
        SaveCloseOutcome::Pending | SaveCloseOutcome::TimedOut => {
            out.pending = true;
        }
        SaveCloseOutcome::Indeterminate => out.indeterminate = true,
        SaveCloseOutcome::Rejected => out.rejected = true,
        SaveCloseOutcome::Committed(_) | SaveCloseOutcome::Idle => {}
    }
}
impl RuntimeCloseParticipant for Close {
    fn begin_close(
        &mut self,
        context: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        self.callbacks = std::mem::take(
            &mut context
                .resource_mut::<Managers>()
                .map_err(|_| RuntimeCloseParticipantError::terminal("missing-save-managers"))?
                .0,
        );
        self.poll_close(context)
    }
    fn poll_close(
        &mut self,
        context: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        let now = nara_app::Instant::now();
        let mut out = Outcomes {
            elapsed: self
                .last_poll
                .replace(now)
                .map_or(Duration::ZERO, |last| now.saturating_duration_since(last)),
            ..Default::default()
        };

        context.with_world_mut(|world| {
            for drive in &self.callbacks {
                drive(world, &mut out)
            }
        });
        Ok(if out.pending {
            RuntimeCloseProgress::Pending
        } else if out.indeterminate {
            RuntimeCloseProgress::CompleteWithError {
                code: "save-indeterminate",
            }
        } else if out.rejected {
            RuntimeCloseProgress::CompleteWithError {
                code: "save-rejected",
            }
        } else {
            RuntimeCloseProgress::Complete
        })
    }
}
