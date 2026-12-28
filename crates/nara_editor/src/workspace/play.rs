use super::*;

impl Workspace {
    pub fn refresh_schema(&mut self) {
        if let Err(error) = self.check_local_write(nara_project::workflow::SCHEMA_CACHE_PATH) {
            self.warn(error.to_string());
            return;
        }
        let wake = self.wake.clone();
        self.start_job(JobKind::Schema, move |scheduler, project, trust| {
            Job::refresh(scheduler, project.to_path_buf(), trust, wake)
        });
    }

    pub fn play(&mut self) {
        if self.session().gesture_active()
            || self.status != JobStatus::Idle
            || self.trust != ProjectTrust::Trusted
        {
            return;
        }
        if !self.live_deltas.is_empty() {
            self.post_play_review_open = true;
            return;
        }
        self.live_revision = self.live_revision.wrapping_add(1);
        self.live = live::LiveInspector::default();
        let scene = self.session().document().scene().clone();
        let prefabs = self.session().prefab_sources().clone();
        let schemas = self.session().registry().catalog().clone();
        let wake = self.wake.clone();
        self.steps = 0;
        self.live_deltas.clear();
        self.post_play_review_open = false;
        // Publish into the workspace before Finished, so retiring the worker cannot
        // discard final telemetry while the Console is hidden or between UI ticks.
        let perf = self.play_perf.clone();
        self.start_job(JobKind::Play, move |scheduler, project, trust| {
            Job::play(
                scheduler,
                project.to_path_buf(),
                scene,
                prefabs,
                schemas,
                trust,
                (wake, perf),
            )
        });
    }

    fn start_job(
        &mut self,
        kind: JobKind,
        start: impl FnOnce(&Submitter, &Path, ProjectTrust) -> std::io::Result<Job>,
    ) {
        if self.status != JobStatus::Idle {
            return;
        }
        if self.trust != ProjectTrust::Trusted {
            self.warn("Trust this project before building or running its Rust code");
            return;
        }
        let directory = self.project.directory();
        match start(&self.scheduler.submitter(), directory, self.trust) {
            Ok(worker) => {
                let origin = Rc::new(JobOrigin {
                    directory: directory.to_path_buf(),
                    kind,
                });
                self.job = Some(ProjectJob { origin, worker });
                self.status = match kind {
                    JobKind::Schema => JobStatus::Schema,
                    JobKind::Play => JobStatus::Building,
                };
                self.pending = None;
            }
            Err(error) => self.warn(error.to_string()),
        }
    }

