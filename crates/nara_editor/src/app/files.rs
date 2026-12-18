use nara_core::vfs::VfsPath;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileAction {
    OpenProject,
    SaveUntitled,
    DiscardUntitled,
}

pub(super) struct FileDialog {
    action: FileAction,
    error: String,
}

pub(super) fn seed_file_dialog(store: &mut DataStore) {
    set_bool(store, "nara.file.open", false);
    set_bool(store, "nara.file.has_path", false);
    set_str(store, "nara.file.title", "");
    set_str(store, "nara.file.detail", "");
    set_str(store, "nara.file.error", "");
    set_str(store, "nara.file.path", "");
    set_str(store, "nara.file.confirm", "");
}

impl EditorApp {
    pub(super) fn show_file_dialog(&mut self, action: FileAction) {
        self.file_dialog = Some(FileDialog {
            action,
            error: String::new(),
        });
    }

    pub(super) fn sync_file_dialog(&self, store: &mut DataStore) {
        set_bool(store, "nara.file.open", self.file_dialog.is_some());
        if let Some(dialog) = &self.file_dialog {
            let (title, detail, confirm) = match dialog.action {
                FileAction::OpenProject => (
                    "Open Project",
                    "Enter a directory containing nara.toml.",
                    "Open",
                ),
                FileAction::SaveUntitled => (
                    "Save Untitled As",
                    "Enter a .scene.ron path relative to the project's asset folder.",
                    "Save",
                ),
                FileAction::DiscardUntitled => (
                    "Discard Untitled?",
                    "Close the Untitled tab and discard its contents.",
                    "Discard",
                ),
            };
            set_str(store, "nara.file.title", title);
            set_str(store, "nara.file.detail", detail);
            set_str(store, "nara.file.error", &dialog.error);
            set_str(store, "nara.file.confirm", confirm);
            set_bool(
                store,
                "nara.file.has_path",
                dialog.action != FileAction::DiscardUntitled,
            );
        }
    }

    pub(super) fn resolve_file_dialog(&mut self, choice: &str, store: &mut DataStore) -> bool {
        let Some(dialog) = &self.file_dialog else {
            return false;
        };
        let path = get_str(store, "nara.file.path").unwrap_or("").trim();
        if choice == "confirm" {
            match dialog.action {
                FileAction::OpenProject => {
                    if !self.open_project_dir(Path::new(path)) {
                        return true;
                    }
                }
                action => {
                    let result = self.edit_untitled(action, path);
                    if let Err(error) = result {
                        if let Some(dialog) = &mut self.file_dialog {
                            dialog.error = format!("{error:#}");
                        }
                        return true;
                    }
                }
            }
        }
        self.file_dialog = None;
        set_str(store, "nara.file.path", "");
        true
    }

    fn edit_untitled(&mut self, action: FileAction, path: &str) -> anyhow::Result<()> {
        let Some(ws) = &mut self.workspace else {
            return Ok(());
        };
        if action == FileAction::SaveUntitled {
            let path = VfsPath::new(path)?;
            ws.save_untitled_as(&path, self.inspector_panel.draft_count())?;
        } else {
            anyhow::ensure!(
                !self.inspector_panel.has_drafts(),
                "Review or discard Inspector drafts before closing Untitled."
            );
            ws.discard_untitled()?;
            self.viewport
                .detect_scene_mode(ws.session().preview_scene());
        }
        Ok(())
    }

    pub(super) fn replace_project(&mut self, dir: &Path) -> bool {
        let wake = self.make_wake();
        match Workspace::open(dir, self.trust_default, wake) {
            Ok(mut ws) => {
                // Release the previous endpoint before reopening the same project.
                drop(self.workspace.take());
                ws.bind_control();
                self.inspector_panel.reset_project();
                self.assets_panel = AssetsPanel::default();
                self.rename_requested = false;
                self.proposal_review = None;
                self.viewport
                    .detect_scene_mode(ws.session().preview_scene());
                self.viewport.sync_scene(
                    ws.session().preview_scene(),
                    ws.preview_assets(),
                    ws.preview_revision(),
                    ws.session().selection().entities(),
                );
                self.workspace = Some(ws);
                self.dirty_panes = PANE_BITS_ALL;
                true
            }
            Err(error) => {
                let message = format!("Could not open project '{}': {error:#}", dir.display());
                if let Some(dialog) = &mut self.file_dialog {
                    dialog.error = message;
                } else if let Some(ws) = &mut self.workspace {
                    ws.warn(message);
                } else {
                    eprintln!("{message}");
                }
                false
            }
        }
    }
}
