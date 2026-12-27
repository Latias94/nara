use nara_core::vfs::VfsPath;

use super::*;
use anyhow::{Context as _, ensure};
use fret_host::services::{FileDialogOutcome, FileDialogRequest, FileDialogRequestId, FileFilter};

pub(super) struct PendingDialog {
    id: FileDialogRequestId,
    action: FileAction,
    document: Option<nara_editor_core::DocumentStamp>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileAction {
    OpenProject,
    OpenScene,
    SaveAs,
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
        if self.pending_dialog.is_some() {
            return;
        }
        if action != FileAction::DiscardUntitled {
            match self.request_dialog(action) {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => self.log_startup_warning(format!("File dialog failed: {error:#}")),
            }
        }
        self.show_path_entry(action, String::new());
    }

    fn request_dialog(&mut self, action: FileAction) -> anyhow::Result<bool> {
        let mut request = match action {
            FileAction::OpenProject => {
                FileDialogRequest::pick_folder().with_title("Open Project")?
            }
            FileAction::OpenScene => FileDialogRequest::open_file().with_title("Open Scene")?,
            FileAction::SaveAs => FileDialogRequest::save_file()
                .with_title("Save Scene As")?
                .with_default_name("New.scene.ron")?,
            FileAction::DiscardUntitled => return Ok(false),
        };
        if action != FileAction::OpenProject {
            let ws = self.workspace.as_ref().context("No project")?;
            request = request
                .with_default_directory(ws.project.asset_directory())?
                .with_filter(FileFilter::new("Nara Scene (*.scene.ron)", ["ron"])?);
        }
        let service = self.services.file_dialog();
        if !service.is_supported(request.kind()) {
            return Ok(false);
        }
        self.pending_dialog = Some(PendingDialog {
            id: service.open(&request)?,
            action,
            document: self.workspace.as_ref().map(|ws| ws.session().stamp()),
        });
        Ok(true)
    }

    pub(super) fn poll_dialog(&mut self) -> bool {
        for (id, outcome) in self.services.file_dialog().poll_outcomes() {
            if !self.pending_dialog.as_ref().is_some_and(|d| d.id == id) {
                continue;
            }
            let pending = self.pending_dialog.take().unwrap();
            let action = pending.action;
            if self.pending_close.is_some()
                || pending.document != self.workspace.as_ref().map(|ws| ws.session().stamp())
            {
                self.log_startup_warning(
                    "File dialog cancelled because the active document changed".into(),
                );
                return true;
            }
            match outcome {
                FileDialogOutcome::Cancelled => {}
                FileDialogOutcome::Selected(paths) => {
                    let Some(path) = paths.first() else {
                        return true;
                    };
                    if action == FileAction::OpenProject {
                        if !self.open_project_dir(path) && self.workspace.is_none() {
                            self.show_path_entry(
                                action,
                                "Could not open project. Choose a directory containing nara.toml."
                                    .into(),
                            );
                        }
                    } else if let Err(error) = self.edit_scene(action, path) {
                        self.log_startup_warning(format!("Scene operation failed: {error:#}"));
                    }
                }
                FileDialogOutcome::Unavailable => self.show_path_entry(action, String::new()),
                FileDialogOutcome::Error(message) => self.show_path_entry(action, message),
            }
            return true;
        }
        false
    }

    fn show_path_entry(&mut self, action: FileAction, error: String) {
        self.file_dialog = Some(FileDialog { action, error });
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
                FileAction::OpenScene => (
                    "Open Scene",
                    "Enter a .scene.ron path relative to the project's asset folder.",
                    "Open",
                ),
                FileAction::SaveAs => (
                    "Save Scene As",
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
                    let result = self.edit_scene(action, Path::new(path));
                    if let Err(error) = result {
                        self.log_startup_warning(format!("Scene operation failed: {error:#}"));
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

    fn edit_scene(&mut self, action: FileAction, path: &Path) -> anyhow::Result<()> {
        let drafts = self.draft_count();
        let Some(ws) = &mut self.workspace else {
            return Ok(());
        };
        if matches!(action, FileAction::OpenScene | FileAction::SaveAs) {
            ensure!(
                !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)),
                "Path traversal is not allowed"
            );
            let destination = nara_core::vfs::join_native_path(ws.project.asset_directory(), path);
            let name = destination.file_name().context("Missing scene name")?;
            let parent = nara_core::fs::CanonicalPath::resolve_existing(
                destination.parent().context("Missing scene folder")?,
            )?;
            let relative: VfsPath = ws
                .project
                .relative_document_path(&parent.join_portable(name))
                .context("Choose a scene inside this project's assets directory")?;
            ensure!(
                nara_editor_core::AssetKind::of(&relative) == nara_editor_core::AssetKind::Scene,
                "Expected a .scene.ron file"
            );
            if action == FileAction::SaveAs {
                ws.save_scene_as(&relative, drafts)?;
            } else {
                ensure!(ws.open_asset(&relative), "Could not open {relative}");
            }
            self.viewport
                .detect_scene_mode(ws.session().preview_scene());
        } else {
            anyhow::ensure!(
                drafts == 0,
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
        if let Some(current) = self.workspace.as_mut()
            && let Ok(next) = nara_core::fs::CanonicalPath::resolve_existing(dir)
            && nara_core::vfs::same_path(&next, current.project.directory())
        {
            // Fence the final rename before indexing this root again. If opening
            // fails, the current project remains usable with a new gate.
            current.project.renew_publication();
            current.asset_scan_revision = current.asset_scan_revision.wrapping_add(1);
        }
        match Workspace::open_tracked(dir, self.trust_default, wake, self.retirements.clone()) {
            Ok(mut ws) => {
                // Release the previous endpoint before reopening the same project.
                self.services.cancel_pending();
                self.services.menu().retire_surfaces();
                self.native_menu = Default::default();
                self.readiness = None;
                self.context_open = false;
                self.blurred_pane = None;
                self.pending_dialog = None;
                self.viewport.clear_ai_overlay();
                if let Some(old) = self.workspace.take() {
                    ws.replace_previous(old);
                }
                ws.bind_control();
                self.inspector_panel.reset_project();
                self.assets_panel.reset_project();
                self.rename_requested = false;
                self.proposal_review = None;
                self.pending_prefab_apply = None;
                self.viewport
                    .detect_scene_mode(ws.session().preview_scene());
                self.viewport.sync_scene(
                    ws.session().preview_scene(),
                    ws.preview_assets(),
                    ws.preview_revision(),
                    ws.session().selection().entities(),
                );
                self.panels.reset_project();
                self.panels.sync_extensions(&ws.extensions, None);
                self.workspace = Some(ws);
                self.panels.mark_all();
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