    pub fn control_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn control(&mut self, control: PlayControl) {
        if self.control_pending() || !matches!(self.status, JobStatus::Running | JobStatus::Paused)
        {
            return;
        }
        if let Some(job) = &self.job {
            match job.worker.control(control) {
                Ok(()) => self.pending = Some(PendingPlayControl::Queued(control)),
                Err(error) => self.warn(format!("Could not send Play control: {error}")),
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(job) = &self.job {
            if job.origin.kind == JobKind::Schema {
                self.deferred_schema = None;
            }
            job.worker.stop();
            self.status = JobStatus::Stopping;
            self.pending = None;
        } else if self.deferred_schema.take().is_some() && self.status == JobStatus::Schema {
            self.status = JobStatus::Idle;
        }
    }

    pub fn dismiss_post_play(&mut self) {
        self.live_revision = self.live_revision.wrapping_add(1);
        self.live = live::LiveInspector::default();
        self.live_deltas.clear();
        self.post_play_review_open = false;
        self.post_play_summary.clear();
    }

    /// Drains background Schema/Play and AssetWatcher messages without blocking the UI loop.
    pub fn poll_background(&mut self, inspector_has_drafts: bool) -> bool {
        self.poll_with_state(inspector_has_drafts, |ws, state| {
            if inspector_has_drafts {
                ws.record_draft(state, ws.active_tab().id, "Pending Inspector edit");
            }
        })
    }

    pub(crate) fn poll_background_with_inspectors<'a>(
        &mut self,
        drafts: bool,
        panels: impl Iterator<Item = &'a crate::inspector::InspectorPanel>,
    ) -> bool {
        self.poll_with_state(drafts, |ws, state| {
            for panel in panels {
                panel.record_authoring_state(ws, state);
            }
        })
    }

    fn poll_with_state(
        &mut self,
        inspector_has_drafts: bool,
        inspect: impl FnOnce(&Self, &mut nara_editor_core::editor_ipc::AuthoringEditorState),
    ) -> bool {
        let mut changed = self.poll_jobs();
        changed |= self.poll_job();
        changed |= self.poll_control(inspect);
        changed |= self.poll_hot_reload(inspector_has_drafts);
        changed |= self.tick_autosave(std::time::Instant::now());
        if !self.session().gesture_active() && self.deferred_schema.is_some() {
            self.publish_deferred_schema();
            changed = true;
        }
        changed
    }

    fn poll_job(&mut self) -> bool {
        let Some(job) = &self.job else { return false };
        let origin = Rc::clone(&job.origin);
        let (messages, logs) = job.worker.drain();
        // Inspector sampling is continuous. Only changed observations should wake panes.
        let changed = messages.iter().any(|m| !matches!(m, Message::Sample(_)))
            || !logs.lines.is_empty()
            || logs.omitted != 0;
        for message in messages {
            self.receive_job_message(message, &origin);
        }
        for line in logs.lines {
            self.console.push(line);
        }
        if logs.omitted != 0 {
            self.warn(format!("... {} log lines omitted ...", logs.omitted));
        }
        changed
    }

    fn receive_job_message(&mut self, message: Message, origin: &Rc<JobOrigin>) {
        match message {
            Message::Started(play) => self.live.play = Some(play),
            Message::Review(review) => self.review_live(*review),
            Message::Sample(sample) => self.live.sample = Some(*sample),
            Message::Schema(catalog) if self.status != JobStatus::Stopping => {
                self.deferred_schema = Some(DeferredSchema {
                    origin: Rc::clone(origin),
                    catalog,
                });
                self.publish_deferred_schema();
            }
            Message::Schema(_) => {}
            Message::Play {
                state,
                mode,
                pending,
                steps,
            } => {
                if self.status != JobStatus::Stopping {
                    self.status = match state {
                        PlayState::Starting => JobStatus::Starting,
                        PlayState::Running if mode == EditorPlayMode::External => {
                            JobStatus::RunningExternal
                        }
                        PlayState::Running => JobStatus::Running,
                        PlayState::Paused => JobStatus::Paused,
                        PlayState::Exited(_) => self.status,
                    };
                }
                self.steps = steps;
                if self.pending == Some(PendingPlayControl::Delivered) && pending.is_none() {
                    self.pending = None;
                }
            }
            Message::PlayControlResult { control, result }
                if self.pending == Some(PendingPlayControl::Queued(control)) =>
            {
                match result {
                    Ok(()) => self.pending = Some(PendingPlayControl::Delivered),
                    Err(error) => {
                        self.pending = None;
                        self.warn(error);
                    }
                }
            }
            Message::PlayControlResult { .. } => {}
            Message::Finished(result) => self.finish_job(result),
        }
    }

    fn publish_deferred_schema(&mut self) {
        if self.session().gesture_active() {
            return;
        }
        let Some(schema) = self.deferred_schema.take() else {
            return;
        };
        if self.status == JobStatus::Schema && self.job.is_none() {
            self.status = JobStatus::Idle;
        }
        if schema.origin.directory != self.project.directory()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !Rc::ptr_eq(&schema.origin, &job.origin))
        {
            return;
        }
        let result = (|| -> Result<Vec<_>> {
            let registry = EditorRegistry::new(builtin_component_schemas()?, schema.catalog)?;
            if registry.catalog() == self.session().registry().catalog() {
                return Ok(Vec::new());
            }
            Ok(self.documents.set_registry_all(registry)?)
        })();
        match result {
            Ok(diagnostics) => {
                self.success("Schema refreshed");
                self.request_preview_assets();
                for error in diagnostics {
                    self.warn(error.to_string());
                }
            }
            Err(error) => self.warn(error.to_string()),
        }
    }

