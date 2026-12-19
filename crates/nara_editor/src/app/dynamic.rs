use super::*;
use crate::docking::{DockBindings, LOCKED, PanelInstance, PanelInstanceKey};
use nara_editor_core::EditorPanelDescriptor;

fn panel_parts<'a>(ws: &'a Workspace, panel: &'a EditorPanelDescriptor) -> (&'a str, &'a str) {
    let owner = ws.extensions.owner(&panel.id).expect("installed panel");
    (owner, &panel.id.as_str()[owner.len() + 1..])
}

pub(super) fn sync_extension_panel(
    panel: &PanelInstance,
    store: &mut DataStore,
    ws: Option<&Workspace>,
) {
    set_str(store, "nara.panel.title", &panel.title);
    let owner = panel.key.as_str().split('/').nth(1);
    let commands = ws.filter(|_| !panel.placeholder).map_or_else(
        || list([]),
        |ws| {
            extension_rows(ws, |item| {
                ws.extensions.owner(&item.id) == owner && item.menu_path != "Panels"
            })
        },
    );
    set_value(store, "nara.panel.commands", commands);
}

impl EditorApp {
    // Fret binds registered surfaces when installing the dock. Additional bindings
    // without an open tab are activated on demand with HostCommand::Show.
    pub(crate) fn mount_dynamic(
        &mut self,
        host: &mut fret_host::HostSession,
        dock: &mut dockspace::Dockspace,
        keys: &mut dockspace::ItemKeyMap,
        items: &mut DockBindings,
    ) -> anyhow::Result<()> {
        let mut dynamic = keys
            .iter()
            .filter(|(_, key)| docking::pane_id_for_key(key.as_str()).is_none())
            .map(|(_, key)| PanelInstanceKey::parse(key.as_str()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        if !dynamic
            .iter()
            .any(|key| key.as_str().starts_with("inspector/locked/"))
        {
            dynamic.push(PanelInstanceKey::parse(LOCKED)?);
        }
        if let Some(ws) = &self.workspace {
            for descriptor in ws.extensions.catalog().panels() {
                let (owner, name) = panel_parts(ws, descriptor);
                let prefix = format!("ext/{owner}/{name}/");
                if !dynamic.iter().any(|key| key.as_str().starts_with(&prefix)) {
                    use nara_editor_core::EditorPanelDock::*;
                    let key = PanelInstanceKey::parse(&format!("{prefix}one"))?;
                    let anchor = match descriptor.default_dock {
                        Left => Some(HIERARCHY),
                        Right => Some(INSPECTOR),
                        Bottom => Some(ASSETS),
                        Center => Some(SCENE),
                        Floating => None,
                    };
                    if let Some(anchor) = anchor {
                        let item = keys.ensure_item(key.as_str());
                        let node = dock
                            .item_location(items[&anchor])
                            .ok_or_else(|| anyhow::anyhow!("Missing panel anchor"))?
                            .node;
                        dock.add_item(item, node, dockspace::DropZone::Center, None)?;
                        dock.set_item_visibility(item, false)?;
                    }
                    dynamic.push(key);
                }
            }
        }
        for key in dynamic {
            let unplaced = keys
                .id_of(&dockspace::ExternalKey::from(key.as_str()))
                .is_none();
            let item = keys.ensure_item(key.as_str());
            let handle = self.panels.open(key)?;
            let instance = self.panels.get(handle).expect("new panel");
            let id = instance.surface;
            if unplaced {
                self.panels.surface_mut(id).unwrap().float_on_show = true;
            }
            if host.surface(id).is_none() {
                let ui = self.build_dynamic_surface(id, host.text_cache_mut())?;
                anyhow::ensure!(
                    host.add_tab(id, ui, fret_core::behaviors::KeepLifecycle::Keep),
                    "Duplicate panel surface"
                );
            }
            items.insert(id, item);
        }
        Ok(())
    }

    pub(super) fn build_dynamic_surface(
        &mut self,
        id: SurfaceId,
        text: &mut TextLayoutCache,
    ) -> anyhow::Result<HostedSurface> {
        let instance = self
            .panels
            .surface(id)
            .ok_or_else(|| anyhow::anyhow!("Missing panel"))?;
        let template = self
            .panels
            .factory(&instance.key)
            .map_or("ExtensionPane", |f| f.template);
        let mut store = DataStore::new();
        seed_shared(
            &mut store,
            "",
            self.workspace.is_some(),
            self.trust_default == ProjectTrust::Trusted,
        );
        if instance.inspector.is_some() {
            seed_overview(&mut store);
            InspectorPanel::seed(&mut store);
        } else {
            sync_extension_panel(instance, &mut store, self.workspace.as_ref());
        }
        let (mut ui, mount) = mount_pane_surface(self.blueprint.clone(), template, store, text)?;
        register_shortcut_commands(&mut ui);

        let custom = self
            .panels
            .factory(&instance.key)
            .is_some_and(|f| f.blueprint_asset.is_some());
        let instance = self.panels.surface_mut(id).expect("live surface");
        instance.mount = Some(mount);
        instance.reload_bundle = custom;
        self.refresh_panel_bundle(id, &mut ui, text);
        self.panels.mark(id);
        Ok(ui)
    }

    /// Exercise real native close, destruction and Show, including late registration.
    pub fn install_panel_verification(
        &mut self,
        host: &mut fret_host::HostSession,
    ) -> anyhow::Result<()> {
        use nara_editor_core::{
            EditorExtensionBundle, EditorExtensionId, EditorPanelDock, ExtensionContribution,
        };
        self.register_extensions(
            host,
            ExtensionContribution {
                owner: "verify.loot".into(),
                commands: vec![],
                inspector_fields: vec![],
                bundle: EditorExtensionBundle {
                    panels: vec![EditorPanelDescriptor {
                        id: EditorExtensionId::new("verify.loot.weights")?,
                        title: "Loot Weights".into(),
                        blueprint_asset: None,
                        default_dock: EditorPanelDock::Right,
                    }],
                    ..Default::default()
                },
            },
        )?;
        let plugin = self
            .panels
            .extension_surface("verify.loot", "weights")
            .expect("registered panel");
        let locked = self
            .panels
            .instances()
            .find(|p| p.inspector.is_some())
            .expect("locked inspector")
            .surface;
        let entity = self
            .workspace
            .as_ref()
            .and_then(|ws| ws.session().preview_scene().entities.first())
            .ok_or_else(|| anyhow::anyhow!("Missing verification entity"))?
            .id;
        self.panels
            .surface_mut(locked)
            .unwrap()
            .inspector
            .as_mut()
            .unwrap()
            .lock_to(entity);
        self.verify
            .as_mut()
            .expect("verification driver")
            .set_panel_probe([plugin, locked]);
        Ok(())
    }

    pub(super) fn refresh_panel_bundle(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        text: &mut TextLayoutCache,
    ) {
        let Some(instance) = self.panels.surface(id) else {
            return;
        };
        if !instance.reload_bundle {
            return;
        }
        let desired = self
            .panels
            .factory(&instance.key)
            .and_then(|f| f.blueprint_asset.as_ref());
        let seed = || {
            let mut store = DataStore::new();
            seed_shared(
                &mut store,
                "",
                self.workspace.is_some(),
                self.trust_default == ProjectTrust::Trusted,
            );
            sync_extension_panel(instance, &mut store, self.workspace.as_ref());
            store
        };
        let custom = desired.map(|path| -> anyhow::Result<_> {
            let ws = self
                .workspace
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Missing project"))?;
            let file = ws
                .project
                .asset_source()?
                .open(&nara_core::vfs::VfsPath::new(path)?)?;
            let bytes = nara_core::vfs::read_stream_bounded(file, 16 * 1024 * 1024)?;
            crate::blueprints::mount_panel_bundle(&bytes, seed(), text)
        });
        let (mount, warning) = match custom {
            Some(Ok(mounted)) => (Ok(mounted), None),
            other => (
                mount_pane_surface(self.blueprint.clone(), "ExtensionPane", seed(), text),
                other.and_then(Result::err),
            ),
        };
        let instance = self.panels.surface_mut(id).expect("live panel");
        instance.reload_bundle = false;
        if let Some(error) = warning
            && let Some(ws) = &mut self.workspace
        {
            ws.warn(format!("Could not load {} · {error}", instance.title));
        }
        match mount {
            Ok((mut replacement, mount)) => {
                register_shortcut_commands(&mut replacement);
                *ui = replacement;
                instance.mount = Some(mount);
            }
            Err(error) => {
                if let Some(ws) = &mut self.workspace {
                    ws.warn(format!("Could not load {} · {error}", instance.title));
                }
            }
        }
    }

    pub(super) fn persisted_panels(&self, json: &[u8]) -> anyhow::Result<Vec<u8>> {
        use dockspace::persistence::{SavedNode, SavedTab};
        let mut document = dockspace::DockDocument::from_json(std::str::from_utf8(json)?)?;
        for panel in self.panels.instances() {
            let Some(entity) = panel.inspector.as_ref().and_then(|p| p.locked_entity()) else {
                continue;
            };
            let old = dockspace::ExternalKey::from(panel.key.as_str());
            let new = dockspace::ExternalKey::new(format!("inspector/locked/{entity}"));
            if old == new {
                continue;
            }
            if document.hidden_keys.remove(&old) {
                document.hidden_keys.insert(new.clone());
            }
            for node in &mut document.nodes {
                match node {
                    SavedNode::Pane { item } if *item == old => item.clone_from(&new),
                    SavedNode::Tabs { tabs, .. } => {
                        for tab in tabs {
                            if let SavedTab::Item(item) = tab
                                && *item == old
                            {
                                item.clone_from(&new);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(document.to_json_pretty()?.into_bytes())
    }

    pub(super) fn open_locked_inspector(&mut self, commands: &mut Vec<HostCommand>) -> bool {
        let Some(entity) = self
            .workspace
            .as_ref()
            .and_then(|ws| ws.session().selection().active())
        else {
            return false;
        };
        let existing = self
            .panels
            .instances()
            .find(|p| p.inspector.is_some())
            .map(|p| p.surface);
        let surface = match existing {
            Some(id) => id,
            None => {
                let key = PanelInstanceKey::parse(LOCKED).expect("locked inspector key");
                let Ok(handle) = self.panels.open(key) else {
                    return false;
                };
                self.panels.get(handle).unwrap().surface
            }
        };
        let inspector = self
            .panels
            .surface_mut(surface)
            .unwrap()
            .inspector
            .as_mut()
            .unwrap();
        if inspector.has_drafts() && inspector.locked_entity() != Some(entity) {
            if let Some(ws) = &mut self.workspace {
                ws.warn("Apply the locked Inspector draft first");
            }
            return false;
        }
        inspector.lock_to(entity);
        self.panels.mark(surface);
        commands.push(HostCommand::Show(surface));
        if self
            .panels
            .surface_mut(surface)
            .is_some_and(|p| std::mem::take(&mut p.float_on_show))
        {
            commands.push(HostCommand::FloatPane(surface));
        }
        true
    }

    pub(super) fn execute_extension(&mut self, key: u64, commands: &mut Vec<HostCommand>) -> bool {
        let Some(ws) = &mut self.workspace else {
            return false;
        };
        let Some(item) = extension_command(ws, key) else {
            return false;
        };
        if let Some(panel) = ws.extensions.catalog().panels().find(|p| p.id == item.id) {
            let (owner, name) = panel_parts(ws, panel);
            let Some(surface) = self.panels.extension_surface(owner, name) else {
                return false;
            };
            commands.push(HostCommand::Show(surface));
            if self
                .panels
                .surface_mut(surface)
                .is_some_and(|p| std::mem::take(&mut p.float_on_show))
            {
                commands.push(HostCommand::FloatPane(surface));
            }
            return true;
        }
        let active = ws.active_tab().id;
        let input = nara_editor_core::ExtensionInput {
            asset: ws.selected_asset.clone(),
        };
        let result = ws
            .extensions
            .plan(&item.id, ws.session(), input)
            .and_then(|plan| ws.extensions.commit(&mut ws.documents, active, plan));
        match result {
            Ok(edited) => {
                if edited {
                    ws.request_preview_assets();
                }
                ws.success(&format!("{} completed", item.label));
            }
            Err(error) => ws.warn(format!("{} · {error}", item.label)),
        }
        if ws
            .extensions
            .catalog()
            .validation_commands()
            .any(|v| v.id == item.id)
        {
            self.console_panel.profiler_active = false;
            commands.push(HostCommand::Show(CONSOLE));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack};
    use nara_core::vfs::VfsPath;
    use nara_editor_core::{
        EditorAssetAction, EditorExtensionBundle, EditorExtensionId, EditorValidationCommand,
        ExtensionCommandBinding, ExtensionContribution, ExtensionEditGrant,
    };

    #[test]
    fn locked_and_primary_inspectors_render_independent_targets_and_dispatch_descriptors() {
        with_workbench_stack(|| {
            let (project, initial) = crate::workspace::fixture();
            drop(initial);
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = wgpu::Backends::empty();
            let mut text = editor_text_cache(false);
            let (mut app, surfaces) = EditorApp::build(
                compile_editor_blueprint().unwrap(),
                &mut text,
                wgpu::Instance::new(descriptor),
                Arc::default(),
                Some(project.path()),
                ProjectTrust::Untrusted,
                None,
            )
            .unwrap();
            let mut host = surfaces
                .into_host(|scene| Ok(fret_host::HostSession::new(Default::default(), scene)))
                .unwrap();
            *host.text_cache_mut() = text;
            let (layout, mut keys, bindings) = docking::default_layout().unwrap();
            let mut dock =
                dockspace::Dockspace::from_layout(layout, docking::workspace_policy()).unwrap();
            let names = ["ext/sample.loot/weights/one", "ext/sample.loot/weights/two"];
            for (name, pane) in names.into_iter().zip([ASSETS, INSPECTOR]) {
                let node = dock.item_location(bindings[&pane]).unwrap().node;
                dock.add_item(
                    keys.ensure_item(name),
                    node,
                    dockspace::DropZone::Center,
                    None,
                )
                .unwrap();
            }
            let layout = dock
                .save_document(&keys, None)
                .unwrap()
                .to_json_pretty()
                .unwrap()
                .into_bytes();
            assert!(
                docking::install_workspace(&mut host, Some(&layout), &mut app)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(host.snapshot_workspace().unwrap(), layout);
            let restored = names.map(|name| {
                app.panels
                    .instances()
                    .find(|p| p.key.as_str() == name)
                    .unwrap()
                    .surface
            });
            for surface in restored {
                assert_eq!(app.pane_title(surface), Some("Extension Disabled"));
                assert!(find_key(host.surface(surface).unwrap(), "close-extension").is_ok());
            }
            let ws = app.workspace.as_mut().unwrap();
            let rows = &ws.session().preview_scene().entities;
            let (a, b) = (rows[0].clone(), rows[1].clone());
            ws.select([a.id]);
            let mut commands = Vec::new();
            assert!(app.execute_command(CMD_LOCK_INSPECTOR, &mut commands));
            let locked = app
                .panels
                .instances()
                .find(|p| p.inspector.is_some())
                .unwrap()
                .surface;
            assert!(matches!(commands.first(),Some(HostCommand::Show(id)) if *id==locked));
            let mut text = editor_text_cache(false);
            for target in [&a, &b] {
                app.workspace.as_mut().unwrap().select([target.id]);
                for (id, expected) in [(INSPECTOR, target), (locked, &a)] {
                    let panel = if id == INSPECTOR {
                        &mut app.inspector_panel
                    } else {
                        app.panels
                            .surface_mut(id)
                            .unwrap()
                            .inspector
                            .as_deref_mut()
                            .unwrap()
                    };
                    let ui = host.surface_mut(id).unwrap();
                    panel.sync(&mut ui.store, app.workspace.as_ref().unwrap(), false, false);
                    let input = SurfaceFrameInput::new(
                        ui.root,
                        fret_core::layout::ViewportMetrics::new([380., 900.]),
                        1.,
                        0.,
                    );
                    ui.step_with_app(id, input, &mut text, &mut app).unwrap();
                    assert!(find_key(ui, "inspector-entity-name").is_ok());
                    assert_eq!(
                        get_str(&ui.store, "nara.inspector.title"),
                        Some(expected.name.as_str())
                    );
                }
            }
            let store = &mut host.surface_mut(locked).unwrap().store;
            let name = store.path("nara.inspector.entity_name");
            assert!(
                app.panels
                    .surface_mut(locked)
                    .unwrap()
                    .inspector
                    .as_mut()
                    .unwrap()
                    .edit_draft(store, name, Some("Locked draft"))
            );
            assert_eq!(app.draft_count(), 1);
            assert!(!app.execute_command(CMD_SAVE_AS, &mut commands));
            assert!(!app.execute_command(CMD_DISCARD_UNTITLED, &mut commands));
            assert!(app.execute_command(CMD_SAVE_ALL, &mut commands));
            assert_eq!(app.draft_count(), 1);
            app.panels
                .surface_mut(locked)
                .unwrap()
                .inspector
                .as_mut()
                .unwrap()
                .cancel_drafts(store, true);
            assert_eq!(app.draft_count(), 0);
            let id =
                |suffix: &str| EditorExtensionId::new(format!("sample.loot.{suffix}")).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let lease = app
                .register_extensions(
                    &mut host,
                    ExtensionContribution {
                        inspector_fields: vec![],
                        owner: "sample.loot".into(),
                        bundle: EditorExtensionBundle {
                            panels: vec![EditorPanelDescriptor {
                                id: id("weights"),
                                title: "Weights".into(),
                                blueprint_asset: None,
                                default_dock: nara_editor_core::EditorPanelDock::Right,
                            }],
                            validation_commands: vec![EditorValidationCommand {
                                id: id("check"),
                                command_id: id("run"),
                                label: "Check loot".into(),
                                description: "Check weights".into(),
                            }],
                            asset_actions: vec![EditorAssetAction {
                                id: id("inspect"),
                                command_id: id("run"),
                                label: "Inspect loot".into(),
                                extensions: vec![".scene.ron".into()],
                            }],
                            ..Default::default()
                        },
                        commands: vec![ExtensionCommandBinding {
                            id: id("run"),
                            available: None,
                            grant: ExtensionEditGrant::ReadOnly,
                            handler: Arc::new(move |_, input| {
                                tx.send(input.asset.clone()).unwrap();
                                Ok(vec![])
                            }),
                        }],
                    },
                )
                .unwrap();
            for surface in restored {
                assert_eq!(app.pane_title(surface), Some("Weights"));
            }
            assert_eq!(host.snapshot_workspace().unwrap(), layout);
            let panel = menu::extensions(app.workspace.as_ref())
                .into_iter()
                .find(|item| item.id == id("weights"))
                .unwrap();
            assert!(app.execute_command(menu::extension_key(&panel), &mut commands));
            assert!(matches!(commands.last(),Some(HostCommand::Show(id)) if restored.contains(id)));
            let asset = VfsPath::new("loot.SCENE.ron").unwrap();
            app.workspace.as_mut().unwrap().selected_asset = Some(asset.clone());
            for suffix in ["check", "inspect"] {
                let item = menu::extensions(app.workspace.as_ref())
                    .into_iter()
                    .find(|item| item.id == id(suffix))
                    .unwrap();
                assert!(app.execute_command(menu::extension_key(&item), &mut commands));
                assert_eq!(rx.try_recv().unwrap(), Some(asset.clone()));
            }
            assert!(
                commands
                    .iter()
                    .any(|command| matches!(command, HostCommand::Show(CONSOLE)))
            );
            assert!(app.remove_extensions(&lease).unwrap());
            for surface in restored {
                assert_eq!(app.pane_title(surface), Some("Extension Disabled"));
            }
            assert_eq!(host.snapshot_workspace().unwrap(), layout);
            use nara_editor_core::EditorPanelDock::*;
            let placements = [
                ("left", Left, HIERARCHY),
                ("right", Right, INSPECTOR),
                ("bottom", Bottom, ASSETS),
                ("center", Center, SCENE),
            ];
            app.register_extensions(
                &mut host,
                ExtensionContribution {
                    owner: "late".into(),
                    commands: vec![],
                    inspector_fields: vec![],
                    bundle: EditorExtensionBundle {
                        panels: placements
                            .iter()
                            .map(|(name, dock, _)| EditorPanelDescriptor {
                                id: EditorExtensionId::new(format!("late.{name}")).unwrap(),
                                title: name.to_string(),
                                blueprint_asset: None,
                                default_dock: *dock,
                            })
                            .collect(),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
            for (name, _, anchor) in placements {
                let id = app.panels.extension_surface("late", name).unwrap();
                host.prepare_show(&mut app, id).unwrap();
                assert!(host.surface(id).is_some());
                assert_eq!(
                    host.dock_tabs_node(id).unwrap(),
                    host.dock_tabs_node(anchor).unwrap()
                );
            }
            host.prepare_show(&mut app, SCENE).unwrap();
            host.prepare_show(&mut app, HIERARCHY).unwrap();
            let coordinates = fret_host::session::SurfaceCoordinates::new([1440, 900], 1., 1.);
            app.panels.take_dirty(HIERARCHY);
            for _ in 0..3 {
                host.step_dock_frame(&mut app, coordinates).unwrap();
            }
            host.reset_pane_wake_stats(HIERARCHY).unwrap();
            host.step_dock_frame(&mut app, coordinates).unwrap();
            assert_eq!(host.pane_wake_stats(HIERARCHY).unwrap().skipped_frames(), 1);
        })
        .unwrap();
    }
}
