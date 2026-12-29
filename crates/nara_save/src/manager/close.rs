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
    /// Standalone slots and managers that have not begun closing return None.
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
        if self
            .idle
            .as_ref()
            .is_some_and(session::Session::indeterminate)
        {
            return SaveCloseOutcome::Indeterminate;
        }
        if self.has_pending_write() {
            return SaveCloseOutcome::Pending;
        }
        match self.request_state() {
            SaveRequestState::Rejected(_) => SaveCloseOutcome::Rejected,
            SaveRequestState::Committed(receipt) => SaveCloseOutcome::Committed(*receipt),
            _ => SaveCloseOutcome::Idle,
        }
    }
}

#[derive(Default, Resource)]
struct Managers(Vec<fn(&mut World, &mut Outcomes)>);
#[derive(Default)]
struct Outcomes {
    pending: bool,
    rejected: bool,
    indeterminate: bool,
}
struct Close {
    callbacks: Vec<fn(&mut World, &mut Outcomes)>,
}

pub(super) fn register<T: Schema, B: ManagedBackend>(app: &mut App) -> Result<(), PluginError> {
    if !app.world().contains_resource::<Managers>() {
        app.register_close_participant(
            RuntimeCloseParticipantId::new("nara.save"),
            Close {
                callbacks: Vec::new(),
            },
        )?;
        app.init_resource::<Managers>()?;
    }
    app.world_mut()?
        .resource_mut::<Managers>()
        .0
        .push(drive::<T, B>);
    Ok(())
}

fn drive<T: Schema, B: ManagedBackend>(world: &mut World, out: &mut Outcomes) {
    let Some(mut manager) = world.get_resource_mut::<SaveManager<T, B>>() else {
        out.rejected = true;
        return;
    };
    manager.closing = true;
    for slot in manager.slots.values_mut() {
        slot.closing = true;
        // Poll even while another schema is blocked. Do not report the receipt for
        // A until poll has had a chance to dispatch its queued successor B.
        if slot.has_active_task() || slot.has_pending_write() {
            // A poll is not a second of host time. Keep the web wait clock honest.
            slot.poll(Duration::ZERO);
        }
        match slot.outcome() {
            SaveCloseOutcome::Pending | SaveCloseOutcome::TimedOut => {
                if !slot.has_active_task() {
                    slot.poll(RETRY_INTERVAL);
                }
                out.pending = true;
            }
            SaveCloseOutcome::Indeterminate => out.indeterminate = true,
            SaveCloseOutcome::Rejected => out.rejected = true,
            SaveCloseOutcome::Committed(_) | SaveCloseOutcome::Idle => {}
        }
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
        let mut out = Outcomes::default();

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
