use super::*;
use nara_editor::docking::{CONSOLE, HEADER};

pub(super) struct Workbench {
    pub(super) app: EditorApp,
    pub(super) console: HostedSurface,
    pub(super) header: HostedSurface,
    pub(super) assets: HostedSurface,
    pub(super) scene: HostedSurface,
    pub(super) overlay: HostedSurface,
    pub(super) status: HostedSurface,
    pub(super) inspector: HostedSurface,
    pub(super) inspector_width: f32,
    pub(super) hierarchy: HostedSurface,
    pub(super) text: TextLayoutCache,
}

impl Workbench {
    pub(super) fn new(project: &Path) -> Self {
        Self::build(Some(project))
    }

    pub(super) fn build(project: Option<&Path>) -> Self {
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (app, surfaces) = EditorApp::build(
            load_editor_module().unwrap(),
            &mut text,
            wgpu::Instance::new(descriptor),
            Arc::default(),
            project,
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        let mut workbench = Self {
            app,
            console: surfaces.console,
            header: surfaces.header,
            assets: surfaces.assets,
            scene: surfaces.scene,
            overlay: surfaces.overlay,
            status: surfaces.status_bar,
            inspector: surfaces.inspector,
            inspector_width: 440.,
            hierarchy: surfaces.hierarchy,
            text,
        };
        workbench.frame();
        workbench
    }

    pub(super) fn workspace(&mut self) -> &mut Workspace {
        self.app.workspace_mut().unwrap()
    }

    pub(super) fn frame(&mut self) {
        self.app.sync_workbench(
            &mut self.status.store,
            &mut self.scene.store,
            &mut self.overlay.store,
        );
        let input = SurfaceFrameInput::new(
            self.overlay.root,
            ViewportMetrics::new([800., 600.]),
            1.,
            0.,
        );
        self.overlay
            .step_with_app(OVERLAY, input, &mut self.text, &mut self.app)
            .unwrap();
        let input = self.frame_input();
        self.scene
            .step_with_app(SCENE, input, &mut self.text, &mut self.app)
            .unwrap();
    }

    pub(super) fn frame_input(&self) -> SurfaceFrameInput {
        SurfaceFrameInput::new(
            self.scene.root,
            ViewportMetrics::new([800.0, 600.0]),
            1.0,
            0.0,
        )
    }

    pub(super) fn dispatch(&mut self, event: InputEvent) -> InputResponse {
        if self.app.overlay_active() {
            let input = SurfaceFrameInput::new(
                self.overlay.root,
                ViewportMetrics::new([800., 600.]),
                1.,
                0.,
            );
            return dispatch_pane(
                &mut self.app,
                &mut self.overlay,
                &mut self.text,
                OVERLAY,
                input,
                event,
            );
        }
        let input = self.frame_input();
        dispatch_pane(
            &mut self.app,
            &mut self.scene,
            &mut self.text,
            SCENE,
            input,
            event,
        )
    }

    pub(super) fn click(&mut self, key: &str) {
        let surface = if find_key(&self.overlay, key).is_ok() {
            &self.overlay
        } else {
            &self.scene
        };
        let node = find_key(surface, key).unwrap();
        let bounds = surface.tree.bounds(node).unwrap();
        let point = [
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ];
        self.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        self.dispatch(InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        self.frame();
    }

    pub(super) fn save_shortcut(&mut self) {
        let stroke = KeyStroke::logical(
            KeyCode::Character("s".into()),
            self.scene.tree.shortcut_platform().primary_modifiers(),
        );
        let response = self.dispatch(InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        });
        assert!(response.consumed, "Save shortcut was not routed");
        self.dispatch(InputEvent::KeyUp { stroke });
        self.frame();
    }
}

pub(super) fn dispatch_pane(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    input: SurfaceFrameInput,
    event: InputEvent,
) -> InputResponse {
    dispatch_with_commands(app, surface, text, id, input, event).0
}

pub(super) fn dispatch_with_commands(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    input: SurfaceFrameInput,
    event: InputEvent,
) -> (InputResponse, Vec<HostCommand>) {
    surface
        .prepare_input_layout(id, &event, input, text, app)
        .unwrap();
    if app.intercept_input(id, surface, &event) {
        let mut response = InputResponse::default();
        response.consumed = true;
        return (response, Vec::new());
    }
    let mut response = surface.controls.dispatch_for_pointer(
        &mut surface.tree,
        &mut surface.store,
        surface.root,
        event.clone(),
        Default::default(),
        (None, None),
    );
    let commands = surface.settle_input_with_app(
        app,
        &mut ClipboardService::default(),
        (HostWindowId::PRIMARY, id),
        Some(&event),
        &mut response,
        text,
    );
    (response, commands)
}

impl Workbench {
    pub(super) fn inspect(&mut self, name: &str) -> EntityUuid {
        let ws = self.workspace();
        let id = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.name == name)
            .unwrap()
            .id;
        ws.select([id]);
        self.inspector_frame();
        id
    }

