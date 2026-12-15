use super::*;
impl EditorApp {
    pub(super) fn request_close(&mut self, plan: &ClosePlan, reason: CloseReason) -> CloseDecision {
        // Automated verification exits cleanly without interactive confirmation prompts.
        if self.verify.is_some() {
            return CloseDecision::Allow;
        }
        // Keep core editor panes open during ordinary tab close clicks.
        if reason != CloseReason::SessionExit {
            if let Some(ws) = &mut self.workspace {
                ws.warn("Editor panes stay open. Drag a floating pane back or use Dock.");
            }
            return CloseDecision::Cancel;
        }
        let dirty = self.workspace.as_ref().is_some_and(|ws| {
            !ws.prepare_close(self.inspector_panel.draft_count())
                .is_ok_and(|requirements| requirements.is_clean())
        });
        if dirty || self.inspector_panel.has_drafts() {
            if self.pending_close.is_some() {
                return CloseDecision::Defer;
            }
            self.pending_close = Some(plan.clone());
            self.dirty_panes |= PANE_BIT_SCENE;
            if let Some(proxy) = &self.proxy {
                let _ = proxy.send_event(HostEvent::Commands(vec![
                    HostCommand::Show(SCENE),
                    HostCommand::Redraw(SCENE),
                ]));
            }
            return CloseDecision::Defer;
        }
        CloseDecision::Allow
    }
}

impl EditorApp {
    pub(super) fn resolve_close(
        &mut self,
        choice: &str,
        plan: ClosePlan,
        commands: &mut Vec<HostCommand>,
    ) {
        let decision = match choice {
            "save" => save_and_close(self.workspace.as_mut(), self.inspector_panel.draft_count()),
            "discard" => CloseDecision::Allow,
            "review_drafts" => {
                if let Some(ws) = &mut self.workspace {
                    self.inspector_panel.review_drafts(ws);
                }
                commands.push(HostCommand::Show(INSPECTOR));
                CloseDecision::Cancel
            }
            _ => CloseDecision::Cancel,
        };
        if let Some(proxy) = &self.proxy {
            let _ = proxy.send_event(HostEvent::ResolveClose { plan, decision });
        }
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
    use crate::workspace::fixture;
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
        std::fs::write(copy.path().join(".nara.ron"), "()").unwrap();
        let mut ws = Workspace::open(copy.path(), ProjectTrust::Untrusted, None).unwrap();
        assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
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
}

#[cfg(test)]
#[test]
fn close_choices_and_page_controls_fit_their_panes() {
    use crate::blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack};
    with_workbench_stack(|| {
        let blueprint = compile_editor_blueprint().unwrap();
        let mut text = editor_text_cache(false);
        for (case, width) in [("drafts", 800.0), ("dirty", 800.0), ("paging", 300.0)] {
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
                set_str(&mut store, "nara.close.title", "Close Editor");
                set_str(&mut store, "nara.close.detail", "Review unsaved changes.");
                (
                    "ScenePane",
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
            };
            let (mut surface, _mount) =
                mount_pane_surface(blueprint.clone(), template, store, &mut text).unwrap();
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
