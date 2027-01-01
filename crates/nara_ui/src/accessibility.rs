//! Main-thread bridge for prepared screen overlays. Each overlay owns a child tree.
use crate::{Ui, UiId, UiSurfaceMode};
use fret_a11y::{
    Accessibility, GraftTarget,
    accesskit::{
        Action, ActionData, ActionRequest, Affine, Node, NodeId, Role, TreeId, TreeInfo,
        TreeUpdate, Uuid,
    },
};
use nara_app::{App, CoreStage, PluginError};
use nara_ecs::{IntoScheduleConfigs, NonSend, NonSendMut, Res, ResMut, Resource};
use nara_render_core::RenderTarget;
use nara_window::{
    PrimaryWindowId, WindowAccessibilityAction as Request, WindowAccessibilityState, WindowId,
    WindowSet,
};
use std::collections::BTreeMap;

/// Incremental AccessKit batches for this frame. Hosts consume these in order during flush.
#[derive(Default, Resource)]
pub struct UiAccessibilityUpdates {
    pub updates: Vec<(WindowId, TreeUpdate)>,
    /// Number of prepared documents projected this frame, including unchanged trees.
    pub projected_documents: usize,
}

#[derive(Default)]
struct Projections(BTreeMap<WindowId, WindowProjection>);
#[derive(Default)]
struct WindowProjection {
    generation: u64,
    documents: BTreeMap<UiId, DocumentProjection>,
    children: Vec<(UiId, f64)>,
    focus: Option<NodeId>,
}
struct DocumentProjection {
    tree: Accessibility,
    window_active: bool,
    focused_node: bool,
}
impl Default for DocumentProjection {
    fn default() -> Self {
        let mut tree = Accessibility::default();
        tree.set_active(true);
        Self {
            tree,
            window_active: false,
            focused_node: false,
        }
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.world_mut()?.insert_non_send(Projections::default());
    app.init_resource::<WindowAccessibilityState>()?
        .init_resource::<UiAccessibilityUpdates>()?
        .add_systems(
            CoreStage::First,
            dispatch.in_set(nara_input::InputSet::RouteUi),
        )?
        .add_systems(
            CoreStage::Last,
            project.before(WindowSet::FlushAccessibility),
        )?;
    Ok(())
}

fn window_for(mode: UiSurfaceMode, primary: WindowId) -> Option<WindowId> {
    match mode {
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        } => Some(primary),
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::Window(id),
        } => Some(id),
        _ => None,
    }
}
fn tree_id(ui: UiId) -> TreeId {
    TreeId(Uuid::from_u128(u128::from(ui.0)))
}
const ROOT: NodeId = NodeId(0);

fn project(
    ui: NonSend<Ui>,
    primary: Option<Res<PrimaryWindowId>>,
    state: Res<WindowAccessibilityState>,
    mut projections: NonSendMut<Projections>,
    mut output: ResMut<UiAccessibilityUpdates>,
) {
    output.updates.clear();
    output.projected_documents = 0;
    projections
        .0
        .retain(|&window, p| state.generation(window) == Some(p.generation));
    if state.active_windows().len() == 0 {
        return;
    }
    let primary = primary.as_deref().copied().unwrap_or_default().0;
    let mut surfaces = ui.surfaces.borrow_mut();
    for (window, generation) in state.active_windows() {
        let projection = projections.0.entry(window).or_default();
        projection.generation = generation;
        let mut children = Vec::new();
        for (&id, surface) in surfaces.iter() {
            if !surface.is_internal_world_hud()
                && surface.world.visible
                && window_for(surface.mode, primary) == Some(window)
                && let Some(scale) = surface.document.accessibility_scale()
            {
                children.push((id, scale));
            }
        }
        children.sort_unstable_by_key(|(id, _)| surfaces[id].overlay_order());
        let initial = projection.focus.is_none();
        let changed = initial || children != projection.children;
        if changed {
            projection
                .documents
                .retain(|id, _| children.iter().any(|(child, _)| child == id));
            projection.children = children;
            let mut root = Node::new(Role::Window);
            root.set_children(
                projection
                    .children
                    .iter()
                    .map(|(id, _)| NodeId(id.0))
                    .collect::<Vec<_>>(),
            );
            let mut nodes = vec![(ROOT, root)];
            for &(id, scale) in &projection.children {
                let mut node = Node::new(Role::GenericContainer);
                node.set_tree_id(tree_id(id));
                node.set_transform(Affine::scale(scale));
                nodes.push((NodeId(id.0), node));
            }
            output.updates.push((
                window,
                TreeUpdate {
                    nodes,
                    tree: initial.then(|| TreeInfo::new(ROOT)),
                    tree_id: TreeId::ROOT,
                    focus: ROOT,
                },
            ));
            projection.focus = Some(ROOT);
        }
        let mut active_overlay = ROOT;
        let mut focus = ROOT;
        for &(id, scale) in &projection.children {
            let entry = projection.documents.entry(id).or_default();
            let target = GraftTarget {
                tree_id: tree_id(id),
                scale,
            };
            let surface = surfaces.get_mut(&id).expect("mounted overlay");
            output.projected_documents += 1;
            for update in surface
                .document
                .accessibility_updates(&mut entry.tree, target)
            {
                // Fret emits a single-graft parent envelope. The window above owns all grafts.
                if update.tree_id == TreeId::ROOT {
                    entry.window_active = update.focus != ROOT;
                } else {
                    entry.focused_node = update.focus != ROOT;
                    output.updates.push((window, update));
                }
            }
            if entry.window_active {
                active_overlay = NodeId(id.0);
                if entry.focused_node {
                    focus = active_overlay;
                }
            }
        }
        if focus == ROOT {
            focus = active_overlay;
        }
        // The adapter must see the child tree before focus can move into it.
        if projection.focus != Some(focus) {
            projection.focus = Some(focus);
            output.updates.push((
                window,
                TreeUpdate {
                    nodes: vec![],
                    tree: None,
                    tree_id: TreeId::ROOT,
                    focus,
                },
            ));
        }
    }
}

