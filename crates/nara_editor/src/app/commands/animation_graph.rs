//! Animation-pane bindings. Each mounted surface owns a distinct project/selection lease.
use super::*;
use anyhow::{Context, ensure};
use nara_asset::{
    ANIMATION_GRAPH_IMPORTER, AssetPathScope, AssetSourcePath, ImportContext, ImportDependencyIo,
    NpakEntryKind, SuffixClassification, classify_authoring_filename, model::ModelAsset,
    source::ProjectAssetSource,
};
use nara_core::EntityUuid;
use nara_core::vfs::{self, DirAssetSource, VfsPath};
use nara_editor_core::animation_graph_preview::*;
use nara_editor_core::{DocumentStamp, EditorSession};
use nara_reflect::Schema;
use nara_scene::authoring::SceneEntity;
use nara_scene::spatial::{RenderOrder2d, Transform};
use std::{cell::RefCell, collections::BTreeSet, sync::Weak, time::Duration};

type RestContext = (DocumentStamp, Option<EntityUuid>);

fn rest_context(session: &EditorSession) -> RestContext {
    (session.stamp(), session.selection().active())
}

#[derive(Clone, Debug, PartialEq)]
struct Binding {
    target: Option<EntityUuid>,
    resolved: Option<EntityUuid>,
    owner_alias: bool,
    order: Option<RenderOrder2d>,
}

fn binding(session: &EditorSession, target: Option<EntityUuid>) -> anyhow::Result<Binding> {
    let scene = session.preview_scene();
    let owner = session.selection().active();
    let resolved = match (owner, target) {
        (Some(owner), Some(id)) if scene.animation_targets.players().contains_key(&owner) => {
            Some(scene.animation_targets.resolve(owner, id))
        }
        (Some(owner), Some(id)) => Some(
            session
                .expanded_scene()
                .and_then(|expanded| expanded.expanded_entity_reference(owner, id))
                .unwrap_or(id),
        ),
        (_, Some(id)) => Some(id),
        (_, None) => owner,
    };
    let row = resolved
        .and_then(|id| scene.entities.binary_search_by_key(&id, |row| row.id).ok())
        .map(|i| &scene.entities[i]);
    let order = row
        .map(SceneEntity::typed::<RenderOrder2d>)
        .transpose()?
        .flatten();
    Ok(Binding {
        target,
        resolved,
        owner_alias: target.is_some() && owner == resolved,
        order,
    })
}

fn bind_render_order_rest(
    session: &EditorSession,
    rig: &mut PreviewRig,
) -> anyhow::Result<Vec<Binding>> {
    let targets: BTreeSet<_> = rig
        .clips
        .values()
        .flat_map(PropertyAnimationClip::tracks)
        .filter(|t| t.target_child.is_some() || t.component.as_str() == RenderOrder2d::COMPONENT_ID)
        .map(|t| t.target_child)
        .collect();
    targets
        .into_iter()
        .map(|target| {
            let bound = binding(session, target)?;
            match target {
                Some(id) if !bound.owner_alias => {
                    if let Some(order) = bound.order {
                        rig.render_order_rest.insert(id, order);
                    }
                }
                _ => rig.owner_render_order_rest = bound.order,
            }
            Ok(bound)
        })
        .collect()
}

impl EditorApp {
    /// Select and evaluate an indexed graph for an embedded workbench or an offscreen capture.
    pub fn open_animation_graph(
        &mut self,
        store: &mut DataStore,
        path: VfsPath,
    ) -> anyhow::Result<()> {
        ensure!(is_graph(&path), "Expected an animation graph");
        ensure!(
            !self.inspector_panel.animation_pending() && !self.inspector_panel.import_pending(),
            "Resolve pending edits first"
        );
        let ws = self.workspace.as_mut().context("No project open")?;
        ws.selected_asset = Some(path);
        update(ws, store, 0., None);
        self.panels.mark(ANIMATION);
        ensure!(
            crate::panels::get_bool(store, "nara.anim.visible") == Some(true),
            "{}",
            get_str(store, "nara.timeline.error").unwrap_or("Graph unavailable")
        );
        Ok(())
    }
    /// Capture the actual docked animation surface at a precise preview time.
    pub fn capture_animation_graph_png(
        &mut self,
        panes: &mut EditorSurfaces,
        gpu: &mut SharedGpuContext,
        text: &mut TextLayoutCache,
        time: Duration,
        output: &Path,
    ) -> anyhow::Result<()> {
        let ws = self.workspace.as_ref().context("No project open")?;
        ensure!(
            ws.selected_asset.as_ref().is_some_and(is_graph),
            "Open an animation graph first"
        );
        let store = &mut panes.animation.store;
        update(ws, store, 0., None);
        set_str(
            store,
            "nara.anim.time_input",
            (time.as_secs_f64() * 1000.).to_string(),
        );
        update(ws, store, 0., Some("scrub"));
        let error = get_str(store, "nara.timeline.error").unwrap_or_default();
        ensure!(error.is_empty(), "{error}");
        self.capture_workbench_composite_png(panes, gpu, text, ANIMATION, output)
    }
}

