use super::*;

impl Session<'_> {
    pub(super) fn stopping(&self) -> bool {
        self.managed.retiring.load(Ordering::Acquire) != 0
            || match &self.managed.generation {
                Generation::Starting { cancelled, .. } => *cancelled,
                Generation::BorrowedForRpc { retire, .. } => *retire,
                Generation::Retiring => true,
                _ => false,
            }
    }

    pub(in crate::workflow::mcp) fn unavailable(&self) -> ToolOutput {
        if matches!(self.managed.generation, Generation::Idle) {
            inactive()
        } else {
            ToolOutput::error("session_busy", "The supervised session is busy.")
        }
    }

    pub(in crate::workflow::mcp) fn poll_handover(&mut self) {
        match &mut self.managed.generation {
            Generation::BorrowedForRpc { job: Some(job), .. } => {
                if self
                    .ops
                    .status(&job.op_id)
                    .is_none_or(|s| s.finished_ms.is_some())
                {
                    let game = job.receiver.try_recv().ok().flatten();
                    self.restore_active_game(self.managed.session_gen, game);
                }
            }
            Generation::Starting {
                op_id,
                candidate,
                previous,
                cancelled,
            } => {
                let status = self.ops.status(op_id);
                if status.as_ref().is_some_and(|s| s.finished_ms.is_none()) {
                    return;
                }
                // The launch thread sends before reporting its final timeout/cancellation check.
                let accepted = status
                    .is_some_and(|s| s.state == crate::workflow::ops::BackgroundOpState::Completed);
                let old = previous.take();
                let next = match candidate.try_recv() {
                    Ok(game) if *cancelled || !accepted => {
                        self.retire(game);
                        old
                    }
                    Ok(game) => {
                        self.managed.session_gen += 1;
                        if let Some(game) = old {
                            self.retire(*game);
                        }
                        Some(Box::new(game))
                    }
                    Err(_) => old,
                };
                self.managed.generation = next.map_or_else(|| self.vacant(), Generation::Active);
            }
            _ => (),
        }
    }

    pub(in crate::workflow::mcp) fn accept_game(&mut self) {
        self.poll_handover();
        if matches!(self.managed.generation, Generation::Retiring)
            && self.managed.retiring.load(Ordering::Acquire) == 0
        {
            self.managed.generation = Generation::Idle;
        }
        // Poll without waiting for a worker that currently owns the channel.
        let exited = self.managed.active().and_then(|game| {
            let mut host = match game.host.try_lock() {
                Ok(host) => host,
                Err(std::sync::TryLockError::WouldBlock) => return None,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Some("managed game state poisoned".into());
                }
            };
            match host.poll_exit() {
                Ok(Some(status)) => Some(format!("managed game exited ({status})")),
                Ok(None) => None,
                Err(error) => Some(format!("managed game poll failed: {error}")),
            }
        });
        if let Some(reason) = exited
            && let Some(game) = self.managed.take_active()
        {
            self.managed.generation = Generation::Retiring;
            self.retire_with_reason(*game, Some(reason));
        }
    }

    // Policy pause may change outside MCP. Refresh on a worker and publish only to
    // the generation that initiated the observation. Never wait on the control lane.
    pub(super) fn refresh_status(&mut self) {
        if let Some(count) = self.spool.cached_losses() {
            self.managed.cached_losses = count;
        }
        if self
            .managed
            .runtime_poll
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.managed.runtime_poll.take().unwrap().join() {
                Ok((generation, control_gen, Some(paused)))
                    if generation == self.managed.session_gen =>
                {
                    if let Some(game) = self.managed.active_mut()
                        && game.control_gen == control_gen
                    {
                        game.paused = paused;
                    }
                }
                Err(_) => self
                    .managed
                    .retirement_failed
                    .store(true, Ordering::Release),
                _ => (),
            }
        }
        if self.managed.runtime_poll.is_none()
            && let Some(game) = self.managed.active()
        {
            let control_gen = game.control_gen;
            let host = Arc::downgrade(&game.host);
            let artifacts = game.artifacts.clone();
            let generation = self.managed.session_gen;
            let spool = self.spool.clone();
            self.managed.runtime_poll = thread::Builder::new()
                .name("nara-mcp-runtime-status".into())
                .spawn(move || {
                    let _artifacts = artifacts;
                    let paused = host.upgrade().and_then(|host| {
                        let mut host = host.try_lock().ok()?;
                        let status = host.poll_status();
                        let _ = host.drain_events(&spool);
                        status.ok().map(|value| value.stamp.paused)
                    });
                    (generation, control_gen, paused)
                })
                .ok();
        }
    }

    pub(super) fn editor_status(&mut self) -> Value {
        if self
            .managed
            .editor_poll
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.managed.editor_poll.take().unwrap().join() {
                Ok(status) => self.managed.editor_status = Some((Instant::now(), status)),
                Err(_) => self
                    .managed
                    .retirement_failed
                    .store(true, Ordering::Release),
            }
        }
        if self.managed.editor_poll.is_none()
            && self
                .managed
                .editor_status
                .as_ref()
                .is_none_or(|(time, _)| time.elapsed() > Duration::from_millis(250))
        {
            let project = self.project.to_path_buf();
            let options = *self.options;
            let editor_dir = self.editor_ipc_dir.map(Path::to_path_buf);
            let shutdown = Arc::clone(&self.shutdown);
            self.managed.editor_poll = thread::Builder::new()
                .name("nara-mcp-editor-status".into())
                .spawn(move || {
                    let control = ToolControl::new(&shutdown, TOOL_TIMEOUT);
                    let status = Tool::Observe.execute(
                        &project,
                        &options,
                        editor_dir.as_deref(),
                        json!({"view":"status"}),
                        &control,
                    );
                    status.value
                })
                .ok();
        }
        self.managed
            .editor_status
            .as_ref()
            .map_or_else(|| json!({"state":"pending"}), |(_, status)| status.clone())
    }

    pub(super) fn start(&mut self, op: SessionOp, mode: Option<DevLaunchMode>) -> ToolOutput {
        self.accept_game();
        if self.stopping()
            || !matches!(
                self.managed.generation,
                Generation::Idle | Generation::Active(_)
            )
            || (matches!(op, SessionOp::Start) && self.managed.active().is_some())
        {
            return ToolOutput::invalid("A managed session is already starting or running");
        }
        let project = self.project.to_path_buf();
        let active = self.managed.active();
        let mode = mode
            .or_else(|| active.map(|game| game.mode))
            .unwrap_or(DevLaunchMode::Headless);
        let existing = if matches!(op, SessionOp::Restart) {
            active.map(|game| (game.executable.clone(), Arc::clone(&game.artifacts)))
        } else {
            None
        };
        let kind = match op {
            SessionOp::Restart => "restart",
            SessionOp::Rebuild => "rebuild",
            _ => "start",
        };
        let (send, receive) = mpsc::sync_channel(1);
        let output = self.background(kind, EventChannel::BuildStage, move |control| {
            if let Some(result) = control.stop_before_tool(Tool::Session) {
                return result;
            }
            let result = launch(project, mode, existing, control, &send);
            control.finish(Tool::Session, result)
        });
        if let Some(id) = output.value["op_id"].as_str() {
            self.managed.generation = Generation::Starting {
                op_id: id.into(),
                candidate: receive,
                previous: self.managed.take_active(),
                cancelled: false,
            };
        }
        output
    }

    pub(in crate::workflow::mcp) fn take_active_game(
        &mut self,
        cancel: &Arc<AtomicBool>,
    ) -> Option<(Game, u64)> {
        self.accept_game();
        let game = self.managed.take_active()?;
        self.managed.generation = Generation::BorrowedForRpc {
            cancel: cancel.clone(),
            job: None,
            retire: false,
        };
        Some((*game, self.managed.session_gen))
    }

    pub(super) fn vacant(&self) -> Generation {
        if self.managed.retiring.load(Ordering::Acquire) == 0 {
            Generation::Idle
        } else {
            Generation::Retiring
        }
    }

    pub(in crate::workflow::mcp) fn restore_active_game(
        &mut self,
        generation: u64,
        game: Option<Box<Game>>,
    ) {
        if generation != self.managed.session_gen {
            return;
        }
        let Generation::BorrowedForRpc { retire, .. } = self.managed.generation else {
            return;
        };
        if let Some(game) = game {
            if !retire {
                self.managed.generation = Generation::Active(game);
                return;
            }
            self.retire(*game);
        }
        self.managed.generation = self.vacant();
    }

    pub(super) fn retire(&self, game: Game) -> ToolOutput {
        self.retire_with_reason(game, None)
    }

    pub(super) fn retire_with_reason(&self, game: Game, reason: Option<String>) -> ToolOutput {
        self.managed.retiring.fetch_add(1, Ordering::AcqRel);
        let retirement = Worker(self.managed.retiring.clone());
        let failed = self.managed.retirement_failed.clone();
        self.background("stop", EventChannel::Lifecycle, move |control| {
            // The guard outlives the process even if stop fails or unwinds.
            let _retirement = retirement;
            let game = game;
            let result = game.host().and_then(|mut host| {
                let result = host.stop();
                let _ = host.drain_events(&game.spool);
                result
            });
            if let Some(reason) = reason {
                control.event(EventChannel::Lifecycle, EventLevel::Warning, &reason);
            }
            if result.is_err() {
                failed.store(true, Ordering::Release);
            }
            match result {
                Ok(outcome) => ToolOutput::report(
                    &json!({"state":"inactive", "stop":format!("{outcome:?}")}),
                    &[],
                ),
                Err(error) => session_error(error),
            }
        })
    }
}