    pub(super) fn inspector_input(&self) -> SurfaceFrameInput {
        SurfaceFrameInput::new(
            self.inspector.root,
            ViewportMetrics::new([self.inspector_width, 960.]),
            1.,
            0.,
        )
    }

    pub(super) fn inspector_frame(&mut self) {
        let input = self.inspector_input();
        self.app.sync_inspector(&mut self.inspector.store);
        self.inspector
            .step_with_app(INSPECTOR, input, &mut self.text, &mut self.app)
            .unwrap();
    }

    pub(super) fn send(&mut self, event: InputEvent) {
        let input = self.inspector_input();
        dispatch_pane(
            &mut self.app,
            &mut self.inspector,
            &mut self.text,
            INSPECTOR,
            input,
            event,
        );
    }

    pub(super) fn press(&mut self, key: KeyCode, modifiers: Modifiers) {
        let stroke = KeyStroke::logical(key, modifiers);
        self.send(InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        });
        self.send(InputEvent::KeyUp { stroke });
        self.inspector_frame();
    }

    pub(super) fn point(&self, node: NodeId) -> [f32; 2] {
        let b = self.inspector.tree.visual_bounds(node).unwrap();
        assert!(b.width > 0. && b.height > 0., "{b:?}");
        [b.x + b.width * 0.5, b.y + b.height * 0.5]
    }

    pub(super) fn tap(&mut self, key: &str) {
        let point = self.point(find_key(&self.inspector, key).unwrap());
        self.tap_at(point);
    }

    pub(super) fn tap_at(&mut self, point: [f32; 2]) {
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        self.send(InputEvent::PointerDown { id, point, button });
        self.send(InputEvent::PointerUp { id, point, button });
        self.inspector_frame();
    }

    pub(super) fn replace_text(&mut self, key: &str, text: &str) {
        self.tap(key);
        self.press(
            KeyCode::Character("a".into()),
            self.inspector.tree.shortcut_platform().primary_modifiers(),
        );
        self.send(InputEvent::TextCommit(text.into()));
        self.inspector_frame();
    }

    pub(super) fn control(&self, field: &str, column: &str) -> NodeId {
        let ui = &self.inspector;
        let mut stack = vec![ui.root];
        while let Some(node) = stack.pop() {
            stack.extend_from_slice(ui.tree.children(node));
            if let Some(control) = ui
                .controls
                .control(node)
                .and_then(|id| ui.controls.state(id))
                && let Some(path) = control.port().read_path()
                && let Some((list, row, port)) = ui.store.row_field_binding(path)
                && port == column
                && ui.store.get(list).unwrap().as_list().unwrap()[row]
                    .as_object()
                    .unwrap()["id"]
                    .as_str()
                    == Some(field)
            {
                assert_eq!(ui.store.resolve_path(path), None);
                return node;
            }
        }
        panic!("missing mounted {field}.{column}");
    }

    pub(super) fn scrub(&mut self, node: NodeId, dx: f32, sibling: Option<NodeId>) {
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        let mut point = self.point(node);
        self.send(InputEvent::PointerDown { id, point, button });
        point[0] += dx;
        self.send(InputEvent::PointerMove {
            id,
            point,
            delta: [dx, 0.],
        });
        let state = |ui: &HostedSurface, n| {
            ui.controls
                .state(ui.controls.control(n).unwrap())
                .unwrap()
                .edit_key()
        };
        let key = state(&self.inspector, node).expect("scrub started");
        if let Some(other) = sibling {
            let mut next = self.point(other);
            // Maintain a horizontal delta while sweeping vertically across stacked axes.
            next[0] += dx;
            next[1] += 2.;
            self.send(InputEvent::PointerMove {
                id,
                point: next,
                delta: [next[0] - point[0], next[1] - point[1]],
            });
            point = next;
            assert_eq!(
                state(&self.inspector, other).expect("swept axis").tx(),
                key.tx()
            );
        }
        self.send(InputEvent::PointerUp { id, point, button });
        for n in [Some(node), sibling].into_iter().flatten() {
            let ui = &self.inspector;
            let control = ui.controls.state(ui.controls.control(n).unwrap()).unwrap();
            assert_eq!(control.edit_key(), None);
            assert!(control.issue().is_none(), "{:?}", control.issue());
        }
        self.inspector_frame();
    }

    pub(super) fn document(&self) -> &nara_scene::authoring::SceneDocument {
        self.app.workspace().unwrap().session().document().scene()
    }
}