pub(in crate::app) fn is_graph(path: &VfsPath) -> bool {
    matches!(
        classify_authoring_filename(path.as_str()),
        Some(SuffixClassification::Importer {
            importer: ANIMATION_GRAPH_IMPORTER,
            ..
        })
    )
}
fn load(
    ws: &Workspace,
    path: &VfsPath,
    panel: &mut GraphPanel,
) -> anyhow::Result<AnimationGraphPreviewController> {
    let project = &ws.project;
    let db = project.asset_database();
    let directory = DirAssetSource::new(project.directory())?;
    let source = ProjectAssetSource::new(&directory, db);
    let id = project
        .asset_reference(path)
        .context("Graph is missing from the asset index")?
        .id;
    let bytes = vfs::read_bounded(
        &mut source.open_verified_asset(id)?,
        MAX_ANIMATION_GRAPH_SOURCE_BYTES,
    )?;
    let mut controller = AnimationGraphPreviewController::from_ron(std::str::from_utf8(&bytes)?)?;
    let mut rig = PreviewRig::default();
    let graph = controller.graph().to_source()?;
    for &reference in graph.clip_dependencies() {
        if rig.clips.contains_key(&reference) {
            continue;
        }
        let id = reference.source_id();
        let mut file = source.open_verified_asset(id)?;
        if reference.is_primary() {
            let bytes = vfs::read_bounded(&mut file, MAX_PROPERTY_ANIMATION_SOURCE_BYTES)?;
            rig.clips.insert(
                reference,
                PropertyAnimationClip::from_ron(std::str::from_utf8(&bytes)?)?,
            );
            continue;
        }
        let meta = db
            .record_for_stable_id(id)
            .and_then(|r| r.meta())
            .context("Model metadata missing")?;
        let root = AssetSourcePath::new(project.manifest().paths.assets.as_str())?;
        let target = nara_asset::cook::host_import_target();
        let context = ImportContext::new(meta, &target)
            .with_project_source(&source, AssetPathScope::under(root));
        let bytes = vfs::read_bounded(&mut file, ImportDependencyIo::MAX_FILE_BYTES)?;
        let bundle = nara_import_baozi::import_with_report(&bytes, &context)?.bundle;
        let model = ModelAsset::from_cooked(&bundle.primary().bytes)?;
        for node in model.nodes() {
            rig.bones.insert(
                node.id,
                PreviewBone {
                    parent: node.parent.map(|i| model.nodes()[i as usize].id),
                    rest: Transform::try_from_affine(node.local_transform)
                        .context("Invalid bone transform")?,
                },
            );
        }
        for product in bundle.subproducts() {
            if product.kind == NpakEntryKind::PropertyAnimation
                && graph.clip_dependencies().contains(&product.reference)
            {
                rig.clips.insert(
                    product.reference,
                    PropertyAnimationClip::from_cooked(&product.bytes)?,
                );
            }
        }
        ensure!(
            rig.clips.contains_key(&reference),
            "Missing animation product {reference}"
        );
    }
    let session = ws.session();
    panel.rest_context = Some(rest_context(session));
    let bindings = bind_render_order_rest(session, &mut rig)?;
    if bindings.is_empty() {
        panel.rest_context = None;
    }
    let aliases = bindings
        .iter()
        .filter(|b| b.owner_alias)
        .filter_map(|b| b.target)
        .collect();
    panel.bindings = bindings;
    let graph = nara_editor_core::bind_preview_owner(controller.graph(), &mut rig, &aliases)?;
    controller.attach(|_| Ok(Box::new(AnimationGraphPreviewSession::new(&graph, rig)?)))?;
    Ok(controller)
}

