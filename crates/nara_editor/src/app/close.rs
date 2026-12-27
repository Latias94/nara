use super::*;

pub(super) enum PendingClose {
    Window(ClosePlan),
    Project(PathBuf),
}

impl Drop for EditorApp {
    fn drop(&mut self) {
        self.assets_panel.retire(&self.retirements);
        if let Some(workspace) = self.workspace.as_mut() {
            workspace.shutdown();
        }
        if !self.retirements.wait(std::time::Duration::from_secs(15)) {
            eprintln!("Editor shutdown timed out waiting for background workers");
        }
    }
}

impl EditorApp {
    pub(super) fn draft_count(&self) -> usize {
        self.inspector_panel.draft_count() + self.additional_drafts()
    }

    fn additional_drafts(&self) -> usize {
        self.panels
            .instances()
            .filter_map(|p| p.inspector.as_ref())
            .map(|p| p.draft_count())
            .sum()
    }

    pub(super) fn request_close(&mut self, plan: &ClosePlan, reason: CloseReason) -> CloseDecision {
        // Automated verification exits cleanly without interactive confirmation prompts.
        if self.verify.is_some()
            && !self
                .workspace
                .as_ref()
                .is_some_and(Workspace::has_pending_live_review)
        {
            return CloseDecision::Allow;
        }
        if reason != CloseReason::SessionExit
            && !plan.surfaces().is_empty()
            && plan.surfaces().iter().all(|&id| {
                self.panels.surface(id).is_some_and(|p| {
                    p.surface.0 > OVERLAY.0
                        && p.inspector.as_ref().is_none_or(|panel| !panel.has_drafts())
                })
            })
        {
            return CloseDecision::Allow;
        }
        // Keep core editor panes open during ordinary tab close clicks.
        if reason != CloseReason::SessionExit {
            if let Some(ws) = &mut self.workspace {
                ws.warn("Editor panes stay open. Drag a floating pane back or use Dock.");
            }
            return CloseDecision::Cancel;
        }
        if let Some(pending) = &self.pending_close {
            return match pending {
                PendingClose::Window(_) => CloseDecision::Defer,
                PendingClose::Project(_) => CloseDecision::Cancel,
            };
        }
        let decision = check_close(self.workspace.as_ref(), self.draft_count());
        if decision == CloseDecision::Defer {
            self.pending_close = Some(PendingClose::Window(plan.clone()));
            self.panels.mark(SCENE);
            if let Some(proxy) = &self.proxy {
                let _ = proxy.send_event(HostEvent::Commands(vec![
                    HostCommand::Redraw(OVERLAY),
                    HostCommand::Redraw(SCENE),
                ]));
            }
        }
        if decision == CloseDecision::Allow {
            self.viewport.clear_ai_overlay();
        }
        decision
    }

    pub(super) fn open_project_dir(&mut self, dir: &Path) -> bool {
        if self.pending_close.is_some() {
            return false;
        }
        if check_close(self.workspace.as_ref(), self.draft_count()) == CloseDecision::Defer {
            self.pending_close = Some(PendingClose::Project(dir.to_owned()));
            return true;
        }
        self.replace_project(dir)
    }

    pub(super) fn resolve_close(&mut self, choice: &str, commands: &mut Vec<HostCommand>) -> bool {
        let Some(target) = self.pending_close.take() else {
            return false;
        };
        let drafts = self.draft_count();
        let other_drafts = self.additional_drafts();
        let reviewing_live = self
            .workspace
            .as_ref()
            .is_some_and(Workspace::has_pending_live_review);
        let decision = if choice == "review_drafts" && !reviewing_live {
            let review = self
                .panels
                .instances()
                .find(|p| p.inspector.as_ref().is_some_and(|panel| panel.has_drafts()))
                .map(|p| p.surface);
            let panel = review
                .and_then(|id| self.panels.surface_mut(id)?.inspector.as_deref_mut())
                .unwrap_or(&mut self.inspector_panel);
            if let Some(ws) = &mut self.workspace {
                panel.review_drafts(ws);
            }
            commands.push(HostCommand::Show(review.unwrap_or(INSPECTOR)));
            CloseDecision::Cancel
        } else if choice == "save"
            && !reviewing_live
            && let Some(ws) = &mut self.workspace
        {
            match self.inspector_panel.save_assets(ws, true) {
                Ok(()) => save_and_close(
                    Some(ws),
                    self.inspector_panel.unapplied_count() + other_drafts,
                ),
                Err(error) => {
                    ws.warn(format!("Close cancelled: {error}"));
                    CloseDecision::Defer
                }
            }
        } else {
            decide_close(self.workspace.as_mut(), drafts, choice)
        };
        if decision == CloseDecision::Defer {
            self.pending_close = Some(target);
        } else {
            match target {
                PendingClose::Window(plan) => {
                    if decision == CloseDecision::Allow {
                        self.viewport.clear_ai_overlay();
                    }
                    if let Some(proxy) = &self.proxy {
                        let _ = proxy.send_event(HostEvent::ResolveClose { plan, decision });
                    }
                }
                PendingClose::Project(dir) if decision == CloseDecision::Allow => {
                    self.replace_project(&dir);
                }
                PendingClose::Project(_) => {}
            }
        }
        true
    }

