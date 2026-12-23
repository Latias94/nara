use std::time::{Duration, Instant};

use super::*;

const INTERVAL: Duration = Duration::from_secs(30);

impl Workspace {
    pub(super) fn bind_autosave(&mut self, id: DocumentId) {
        if let Err(error) = self.documents.enable_autosave(id, self.project.directory()) {
            self.warn(format!("Autosave unavailable: {error}"));
        } else if self
            .documents
            .session(id)
            .is_ok_and(EditorSession::has_autosave_recovery)
        {
            self.warn("Unsaved document found. Choose Recover Autosave or Discard Autosave.");
        }
    }

    /// Keep one cancellable deadline for all tabs, independent of asset reload retries.
    pub(crate) fn tick_autosave(&mut self, now: Instant) -> bool {
        let due = self.autosave_at.is_some_and(|at| at <= now);
        let mut dirty = false;
        let mut warnings = Vec::new();
        for tab in &self.tabs {
            let Ok(session) = self.documents.session(tab.id) else {
                continue;
            };
            dirty |= session.can_autosave();
            let result = if due && session.can_autosave() {
                session.autosave_snapshot().map(|snapshot| {
                    if let Some(snapshot) = snapshot {
                        let title = tab.title.clone();
                        self.scheduler.submitter().submit_coalesced(
                            JobLane::IoBounded,
                            format!("autosave/{}", tab.id),
                            format!("Autosave {title}"),
                            move |job| {
                                let result = snapshot.write(&job.cancellation);
                                Background::Autosave(
                                    result.map_err(|error| format!("{title} · {error}")),
                                )
                            },
                        );
                    }
                })
            } else {
                if let Some(cleanup) = session.autosave_cleanup() {
                    let title = tab.title.clone();
                    self.scheduler.submitter().submit_coalesced(
                        JobLane::IoBounded,
                        format!("autosave/{}", tab.id),
                        format!("Clear autosave {title}"),
                        move |_| {
                            Background::Autosave(
                                cleanup()
                                    .map(|_| false)
                                    .map_err(|error| format!("{title} · {error}")),
                            )
                        },
                    );
                }
                Ok(())
            };
            if let Err(error) = result {
                warnings.push(format!("{} · {error}", tab.title));
            }
        }
        let next = dirty.then(|| self.autosave_at.filter(|_| !due).unwrap_or(now + INTERVAL));
        if self.autosave_at != next {
            self.autosave_at = next;
            if let Some(worker) = &self.hot_reload {
                worker.autosave_at(next);
            }
        }
        let changed = !warnings.is_empty();
        for warning in warnings {
            self.warn(warning);
        }
        changed
    }

    pub(crate) fn clear_autosaves(&mut self, discard_changes: bool) {
        for tab in &self.tabs {
            if let Ok(session) = self.documents.session(tab.id)
                && !session.has_autosave_recovery()
                && (discard_changes || !session.is_dirty())
                && let Err(error) = session.clear_autosave()
            {
                self.console
                    .line(DiagnosticSeverity::Warning, error.to_string());
            }
        }
    }

    pub(crate) fn recover_autosave(&mut self) {
        let id = self.active_tab().id;
        match self.documents.restore_autosave_recovery(id, &self.project) {
            Ok(true) => {
                self.request_preview_assets();
                self.info("Autosave recovered. Save to replace the scene on disk.");
            }
            Ok(false) => self.info("No autosaved changes to recover."),
            Err(error) => self.warn(format!("Could not recover autosave: {error}")),
        }
    }

    pub(crate) fn discard_autosave(&mut self) {
        let id = self.active_tab().id;
        match self.documents.discard_autosave_recovery(id) {
            Ok(()) => self.info("Autosave discarded."),
            Err(error) => self.warn(format!("Could not discard autosave: {error}")),
        }
    }
}