struct GraphPanel {
    root: PathBuf,
    revision: u64,
    rest_context: Option<RestContext>,
    bindings: Vec<Binding>,
    path: VfsPath,
    controller: Option<AnimationGraphPreviewController>,
    selected: Option<usize>,
    error: String,
}
impl GraphPanel {
    fn new(ws: &Workspace, path: &VfsPath) -> Self {
        let mut panel = Self {
            root: ws.project.directory().into(),
            revision: ws.asset_scan_revision,
            rest_context: None,
            bindings: Vec::new(),
            path: path.clone(),
            controller: None,
            selected: None,
            error: String::new(),
        };
        match load(ws, path, &mut panel) {
            Ok(controller) => panel.controller = Some(controller),
            Err(e) => panel.error = format!("{e:#}"),
        }
        panel
    }
    fn refresh(&mut self, ws: &Workspace, path: &VfsPath) {
        let session = ws.session();
        let current = rest_context(session);
        if self.rest_context.is_none_or(|old| old == current) {
            return;
        }
        if self.controller.is_some()
            && self.bindings.iter().all(|previous| {
                binding(session, previous.target).is_ok_and(|next| next == *previous)
            })
        {
            self.rest_context = Some(current);
            return;
        }
        let mut next = Self::new(ws, path);
        next.selected = self.selected.filter(|&i| {
            next.controller
                .as_ref()
                .is_some_and(|controller| i < controller.graph().parameters.len())
        });
        *self = next;
    }
    fn dispatch(&mut self, action: &str, store: &mut DataStore) -> anyhow::Result<()> {
        let c = self.controller.as_mut().context("Preview unavailable")?;
        let snapshot = c.snapshot().context("Preview unavailable")?;
        let command = match action {
            "play" => return Ok(c.toggle_play()?),
            "next" => PreviewCommand::Step,
            "prev" => {
                PreviewCommand::Scrub(snapshot.playhead.saturating_sub(Duration::from_millis(10)))
            }
            "reset" => PreviewCommand::Scrub(Duration::ZERO),
            "scrub" => {
                let ms: f64 = get_str(store, "nara.anim.time_input")
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .context("Enter a time in milliseconds")?;
                PreviewCommand::Scrub(Duration::try_from_secs_f64(ms / 1000.)?)
            }
            "value" => {
                let p = &c.graph().parameters[self.selected.context("Select a parameter")?];
                let text = get_str(store, "nara.anim.value_input").unwrap_or("").trim();
                let value = match p.default {
                    AnimParam::Float(_) => AnimParam::Float(text.parse()?),
                    AnimParam::Int(_) => AnimParam::Int(text.parse()?),
                    AnimParam::Bool(_) => AnimParam::Bool(text.parse()?),
                    AnimParam::Trigger => AnimParam::Trigger,
                };
                PreviewCommand::SetParameter(p.name.clone(), value)
            }
            _ => {
                let index = action
                    .strip_prefix("param/")
                    .context("Unknown preview action")?
                    .parse::<usize>()?;
                let p = c
                    .graph()
                    .parameters
                    .get(index)
                    .context("Unknown parameter")?;
                self.selected = Some(index);
                let value = match snapshot.parameters[&p.name] {
                    Some(AnimParam::Bool(v)) => AnimParam::Bool(!v),
                    Some(AnimParam::Int(v)) => {
                        set_str(store, "nara.anim.value_input", v.to_string());
                        return Ok(());
                    }
                    Some(AnimParam::Float(v)) => {
                        set_str(store, "nara.anim.value_input", v.to_string());
                        return Ok(());
                    }
                    _ => AnimParam::Trigger,
                };
                PreviewCommand::SetParameter(p.name.clone(), value)
            }
        };
        c.command(command)?;
        Ok(())
    }
    fn sync(&mut self, store: &mut DataStore, delta: f32) -> bool {
        let Some(c) = &mut self.controller else {
            set_bool(store, "nara.anim.visible", false);
            set_bool(store, "nara.timeline.ready", false);
            set_str(store, "nara.timeline.error", &self.error);
            return false;
        };
        if let Ok(dt) = Duration::try_from_secs_f32(delta)
            && let Err(e) = c.command(PreviewCommand::Advance(dt))
        {
            let _ = c.command(PreviewCommand::Pause);
            self.error = e.to_string();
        }
        let Some(s) = c.snapshot() else { return false };
        set_bool(store, "nara.anim.visible", true);
        set_bool(store, "nara.timeline.playing", s.playing);
        set_str(
            store,
            "nara.timeline.clock",
            format!("{:.2} ms", s.playhead.as_secs_f64() * 1000.),
        );
        let states = s
            .states
            .iter()
            .map(|v| format!("{} {:.0}%", v.name, v.weight * 100.))
            .collect::<Vec<_>>()
            .join(" · ");
        let progress = s
            .transitions
            .iter()
            .map(|t| format!("  Fade {:.0}%", t.progress * 100.))
            .collect::<String>();
        set_str(store, "nara.timeline.clip", format!("{states}{progress}"));
        let motion = s.motion;
        let vector = |v: nara_core::Vec3| format!("({:.3}, {:.3}, {:.3})", v.x, v.y, v.z);
        set_str(
            store,
            "nara.timeline.summary",
            format!(
                "Requested {}   Applied {}   Blocked {}",
                vector(motion.requested_delta),
                vector(motion.applied_delta),
                vector(motion.blocked_delta)
            ),
        );
        set_str(store, "nara.timeline.error", &self.error);
        set_str(
            store,
            "nara.anim.counts",
            format!(
                "{} markers · {} active samples",
                s.markers.len(),
                s.samples.len()
            ),
        );
        let rows = c.graph().parameters.iter().enumerate().map(|(i, p)| {
            let value = match s.parameters[&p.name] {
                Some(AnimParam::Bool(v)) => v.to_string(),
                Some(AnimParam::Float(v)) => v.to_string(),
                Some(AnimParam::Int(v)) => v.to_string(),
                Some(AnimParam::Trigger) => "Armed".into(),
                None => "Trigger".into(),
            };
            obj([
                ("id", format!("param/{i}").into()),
                ("label", p.name.as_str().into()),
                ("count", value.into()),
                ("selected", UiValue::Bool(self.selected == Some(i))),
            ])
        });
        set_value(store, "nara.anim.tracks", list(rows));
        set_bool(
            store,
            "nara.anim.editable",
            self.selected.is_some_and(|i| {
                matches!(
                    c.graph().parameters[i].default,
                    AnimParam::Float(_) | AnimParam::Int(_)
                )
            }),
        );
        s.playing
    }
}

