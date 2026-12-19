//! Host services are installed only by the native entry point. A bare app
//! retains the in-shell path form for embedders without desktop services.
use super::*;
use fret_core::{
    ActionId, CommandDescriptor, CommandRegistry, MenuEntryKind, MenuPlacement, MenuRegistry,
    MenuSurfaceKind, SeatId,
};
use fret_host::services::*;

pub fn platform_services(automated: bool) -> PlatformServices {
    let mut services = PlatformServices::default();
    if automated {
        services
            .file_dialog()
            .set_provider(QueuedFileDialogProvider::default());
    } else {
        services
            .file_dialog()
            .set_provider(super::desktop::DesktopDialogs::default());
    }
    services
}

#[derive(Default)]
pub(super) struct EditorMenu {
    routes: Vec<(ActionId, u64)>,
    state: Option<(MenuState, bool, fret_core::ShortcutPlatform)>,
    document: Option<nara_core::DocumentId>,
}

impl EditorApp {
    pub(super) fn poll_platform(&mut self, ui: &mut HostedSurface) -> bool {
        let mut changed = self.poll_dialog();
        let ws = self.workspace.as_ref();
        let document = ws.map(|ws| ws.active_tab().id);
        let bridge = self.services.menu();
        if self.native_menu.document != document {
            bridge.retire_surfaces();
            self.native_menu.document = document;
            self.native_menu.state = None;
        }
        let Some(context) = ui
            .tree
            .capture_command_context(ui.root, SeatId::PRIMARY, None)
        else {
            return changed;
        };
        let spatial = self.viewport.mode == crate::viewport::ViewportMode::ThreeD;
        let modal = self.pending_dialog.is_some()
            || self.pending_close.is_some()
            || self.file_dialog.is_some()
            || self.proposal_review.is_some();
        let state = (
            MenuState::read(
                ws,
                MenuInspector::new(&self.inspector_panel, &self.panels),
                self.viewport.can_cycle_shading_3d(),
                spatial,
            ),
            modal,
            ui.tree.shortcut_platform(),
        );
        // The provider can deliver activations even when nothing needs reprojecting.
        let activations = bridge.poll_activations();
        if activations.is_empty()
            && self.open_menu.is_none()
            && self.native_menu.state.as_ref() == Some(&state)
        {
            return changed;
        }
        self.native_menu.state = Some(state);
        let mut registry = MenuRegistry::new();
        let mut commands = CommandRegistry::default();
        let root = "nara.menu";
        registry.register_surface(root, MenuSurfaceKind::MenuBar);
        for (index, group) in GROUPS.into_iter().enumerate() {
            registry.register_surface(group, MenuSurfaceKind::Submenu);
            registry.place(MenuPlacement::new(
                root,
                "",
                index as i32,
                MenuEntryKind::Submenu {
                    id: group.into(),
                    label: group.into(),
                    icon: None,
                },
            ));
        }
        self.native_menu.routes.clear();
        for a in ACTIONS.iter().filter(|a| a.visible(spatial)) {
            let id = ui
                .store
                .action_interner_mut()
                .intern(&format!("nara.command.{}", a.id));
            self.native_menu.routes.push((id, a.id));
            let enabled = !modal
                && !a.disabled(
                    ws,
                    MenuInspector::new(&self.inspector_panel, &self.panels),
                    self.viewport.can_cycle_shading_3d(),
                    spatial,
                );
            let mut descriptor = CommandDescriptor::new(
                id,
                a.live_label(
                    ws,
                    MenuInspector::new(&self.inspector_panel, &self.panels),
                    spatial,
                ),
            )
            .with_enablement(move |_, _, _| enabled);
            if let Some(key) = a.shortcut() {
                descriptor = descriptor.with_shortcut_hint(key);
            }
            commands.register(descriptor);
            registry.place(MenuPlacement::new(
                a.group,
                "",
                0,
                MenuEntryKind::Command(id),
            ));
        }
        let mut host_commands = Vec::new();
        for activation in activations {
            if let Some(&(_, key)) = self
                .native_menu
                .routes
                .iter()
                .find(|(action, _)| *action == activation)
            {
                changed |= self.execute_command(key, &mut host_commands);
            }
        }
        if !host_commands.is_empty()
            && let Some(proxy) = &self.proxy
        {
            let _ = proxy.send_event(HostEvent::Commands(host_commands));
        }
        let project = |registry: &MenuRegistry, surface: &str| {
            registry.project(
                &commands,
                &ui.tree,
                &context,
                surface,
                None,
                ui.tree.shortcut_platform(),
            )
        };
        let bridge = self.services.menu();
        bridge.sync_menu_bar(&project(&registry, root));
        // The header owns the four triggers. Ask the platform to present the
        // corresponding submenu, retaining the Fret overlay on unsupported hosts.
        if let Some(group) = self
            .open_menu
            .and_then(|key| GROUPS.get(key.checked_sub(1)? as usize))
        {
            registry.register_surface(*group, MenuSurfaceKind::ContextMenu);
            if bridge
                .show_context_menu([0., 0.], &project(&registry, group))
                .is_some()
            {
                self.open_menu = None;
                changed = true;
            }
        }
        changed
    }
}