fn dispatch(
    ui: NonSend<Ui>,
    primary: Option<Res<PrimaryWindowId>>,
    mut state: ResMut<WindowAccessibilityState>,
    projections: NonSend<Projections>,
    menus: Option<Res<crate::navigation::MenuScopes>>,
    #[cfg(feature = "wgpu")] seats: crate::native_ui::ActiveUiSeats,
    #[cfg(feature = "wgpu")] mut output: crate::native_ui::Output,
    #[cfg(not(feature = "wgpu"))] mut actions: nara_ecs::bevy_ecs::message::MessageWriter<
        crate::UiActionEvent,
    >,
    #[cfg(not(feature = "wgpu"))] mut origins: Option<ResMut<crate::binding::CommitOrigins>>,
) {
    let primary = primary.as_deref().copied().unwrap_or_default().0;
    for (generation, event) in state.drain_current() {
        let Some(projection) = projections
            .0
            .get(&event.window)
            .filter(|p| p.generation == generation)
        else {
            continue;
        };
        let node = NodeId(event.node_id);
        let Some((id, entry, target)) = projection.documents.iter().find_map(|(&id, entry)| {
            entry
                .tree
                .published_node(tree_id(id), node)
                .map(|target| (id, entry, target))
        }) else {
            continue;
        };
        let mut surfaces = ui.surfaces.borrow_mut();
        let in_window = |s: &crate::surface::Surface| {
            !s.is_internal_world_hud()
                && s.world.visible
                && window_for(s.mode, primary) == Some(event.window)
        };
        let Some(surface) = surfaces.get(&id).filter(|s| in_window(s)) else {
            continue;
        };
        // Seat assignments can change before the next presentation or tree update.
        #[cfg(feature = "wgpu")]
        let owner = |id| seats.pointer_seat(id);
        #[cfg(not(feature = "wgpu"))]
        let owner = |_: UiId| Some(nara_input::InputSeatId::PRIMARY);
        let Some(seat) = owner(id) else {
            continue;
        };
        if menus
            .as_ref()
            .is_some_and(|menus| !menus.admits(event.window, seat, id, false))
            || !surface
                .document
                .tree()
                .modal_allows(surface.document.root(), target)
            || surfaces.iter().any(|(&other_id, other)| {
                other.overlay_order() > surface.overlay_order()
                    && in_window(other)
                    && owner(other_id) == Some(seat)
                    && menus
                        .as_ref()
                        .is_none_or(|menus| menus.admits(event.window, seat, other_id, false))
                    && other.has_interactive_modal()
            })
        {
            continue;
        }
        let surface = surfaces.get_mut(&id).expect("checked mounted overlay");
        let (action, data) = match event.action {
            Request::Focus => (Action::Focus, None),
            Request::Click => (Action::Click, None),
            Request::Expand => (Action::Expand, None),
            Request::Collapse => (Action::Collapse, None),
            Request::Increment => (Action::Increment, None),
            Request::Decrement => (Action::Decrement, None),
            Request::ScrollIntoView => (Action::ScrollIntoView, None),
            Request::SetValue(value) => (Action::SetValue, Some(ActionData::Value(value.into()))),
        };
        let document = &mut surface.document;
        if document.accessibility_action(
            &entry.tree,
            ActionRequest {
                action,
                data,
                target_node: node,
                target_tree: tree_id(id),
            },
        ) {
            #[cfg(feature = "wgpu")]
            output.drain(id, document, surface.binding_generation, None);
            #[cfg(not(feature = "wgpu"))]
            crate::fret_plugin::publish_actions(
                id,
                document,
                surface.binding_generation,
                &mut actions,
                origins.as_deref_mut(),
            );
        }
    }
}
