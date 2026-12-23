use super::*;

impl Workspace {
    pub(super) fn poll_hot_reload(&mut self, inspector_has_drafts: bool) -> bool {
        let mut changed = false;
        let mut messages = Vec::new();
        if let Some(hot_reload) = &self.hot_reload {
            loop {
                match hot_reload.messages.try_recv() {
                    Ok(msg) => messages.push(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        messages.push(HotReloadMessage::WorkerExited);
                        break;
                    }
                }
            }
        }
        let mut worker_exited = false;
        for message in messages {
            match message {
                HotReloadMessage::ChangesDetected(flags) => {
                    self.pending_reload_flags |= flags;
                    self.retry_reload_after = None;
                }
                HotReloadMessage::Warning(warning) => {
                    self.warn(warning);
                    changed = true;
                }
                HotReloadMessage::WorkerExited => {
                    worker_exited = true;
                }
                HotReloadMessage::Prepared(flags, result) => {
                    let result = result.map(|boxed| *boxed);
                    if let Some(hot_reload) = &mut self.hot_reload {
                        hot_reload.finish_in_flight();
                    }
                    changed |= self.apply_prepared_reload(flags, result, inspector_has_drafts);
                }
            }
        }
        if worker_exited {
            self.restart_loader();
            changed = true;
        }
        let blocked = self.session().gesture_active() || inspector_has_drafts;
        if self.pending_reload_flags != 0
            && !blocked
            && self
                .retry_reload_after
                .is_none_or(|time| std::time::Instant::now() >= time)
            && let Some(assets) = self
                .hot_reload
                .as_ref()
                .filter(|hr| !hr.is_in_flight())
                .map(HotReload::preview_assets_arc)
            && let Ok(request) = self.reload_request(self.pending_reload_flags, assets)
        {
            let flags = std::mem::take(&mut self.pending_reload_flags);
            if let Some(hot_reload) = &mut self.hot_reload
                && !hot_reload.submit_prepare(request)
            {
                self.pending_reload_flags |= flags;
                self.restart_loader();
                changed = true;
            }
        }
        changed
    }

    pub(super) fn restart_loader(&mut self) {
        self.pending_reload_flags |= hot_reload::EXTERNAL;
        self.retry_reload_after = None;
        let assets = self.hot_reload.take().map(|mut old| {
            self.pending_reload_flags |= old.finish_in_flight();
            self.warn("Asset worker exited unexpectedly. Restarting hot reload.");
            let assets = old.preview_assets_arc();
            old.retire();
            assets
        });
        match HotReload::start(
            self.retirements.clone(),
            self.project.directory().to_owned(),
            self.project.asset_directory().to_owned(),
            self.wake.clone(),
        ) {
            Ok(mut worker) => {
                if let Some(assets) = assets {
                    worker.set_assets((*assets).clone());
                }
                worker.autosave_at(self.autosave_at);
                self.hot_reload = Some(worker);
            }
            Err(error) => self.warn(format!("Could not restart hot reload: {error}")),
        }
    }

    pub(super) fn reload_request(
        &self,
        flags: u8,
        assets: std::sync::Arc<PreviewAssets>,
    ) -> Result<ReloadRequest> {
        let guard = self.reload_guard();
        let external = flags & (hot_reload::EXTERNAL | hot_reload::DISCOVER) != 0;
        let sessions = guard
            .tabs
            .iter()
            .map(|tab| tab.stamp.id)
            .filter(|id| external || *id == guard.active)
            .map(|id| Ok((id, self.documents.session(id)?.snapshot_for_background()?)))
            .collect::<Result<_>>()?;
        Ok(ReloadRequest {
            guard,
            project: self.project.clone(),
            sessions,
            assets,
            flags,
            sources: self
                .documents
                .open_sources()
                .map(|(asset, scene)| (asset, scene.id))
                .collect(),
        })
    }

    pub(super) fn reload_guard(&self) -> ReloadGuard {
        ReloadGuard {
            active: self.active_tab().id,
            index: self.asset_scan_revision,
            tabs: self
                .tabs
                .iter()
                .map(|tab| {
                    let session = self
                        .documents
                        .session(tab.id)
                        .expect("tab must have an open document");
                    ReloadTab {
                        stamp: session.stamp(),
                        asset: tab.opened_asset,
                        dirty: session.is_dirty(),
                        path: session.document().path().map(PathBuf::from),
                    }
                })
                .collect(),
        }
    }

    fn retry_reload(&mut self, flags: u8, error: String) -> bool {
        // Retain the strongest outstanding intent without spinning on a permanently invalid file.
        self.pending_reload_flags |= flags;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        self.retry_reload_after = Some(deadline);
        if let Some(hr) = &self.hot_reload {
            hr.retry_at(deadline);
        }
        let message = format!("Asset reload kept the current preview: {error}");
        let report = self
            .hot_reload
            .as_mut()
            .is_some_and(|hr| hr.record_error(message.clone()));
        if report {
            self.warn(message);
        }
        report
    }

    pub(super) fn apply_prepared_reload(
        &mut self,
        flags: u8,
        prepared: Result<PreparedReload, String>,
        inspector_has_drafts: bool,
    ) -> bool {
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return self.retry_reload(flags, error),
        };
        if self.reload_guard() != prepared.guard
            || self.session().gesture_active()
            || inspector_has_drafts
        {
            self.pending_reload_flags |= flags;
            return false;
        }
        let index_changed = prepared.project.asset_database() != self.project.asset_database();
        let assets_changed = !self.preview_assets().same_content(&prepared.assets);
        let sources_changed = flags & (hot_reload::EXTERNAL | hot_reload::DISCOVER) != 0;
        if sources_changed {
            if let Err(error) = self
                .documents
                .reload_open_sources(prepared.disks, prepared.prefabs)
            {
                return self.retry_reload(flags, error.to_string());
            }
            // A glTF buffer can change independently of its model and the scene preview.
            self.thumbnail_revision = self.thumbnail_revision.wrapping_add(1);
        }
        self.retry_reload_after = None;
        if index_changed {
            let selected = self.selected_asset_id();
            self.project = prepared.project;
            self.update_asset_browser(selected);
        }
        if let Some(hot_reload) = &mut self.hot_reload {
            hot_reload.set_assets(prepared.assets);
        }
        if assets_changed {
            self.preview_assets_revision.advance();
        }
        index_changed || assets_changed || sources_changed
    }
}