pub(super) fn nodes(ui: &HostedSurface, key: &str) -> Vec<NodeId> {
    let mut stack = vec![ui.root];
    let mut matches = Vec::new();
    while let Some(node) = stack.pop() {
        stack.extend_from_slice(ui.tree.children(node));
        if ui.tree.key(node) == Some(key) {
            matches.push(node);
        }
    }
    matches
}

pub(super) fn rotation(scene: &nara_scene::authoring::SceneDocument, entity: EntityUuid) -> f32 {
    scene
        .entities
        .iter()
        .find(|row| row.id == entity)
        .unwrap()
        .typed::<Transform>()
        .unwrap()
        .unwrap()
        .z_angle()
}

impl Workbench {
    pub(super) fn has_row(&self, name: &str) -> bool {
        let store = &self.inspector.store;
        store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .any(|r| r.as_object().unwrap()["id"].as_str() == Some(name))
    }
}

impl Workbench {
    pub(super) fn command(&mut self, id: u64) {
        assert!(self.app.execute_command(id, &mut Vec::new()));
        self.frame();
    }
}

pub(super) fn center(ui: &HostedSurface, node: NodeId) -> [f32; 2] {
    let b = ui.tree.visual_bounds(node).unwrap();
    assert!(b.width > 0. && b.height > 0., "{b:?}");
    [b.x + b.width / 2., b.y + b.height / 2.]
}

pub(super) fn labeled(ui: &HostedSurface, label: &str) -> NodeId {
    let mut stack = vec![ui.root];
    while let Some(node) = stack.pop() {
        if ui
            .tree
            .authored_semantics(node)
            .and_then(|s| s.label.as_deref())
            == Some(label)
        {
            return node;
        }
        stack.extend_from_slice(ui.tree.children(node));
    }
    panic!("Missing {label}")
}

pub(super) fn press(point: [f32; 2]) -> InputEvent {
    InputEvent::PointerDown {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    }
}
pub(super) fn release(point: [f32; 2]) -> InputEvent {
    InputEvent::PointerUp {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    }
}

pub(super) fn click_pane(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    key: &str,
    button: PointerButton,
) {
    let size = if id == HEADER {
        [1440., 38.]
    } else if id == CONSOLE {
        [1000., 220.]
    } else {
        [376., 868.]
    };
    let input = SurfaceFrameInput::new(surface.root, ViewportMetrics::new(size), 1., 0.);
    surface.step_with_app(id, input, text, app).unwrap();
    let node = find_key(surface, key).unwrap();
    let b = surface.tree.bounds(node).unwrap();
    let point = [b.x + b.width * 0.5, b.y + b.height * 0.5];
    for event in [
        InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button,
        },
        InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button,
        },
    ] {
        dispatch_pane(app, surface, text, id, input, event);
    }
    surface.step_with_app(id, input, text, app).unwrap();
}

pub(super) fn setup_edits(ui: &mut Workbench) -> EntityUuid {
    let id = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
    ui.workspace().select([]);
    ui.workspace().selected_asset = Some(VfsPath::new("courier.flipbook.ron").unwrap());
    ui.inspector_frame();
    ui.tap("flipbook-mode");
    assert!(ui.app.inspector().animation_pending());
    assert!(ui.document().entities.iter().any(|row| row.id == id));
    id
}