// Fret stores are panel-local and move when docked. Use a weak lease on the path
// binding so independently mounted workbenches never share playheads or commands.
thread_local! {
    static PANELS:RefCell<Vec<(Weak<str>,GraphPanel)>>=const{RefCell::new(Vec::new())};
}
pub(in crate::app) fn update(
    ws: &Workspace,
    store: &mut DataStore,
    delta: f32,
    action: Option<&str>,
) -> bool {
    PANELS.with_borrow_mut(|panels| {
        panels.retain(|(key, _)| key.strong_count() > 0);
        let key = store.path("nara.anim.path");
        let index = match store.get(key) {
            Some(UiValue::Str(value)) => panels
                .iter()
                .position(|(id, _)| id.ptr_eq(&Arc::downgrade(value))),
            _ => None,
        };
        let Some(path) = ws.selected_asset.as_ref().filter(|path| is_graph(path)) else {
            if let Some(i) = index {
                panels.swap_remove(i);
                set_bool(store, "nara.anim.visible", false);
                set_str(store, "nara.anim.path", "");
            }
            return false;
        };
        let panel = if let Some(i) = index
            && panels[i].1.root == ws.project.directory()
            && panels[i].1.path == *path
            && panels[i].1.revision == ws.asset_scan_revision
        {
            panels[i].1.refresh(ws, path);
            &mut panels[i].1
        } else {
            if let Some(i) = index {
                panels.swap_remove(i);
            }
            let lease: Arc<str> = path.as_str().into();
            let panel = GraphPanel::new(ws, path);
            if let Some(UiValue::Str(old)) = store.get(key)
                && old.as_ref() == path.as_str()
            {
                set_str(store, "nara.anim.path", "");
            }
            set_value(store, "nara.anim.path", UiValue::Str(lease.clone()));
            set_str(store, "nara.anim.value_input", "");
            set_str(store, "nara.anim.time_input", "");
            panels.push((Arc::downgrade(&lease), panel));
            &mut panels.last_mut().unwrap().1
        };
        if let Some(action) = action
            && panel.controller.is_some()
        {
            panel.error = panel
                .dispatch(action, store)
                .err()
                .map_or_else(String::new, |e| format!("{e:#}"));
        }
        panel.sync(store, delta)
    })
}

#[cfg(test)]
mod tests;