    pub(super) fn sync_close(&self, store: &mut DataStore) {
        set_bool(store, "nara.close.open", self.pending_close.is_some());
        if let (Some(target), Some(ws)) = (&self.pending_close, &self.workspace) {
            let has_drafts = self.inspector_panel.unapplied_count() + self.additional_drafts() != 0;
            let has_untitled = ws.has_dirty_untitled();
            let has_live = ws.has_pending_live_review();
            let switching = matches!(target, PendingClose::Project(_));
            let title = if switching {
                "Switch Projects"
            } else {
                "Close Editor"
            };
            let detail = if has_live {
                format!(
                    "Keep {} runtime change(s) from Play as authoring edits, or discard them.",
                    ws.live_deltas.len()
                )
            } else if has_drafts {
                draft_close_detail(
                    ws,
                    self.inspector_panel.unapplied_count() + self.additional_drafts(),
                )
            } else if has_untitled {
                "Untitled has unsaved edits. Cancel to use Save Scene As, or discard all changes."
                    .to_owned()
            } else {
                "Save or discard changes to your scenes, prefabs and animations.".to_owned()
            };
            set_str(store, "nara.close.title", title);
            set_str(store, "nara.close.detail", detail);
            set_str(
                store,
                "nara.close.save_label",
                if switching {
                    "Save & Switch"
                } else {
                    "Save & Close"
                },
            );
            set_bool(store, "nara.close.has_drafts", has_drafts);
            set_bool(
                store,
                "nara.close.has_dirty",
                ws.has_dirty_documents() || self.inspector_panel.animation_pending(),
            );
            set_bool(store, "nara.close.has_untitled", has_untitled);
            set_bool(store, "nara.close.has_live", has_live);
        }
    }
}

fn draft_close_detail(ws: &Workspace, drafts: usize) -> String {
    let dirty = ws
        .tabs
        .iter()
        .filter(|t| {
            ws.documents
                .session(t.id)
                .is_ok_and(|s| s.is_dirty() || s.gesture_active())
        })
        .count();
    let plural = |n| if n == 1 { "" } else { "s" };
    let drafts = format!("{drafts} unapplied Inspector draft{}", plural(drafts));
    if dirty == 0 {
        return format!("Review or discard {drafts}.");
    }
    let untitled = if ws.has_dirty_untitled() {
        " (1 untitled)"
    } else {
        ""
    };
    format!(
        "{drafts} and {dirty} unsaved document{}{untitled}. Discard All Changes will remove both.",
        plural(dirty)
    )
}

fn check_close(workspace: Option<&Workspace>, drafts: usize) -> CloseDecision {
    if drafts > 0
        || workspace.is_some_and(|ws| {
            ws.has_pending_live_review()
                || !ws
                    .prepare_close(drafts)
                    .is_ok_and(|requirements| requirements.is_clean())
        })
    {
        CloseDecision::Defer
    } else {
        CloseDecision::Allow
    }
}

