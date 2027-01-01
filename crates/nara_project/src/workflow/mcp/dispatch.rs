use super::*;

impl Schedule {
    // Permits stay charged in the scheduler, bounding ingress even under backpressure.
    pub(super) fn ingest(
        &mut self,
        receive: &mpsc::Receiver<IncomingCall>,
        deadline: &mut Option<Instant>,
    ) {
        loop {
            match receive.try_recv() {
                Ok(item) => self.waiting.push_back(item),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    deadline.get_or_insert_with(|| Instant::now() + SHUTDOWN_TIMEOUT);
                    return;
                }
            }
        }
    }

    pub(super) fn respond(
        &mut self,
        reply: &mpsc::SyncSender<Reply>,
        bytes: Vec<u8>,
        receive: &mpsc::Receiver<IncomingCall>,
        shutdown: &AtomicBool,
        deadline: &mut Option<Instant>,
    ) -> io::Result<()> {
        let mut pending = Reply::Encoded(bytes);
        loop {
            if shutdown.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match reply.try_send(pending) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Err(mpsc::TrySendError::Full(value)) => pending = value,
            }
            self.ingest(receive, deadline);
            // Leave half the EOF budget for cancellation and process retirement
            // when the peer has stopped consuming replies altogether.
            if deadline.is_some_and(|end| {
                end.saturating_duration_since(Instant::now()) <= SHUTDOWN_TIMEOUT / 2
            }) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Session<'_> {
    pub(super) fn dispatch(
        &mut self,
        receive: mpsc::Receiver<IncomingCall>,
        reply: &mpsc::SyncSender<Reply>,
        active: &mut Option<InFlightCall>,
        drain_deadline: &mut Option<Instant>,
    ) -> io::Result<()> {
        let wait = Duration::from_millis(5);
        let shutdown = self.shutdown.clone();
        let mut queue = Schedule::default();
        while !shutdown.load(Ordering::Acquire) {
            // Completed background launches and RPCs must release their previous
            // owner even if the client keeps stdin open without sending another call.
            self.poll_handover();
            if let Some(result) = active.as_ref().and_then(|job| job.done.poll()) {
                let job = active.take().unwrap();
                let mut bytes = vec![];
                self.complete_in_flight(job.meta, result?, &mut bytes)?;
                queue.respond(reply, bytes, &receive, &shutdown, drain_deadline)?;
                continue;
            }
            queue.ingest(&receive, drain_deadline);
            if drain_deadline.is_some_and(|end| Instant::now() >= end) {
                let reject = |id| {
                    let _ = reply.try_send(Reply::Rejected(
                        id,
                        RpcError::new(RpcCode::Server, "MCP request cancelled at shutdown"),
                    ));
                };
                if let Some(job) = active.as_ref() {
                    job.cancelled.store(true, Ordering::Release);
                    reject(job.meta.id.clone());
                }
                for (call, _) in queue.waiting {
                    if let Ok(Call { id: Some(id), .. }) = call {
                        reject(id);
                    }
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "MCP request did not finish on EOF",
                ));
            }
            let Some((call, admission)) =
                queue.next(self.lifecycle == Lifecycle::Ready, active.is_some())
            else {
                if drain_deadline.is_some() {
                    if active.is_none() {
                        break;
                    }
                    thread::sleep(wait);
                } else if let Ok(item) = receive.recv_timeout(wait) {
                    queue.waiting.push_back(item);
                }
                continue;
            };
            self.ingress = admission.sequence;
            if self.ingress < self.stopped_through
                && matches!(session_op(&call), Some("start" | "restart" | "rebuild"))
            {
                admission.store(true, Ordering::Release);
            }
            let mut bytes = Vec::new();
            self.permit = Some(admission.permit);
            match call {
                Ok(call) if active.is_some() => {
                    self.handle(call, &admission.cancelled, &shutdown, &mut bytes)?
                }
                Ok(call) => {
                    *active =
                        self.handle_or_spawn(call, &admission.cancelled, &shutdown, &mut bytes)?
                }
                Err(error) => rpc::send_error(&mut bytes, &Value::Null, error)?,
            }
            self.permit = None;
            if !bytes.is_empty() {
                queue.respond(reply, bytes, &receive, &shutdown, drain_deadline)?;
            }
        }
        Ok(())
    }

    pub(super) fn handle_or_spawn(
        &mut self,
        call: Call,
        cancelled: &Arc<AtomicBool>,
        shutdown: &Arc<AtomicBool>,
        output: &mut impl Write,
    ) -> io::Result<Option<InFlightCall>> {
        if self.lifecycle == Lifecycle::Ready
            && call.id.is_some()
            && call.method == "tools/call"
            && let Some(params) = call.params.as_ref()
            && params.is_object()
            && let Ok(mut parsed) = ToolCall::parse(params.clone())
        {
            let detail = parsed.take_detail();
            let async_mode = async_mode(parsed.tool, &parsed.arguments);
            let managed = self.uses_game(parsed.tool, &parsed.arguments);
            let slow_sync = !cancelled.load(Ordering::Acquire)
                && detail.is_ok()
                && matches!(async_mode, Ok(false))
                && parsed.arguments.is_object()
                && parsed
                    .tool
                    .access_denial(self.options, &parsed.arguments)
                    .is_none()
                && (managed || should_run_non_blocking(parsed.tool, &parsed.arguments));
            if slow_sync {
                let id = call.id.clone().unwrap();
                let causal = rpc::causal_call(parsed.tool, &parsed.arguments);
                let cap = rpc::call_cap(matches!(detail, Ok(true)), causal);
                let tool = parsed.tool;
                let _ = tools::take(&mut parsed.arguments, "async");
                let cancel_flag = Arc::clone(cancelled);
                let shutdown_flag = Arc::clone(shutdown);
                let mut meta = InFlightMeta {
                    causal,
                    perf: parsed.tool == Tool::Observe && parsed.arguments["view"] == "perf",
                    id,
                    tool,
                    cap,
                    fingerprint: None,
                    channel: None,
                };
                let done = if managed {
                    let Some((mut game, generation)) = self.take_active_game(cancelled) else {
                        let result = self.unavailable();
                        self.record_outcome(parsed.tool, &parsed.arguments, &result);
                        rpc::send_tool(output, &meta.id, tool, &result, &self.ops, cap)?;
                        return Ok(None);
                    };
                    meta.channel = event_channel(tool, &parsed.arguments);
                    super::super::Completion::spawn(tool.name(), move || {
                        let (out, dead) =
                            control::execute_game_rpc(&mut game, tool, &parsed.arguments, || {
                                cancel_flag.load(Ordering::Acquire)
                                    || shutdown_flag.load(Ordering::Acquire)
                            });
                        InFlightResult::Game(out, generation, (!dead).then(|| Box::new(game)))
                    })?
                } else {
                    let fingerprint = match self.check_cooldown(tool, &parsed.arguments) {
                        Ok(key) => key,
                        Err(result) => {
                            rpc::send_tool(output, &meta.id, tool, &result, &self.ops, cap)?;
                            return Ok(None);
                        }
                    };
                    let channel = event_channel(parsed.tool, &parsed.arguments);
                    let project = self.project.to_path_buf();
                    let options = *self.options;
                    let editor_dir = self.editor_ipc_dir.map(Path::to_path_buf);
                    let spool = self.spool.clone();
                    self.worker_cancel = Some(cancelled.clone());
                    meta.channel = channel;
                    meta.fingerprint = Some(fingerprint);
                    let mut transaction = (tool == Tool::Edit
                        && parsed.arguments["op"] == "commit"
                        && parsed.arguments.get("proposal_id").is_none())
                    .then(|| std::mem::take(&mut self.edits));
                    let args = parsed.arguments;
                    super::super::Completion::spawn("nara-mcp-tool", move || {
                        let mut tc = ToolControl::new(&cancel_flag, TOOL_TIMEOUT);
                        tc.shutdown = Some(&shutdown_flag);
                        tc.events = Some(&spool);
                        if let Some(mut edits) = transaction.take() {
                            let out = tc.stop_before_tool(tool).unwrap_or_else(|| {
                                edits.execute(&project, editor_dir.as_deref(), args)
                            });
                            return InFlightResult::Edit(out, edits);
                        }
                        let out =
                            tool.execute(&project, &options, editor_dir.as_deref(), args, &tc);
                        InFlightResult::Tool(out)
                    })?
                };
                return Ok(Some(InFlightCall {
                    _permit: self.permit.clone(),
                    meta,
                    cancelled: cancelled.clone(),
                    done,
                }));
            }
        }
        self.handle(call, cancelled, shutdown, output)?;
        Ok(None)
    }

    pub(super) fn complete_in_flight(
        &mut self,
        meta: InFlightMeta,
        finished: InFlightResult,
        output: &mut impl Write,
    ) -> io::Result<()> {
        self.worker_cancel = None;
        let mut result = match finished {
            InFlightResult::Tool(result) => result,
            InFlightResult::Edit(result, edits) => {
                self.edits = edits;
                result
            }
            InFlightResult::Game(result, generation, game) => {
                self.restore_active_game(generation, game);
                result
            }
        };
        if meta.perf && !meta.causal {
            rpc::fit_perf(&meta.id, &mut result, meta.cap);
        } else if meta.causal {
            rpc::fit_causal(&meta.id, &mut result, &self.ops, meta.cap);
        }
        self.finish_call(meta.tool, meta.channel, meta.fingerprint, &result);
        rpc::send_tool(output, &meta.id, meta.tool, &result, &self.ops, meta.cap)
    }
}