    fn finish_job(&mut self, result: Result<(), String>) {
        let was_play = self
            .job
            .as_ref()
            .is_some_and(|job| job.origin.kind == JobKind::Play);
        let unexpected_exit = was_play && result.is_err() && self.status != JobStatus::Stopping;
        if let Err(error) = result {
            if self
                .deferred_schema
                .as_ref()
                .is_some_and(|schema| schema.origin.kind == JobKind::Schema)
            {
                self.deferred_schema = None;
            }
            self.console.line(DiagnosticSeverity::Error, error);
        } else if self.status == JobStatus::Stopping {
            self.info("Stopped the project process");
        }
        if was_play {
            self.finish_live();
        }
        self.job = None;
        self.status = if self.deferred_schema.is_some() {
            JobStatus::Schema
        } else {
            JobStatus::Idle
        };
        self.pending = None;
        self.publish_deferred_schema();
        if was_play && !self.live_deltas.is_empty() {
            self.post_play_review_open = true;
            self.post_play_summary = if unexpected_exit {
                format!(
                    "Play ended unexpectedly with {} uncaptured live change(s). Keep them into authoring Undo or discard?",
                    self.live_deltas.len()
                )
            } else {
                format!(
                    "Play stopped with {} uncaptured live change(s). Keep them into authoring Undo or discard?",
                    self.live_deltas.len()
                )
            };
        }
    }
}

#[cfg(test)]
#[test]
fn review_gate_schema_preserves_tools() {
    use nara_editor_core::{EditorExtensionId, EditorMenuExtension};
    let (_tmp, mut ws) = crate::workspace::fixture();
    let stamp = ws.session().stamp();
    let command_id = EditorExtensionId::new("tools.review.run").unwrap();
    ws.extensions
        .install(nara_editor_core::ExtensionContribution {
            inspector_fields: vec![],
            owner: "tools.review".into(),
            bundle: nara_editor_core::EditorExtensionBundle {
                menu_items: vec![EditorMenuExtension {
                    id: EditorExtensionId::new("tools.review.marker").unwrap(),
                    label: "Marker".into(),
                    menu_path: "Tools".into(),
                    command_id: command_id.clone(),
                    shortcut: None,
                }],
                ..Default::default()
            },
            commands: vec![nara_editor_core::ExtensionCommandBinding {
                id: command_id,
                grant: nara_editor_core::ExtensionEditGrant::ReadOnly,
                available: None,
                handler: std::sync::Arc::new(|_, _| Ok(Vec::new())),
            }],
        })
        .unwrap();
    assert_eq!(stamp, ws.session().stamp());
    assert_eq!(ws.extensions.catalog().menu_items().count(), 1);
    let origin = Rc::new(JobOrigin {
        directory: ws.project.directory().to_path_buf(),
        kind: JobKind::Schema,
    });
    ws.deferred_schema = Some(DeferredSchema {
        origin,
        catalog: ComponentSchemaCatalog::default(),
    });
    ws.pending_reload_flags = 0;
    ws.publish_deferred_schema();
    assert!(ws.deferred_schema.is_none());
    assert_ne!(ws.pending_reload_flags & super::hot_reload::PREVIEW, 0);
    let refreshed = ws.session().stamp();
    ws.deferred_schema = Some(DeferredSchema {
        origin: Rc::new(JobOrigin {
            directory: ws.project.directory().to_path_buf(),
            kind: JobKind::Schema,
        }),
        catalog: ComponentSchemaCatalog::default(),
    });
    ws.publish_deferred_schema();
    assert_eq!(ws.session().stamp(), refreshed);
    let after = ws.extensions.catalog().menu_items().count();
    assert_eq!(after, 1);
}