fn decide_close(workspace: Option<&mut Workspace>, drafts: usize, choice: &str) -> CloseDecision {
    if choice == "cancel" {
        return CloseDecision::Cancel;
    }
    match workspace {
        Some(ws) if ws.has_pending_live_review() => {
            match choice {
                "keep_live" if ws.keep_live_all() => {}
                "discard_live" => ws.dismiss_post_play(),
                _ => return CloseDecision::Defer,
            }
            check_close(Some(ws), drafts)
        }
        other => match choice {
            "save" => save_and_close(other, drafts),
            "discard" => {
                if let Some(ws) = other {
                    ws.clear_autosaves(true);
                }
                CloseDecision::Allow
            }
            _ => CloseDecision::Cancel,
        },
    }
}

fn save_and_close(workspace: Option<&mut Workspace>, drafts: usize) -> CloseDecision {
    let Some(ws) = workspace else {
        return CloseDecision::Cancel;
    };
    match ws.save_all(drafts).and_then(|()| ws.prepare_close(drafts)) {
        Ok(requirements) if requirements.is_clean() => return CloseDecision::Allow,
        Ok(_) => ws.warn("Close cancelled. Resolve outstanding changes first."),
        Err(error) => ws.warn(format!("Close cancelled: {error:#}")),
    }
    CloseDecision::Cancel
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{fixture, stage_post_play_review};
    use nara_core::{Vec2, vfs::VfsPath};
    use nara_editor_core::EditorDocument;

    #[test]
    fn clean_active_tab_cannot_hide_either_modified_scene() {
        let (_copy, mut ws) = fixture();
        let first = ws.create(Vec2::ZERO, None, None).unwrap();
        assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
        let second = ws.create(Vec2::ONE, None, None).unwrap();
        assert!(ws.open_asset(&VfsPath::new("power-cell.prefab.ron").unwrap()));
        assert!(!ws.session().is_dirty());
        assert_eq!(ws.prepare_close(0).unwrap().dirty_documents.len(), 2);
        assert!(matches!(
            save_and_close(Some(&mut ws), 1),
            CloseDecision::Cancel
        ));
        assert_eq!(ws.prepare_close(0).unwrap().dirty_documents.len(), 2);
        assert!(matches!(
            save_and_close(Some(&mut ws), 0),
            CloseDecision::Allow
        ));
        for (tab, entity) in ws.tabs.iter().zip([first, second]) {
            let session = ws.documents.session(tab.id).unwrap();
            let disk = EditorDocument::open(session.document().path().unwrap()).unwrap();
            assert!(disk.scene().entities.iter().any(|row| row.id == entity));
            assert!(session.can_undo());
        }
        assert!(matches!(
            save_and_close(Some(&mut ws), 1),
            CloseDecision::Cancel
        ));
    }

    #[test]
    fn untitled_tab_and_failed_save_cancel_close() {
        let (copy, mut ws) = fixture();
        ws.create(Vec2::ZERO, None, None).unwrap();
        let path = ws.session().document().path().unwrap().to_owned();
        let mut updated = std::fs::read(&path).unwrap();
        updated.push(b' ');
        std::fs::write(&path, &updated).unwrap();
        assert!(matches!(
            save_and_close(Some(&mut ws), 0),
            CloseDecision::Cancel
        ));
        assert_eq!(std::fs::read(path).unwrap(), updated);
        assert!(ws.session().is_dirty());
        assert!(
            ws.console
                .entries()
                .back()
                .unwrap()
                .message
                .contains("night-relay.scene.ron")
        );
        drop(ws);
        let editor_state = nara_core::ProjectWorkspaceLayout::new(copy.path()).editor_state();
        std::fs::create_dir_all(editor_state.parent().unwrap()).unwrap();
        std::fs::write(editor_state, "()").unwrap();
        let mut ws = Workspace::open(copy.path(), ProjectTrust::Untrusted, None).unwrap();
        assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
        let untitled = ws.tabs[0].id;
        assert!(ws.switch_tab(untitled));
        ws.create(Vec2::ZERO, None, None).unwrap();
        let detail = draft_close_detail(&ws, 2);
        assert!(
            detail.contains("2 unapplied")
                && detail.contains("1 unsaved")
                && detail.contains("1 untitled")
                && detail.contains("Discard All Changes")
        );
        assert!(matches!(
            save_and_close(Some(&mut ws), 0),
            CloseDecision::Cancel
        ));
        assert!(
            ws.console
                .entries()
                .back()
                .unwrap()
                .message
                .contains("Untitled")
        );
    }

    #[test]
    fn window_close_requires_review_with_clean_documents_and_no_drafts() {
        let (_copy, mut ws) = fixture();
        let entity = ws.create(Vec2::ZERO, None, None).unwrap();
        assert!(ws.save(0).failures.is_empty());
        stage_post_play_review(&mut ws, entity);
        // The Inspector review action can hide the initial modal before the window is closed.
        ws.post_play_review_open = false;
        assert!(ws.prepare_close(0).unwrap().is_clean());
        assert_eq!(check_close(Some(&ws), 0), CloseDecision::Defer);
        assert_eq!(
            decide_close(Some(&mut ws), 0, "cancel"),
            CloseDecision::Cancel
        );
        assert_eq!(ws.live_deltas.len(), 1);
        assert_eq!(
            decide_close(Some(&mut ws), 0, "discard"),
            CloseDecision::Defer
        );
        assert_eq!(
            decide_close(Some(&mut ws), 0, "discard_live"),
            CloseDecision::Allow
        );
        assert!(ws.live_deltas.is_empty());
        assert!(ws.prepare_close(0).unwrap().is_clean());
    }
}

#[cfg(test)]
#[test]
fn close_choices_and_page_controls_fit_their_panes() {
    use crate::blueprints::{editor_text_cache, load_editor_module, with_workbench_stack};
    with_workbench_stack(|| {
        let blueprint = load_editor_module().unwrap();
        let mut text = editor_text_cache(false);
        for (case, width) in [
            ("drafts", 800.0),
            ("dirty", 800.0),
            ("live", 620.0),
            ("paging", 300.0),
        ] {
            let mut store = DataStore::new();
            seed_shared(&mut store, "Test", true, false);
            let (template, keys) = if case == "paging" {
                HierarchyPanel::seed(&mut store);
                set_str(
                    &mut store,
                    "nara.hierarchy.summary",
                    "10000 matched · 10000 scanned",
                );
                set_bool(&mut store, "nara.hierarchy.back", true);
                set_bool(&mut store, "nara.hierarchy.more", true);
                (
                    "HierarchyPane",
                    ["hierarchy-count", "hierarchy-prev", "hierarchy-next"],
                )
            } else {
                seed_scene_store(&mut store);
                set_bool(&mut store, "nara.close.open", true);
                set_bool(&mut store, "nara.close.has_dirty", true);
                set_bool(&mut store, "nara.close.has_drafts", case == "drafts");
                set_bool(&mut store, "nara.close.has_live", case == "live");
                set_str(&mut store, "nara.close.title", "Close Editor");
                set_str(&mut store, "nara.close.detail", "Review unsaved changes.");
                if case == "live" {
                    (
                        "WorkbenchOverlay",
                        ["close-cancel", "close-discard-live", "close-keep-live"],
                    )
                } else {
                    (
                        "WorkbenchOverlay",
                        [
                            "close-cancel",
                            if case == "drafts" {
                                "review-drafts"
                            } else {
                                "save-close"
                            },
                            "close-discard",
                        ],
                    )
                }
            };
            let (mut surface, _mount) =
                mount_pane_surface(&blueprint, template, store, &mut text).unwrap();
            surface
                .layout(
                    UiSurface::ScreenOverlay {
                        width,
                        height: 500.0,
                        scale_factor: 1.0,
                    },
                    &mut text,
                )
                .unwrap();
            if case != "paging" {
                assert!(
                    find_key(
                        &surface,
                        if case == "drafts" {
                            "save-close"
                        } else {
                            "review-drafts"
                        }
                    )
                    .is_err()
                );
            }
            let mut right = 0.0;
            for key in keys {
                let bounds = surface
                    .tree
                    .bounds(find_key(&surface, key).unwrap())
                    .unwrap();
                println!("{case} {key} {bounds:?}");
                assert!(
                    bounds.width > 0.0 && bounds.height > 0.0 && bounds.x >= right - 0.5,
                    "{key} {bounds:?}"
                );
                right = bounds.x + bounds.width;
                assert!(
                    right <= width + 0.5,
                    "{key} extends beyond the pane at {right}"
                );
            }
        }
    })
    .unwrap();
}
