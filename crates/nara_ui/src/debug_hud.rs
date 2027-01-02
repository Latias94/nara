//! Configurable frame metrics and inspection of presented Fret game UI.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use fret_core::{
    DirtyFlags, InputEvent, NodeId, NodeKind, RoutingTraceSubscription, UiAction, UiTree, UiValue,
    input::Modifiers,
    observe::{CoreFrameStats, InvalidationCause, UiObserver},
};
use fret_data::{DataStore, runtime::FretBundle};
use fret_devtools::{FrameCounters, LayoutBlame};
use nara_app::{
    App, CoreStage, FrameIntent, FrameIntentSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime,
};
use nara_asset::{AssetEventKind, AssetEvents};
use nara_core::Vec2;
use nara_ecs::{
    Entity, IntoScheduleConfigs, NonSend, NonSendMut, Query, Res, ResMut, Resource,
    bevy_ecs::message::MessageReader,
};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputSeatId, InputSet, InputWindowEvent,
    InputWindowId, KeyCode, KeyboardContext,
};
use nara_render_core::gpu::{DebugDrawLayers, RenderDiagnostics};
use nara_window::WindowId;

use crate::{
    FretHostBindings, UI_PLUGIN_ID, Ui, UiActionEvent, UiDocument, UiId, UiInputSeat,
    UiSurfaceMode, input_route::ModifierState,
};

// Rebuild with the nara_ui example `rebuild_fretb -- --write`.
const FRETB: &[u8] = include_bytes!("debug_hud.fretb");

const ID: PluginId = PluginId::new("nara.ui.debug-hud");
const SAMPLE_COUNT: usize = 48;
const UPDATE_INTERVAL: Duration = Duration::from_millis(125);

#[cfg(test)]
#[path = "../tests/unit/debug_hud.rs"]
mod tests;

/// Exact modifier requirements for a developer overlay shortcut.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DebugHudModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl From<Modifiers> for DebugHudModifiers {
    fn from(
        Modifiers {
            shift,
            ctrl,
            alt,
            meta,
            ..
        }: Modifiers,
    ) -> Self {
        Self {
            shift,
            ctrl,
            alt,
            meta,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DebugHudShortcut {
    pub key: KeyCode,
    pub modifiers: DebugHudModifiers,
}

impl DebugHudShortcut {
    /// Creates a shortcut that requires an unmodified key press.
    #[must_use]
    pub fn bare(key: KeyCode) -> Self {
        Self {
            key,
            modifiers: DebugHudModifiers::default(),
        }
    }
}

/// Keyboard toggles for [`UiDebugHudPlugin`]. Set either shortcut to `None` to disable it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct DebugHudConfig {
    pub metrics: Option<DebugHudShortcut>,
    pub inspector: Option<DebugHudShortcut>,
}

impl Default for DebugHudConfig {
    fn default() -> Self {
        Self {
            metrics: Some(DebugHudShortcut::bare(KeyCode::F3)),
            inspector: Some(DebugHudShortcut::bare(KeyCode::F12)),
        }
    }
}

/// Installs the in-game Fret developer overlays. Both start closed.
#[derive(Debug, Default, Clone, Copy)]
pub struct UiDebugHudPlugin;

impl Plugin for UiDebugHudPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
            .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
            .requires_plugins(&[UI_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let bindings = FretHostBindings {
            externs: [
                "rate",
                "draws",
                "textures",
                "health",
                "samples",
                "passes",
                "colliders",
                "skeletons",
                "navigation",
                "shadows",
                "reload",
                "has_hit",
                "node",
                "rect",
                "routing",
                "layout",
                "fret_work",
                "host_work",
                "x",
                "y",
                "width",
                "height",
            ]
            .map(String::from)
            .into(),
            actions: [
                "debug.colliders",
                "debug.skeletons",
                "debug.navigation",
                "debug.shadows",
            ]
            .map(String::from)
            .into(),
            ..Default::default()
        };
        let program = crate::document::BundleProgram {
            image: FretBundle::from_fretb(FRETB, &Default::default()).map_err(setup_error)?,
            bindings: Arc::new(bindings),
            internal_row_entries: Arc::default(),
        };
        program.validate_host_bindings().map_err(setup_error)?;
        let metrics = Panel::new(program.clone(), "Metrics")?;
        let inspector = Panel::new(program, "Inspector")?;
        app.init_resource::<RenderDiagnostics>()?
            .init_resource::<DebugDrawLayers>()?
            .init_resource::<DebugHudConfig>()?
            .add_systems(
                CoreStage::First,
                shortcuts
                    .after(InputSet::CaptureInput)
                    .before(InputSet::RouteUi),
            )?
            .add_systems(
                FrameIntent,
                shortcuts
                    .in_set(FrameIntentSet::Prepare)
                    .after(InputSet::CaptureInput)
                    .before(InputSet::RouteUi),
            )?
            .add_systems(CoreStage::Update, toggle_layers)?
            .add_systems(
                CoreStage::Extract,
                (RenderDiagnostics::refresh_health, update_overlays)
                    .chain()
                    .after(nara_scene::spatial::SpatialExtractSet::PublishViews)
                    .after(crate::mounted_asset::patch_bundles)
                    .before(crate::WorldHudSyncSet),
            )?;
        #[cfg(feature = "audio")]
        app.world_mut()?
            .resource_mut::<RenderDiagnostics>()
            .add_health_provider(|world, health| {
                if let Some(mixer) = world.get_resource::<nara_audio::AudioMixer>() {
                    let backend = mixer.backend_diagnostics();
                    health.backfill_audio(
                        backend.measured_underruns(),
                        backend.reopens,
                        backend.reopen_failures,
                    );
                }
            });
        app.world_mut()?.insert_non_send(DebugHud {
            metrics,
            inspector,
            modifiers: HashMap::new(),
            pointer: None,
            observed: None,
            durations: VecDeque::with_capacity(SAMPLE_COUNT),
            next_update: Duration::ZERO,
            reload_cursor: 0,
            reload_event: None,
            reload_until: Duration::ZERO,
        });
        Ok(())
    }
}

fn setup_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: ID,
        message: error.to_string(),
    }
}

struct Panel {
    program: crate::document::BundleProgram,
    template: &'static str,
    mounted: Option<UiId>,
    closed: Option<UiDocument>,
}

impl Panel {
    fn new(
        program: crate::document::BundleProgram,
        template: &'static str,
    ) -> Result<Self, PluginError> {
        let document = UiDocument::with_resources(program.clone(), template, Arc::default())
            .map_err(setup_error)?;
        Ok(Self {
            program,
            template,
            mounted: None,
            closed: Some(document),
        })
    }

    fn toggle(&mut self, ui: &mut Ui) {
        if let Some(id) = self.mounted.take()
            && let Some(mut document) = ui.unmount(id)
        {
            document.dispatch(InputEvent::WindowFocus(false));
            document.drain_actions();
            document.drain_cues();
            self.closed = Some(document);
            return;
        }
        let document = match self.closed.take() {
            Some(document) => document,
            None => match UiDocument::with_resources(
                self.program.clone(),
                self.template,
                Arc::default(),
            ) {
                Ok(document) => document,
                Err(error) => {
                    tracing::error!(template = self.template, %error, "could not reopen debug panel");
                    return;
                }
            },
        };
        self.mounted = Some(ui.mount_overlay(document));
    }
}

struct DebugHud {
    metrics: Panel,
    inspector: Panel,
    modifiers: HashMap<(WindowId, InputSeatId), ModifierState>,
    pointer: Option<(WindowId, Vec2)>,
    observed: Option<UiId>,
    durations: VecDeque<Duration>,
    next_update: Duration,
    reload_cursor: u64,
    reload_event: Option<AssetEventKind>,
    reload_until: Duration,
}

fn shortcuts(
    mut ui: NonSendMut<Ui>,
    mut hud: NonSendMut<DebugHud>,
    mut frame: ResMut<InputFrame>,
    seat: Res<UiInputSeat>,
    mut diagnostics: ResMut<RenderDiagnostics>,
    assets: Res<AssetEvents>,
    config: Res<DebugHudConfig>,
) {
    if frame.is_resolved() {
        return;
    }
    for index in 0..frame.edges().len() {
        let edge = &frame.edges()[index];
        let window = if edge.window == InputWindowId::UNSPECIFIED {
            WindowId::PRIMARY
        } else {
            WindowId::new(edge.window.get())
        };
        if let InputEdgeKind::Window(event) = edge.kind {
            if matches!(event, InputWindowEvent::ApplicationSuspended) {
                hud.modifiers.clear();
                hud.pointer = None;
            } else if matches!(
                event,
                InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired
            ) {
                hud.modifiers.retain(|(owner, _), _| *owner != window);
                hud.clear_pointer(window);
            }
            continue;
        }
        match edge.kind {
            InputEdgeKind::PointerMoved { position, .. }
                if edge.seat == seat.0 && position.is_finite() =>
            {
                hud.pointer = Some((window, position));
            }
            InputEdgeKind::PointerLeft { .. } | InputEdgeKind::PointerCaptureLost { .. }
                if edge.seat == seat.0 =>
            {
                hud.clear_pointer(window);
            }
            InputEdgeKind::Key { key, phase } => {
                let endpoint = (window, edge.seat);
                // Physical loss emits synthetic releases after the endpoint is cleared.
                let modifiers = match phase {
                    ButtonTransitionPhase::Pressed => hud.modifiers.entry(endpoint).or_default(),
                    ButtonTransitionPhase::Released => {
                        let Some(modifiers) = hud.modifiers.get_mut(&endpoint) else {
                            continue;
                        };
                        modifiers
                    }
                };
                let modifier = modifiers.update(
                    key,
                    phase,
                    edge.keyboard_context == Some(KeyboardContext::AltGraph),
                    false,
                );
                if modifier
                    || phase != ButtonTransitionPhase::Pressed
                    || edge.seat != seat.0
                    || frame.is_consumed(index)
                {
                    continue;
                }
                // Physical projection already filters repeated presses. Sample modifiers at
                // this edge so same-frame releases cannot affect which chord was pressed.
                let shortcut = Some(DebugHudShortcut {
                    key,
                    modifiers: modifiers.current().into(),
                });
                if config.metrics == shortcut {
                    hud.metrics.toggle(&mut ui);
                    diagnostics.set_enabled(hud.metrics.mounted.is_some());
                    hud.durations.clear();
                    hud.next_update = Duration::ZERO;
                    hud.reload_cursor = assets.sequence();
                    hud.reload_event = None;
                    hud.reload_until = Duration::ZERO;
                } else if config.inspector == shortcut {
                    hud.inspector.toggle(&mut ui);
                    if hud.inspector.mounted.is_none() {
                        hud.set_observed_surface(&mut ui, None);
                    }
                } else {
                    continue;
                }
                frame.consume(index);
            }
            _ => {}
        }
    }
}

fn toggle_layers(
    hud: NonSend<DebugHud>,
    mut actions: MessageReader<UiActionEvent>,
    mut layers: ResMut<DebugDrawLayers>,
) {
    for event in actions.read() {
        if Some(event.ui) != hud.metrics.mounted
            || !matches!(event.action, UiAction::Trigger { .. })
        {
            continue;
        }
        let field = match event.name.as_deref() {
            Some("debug.colliders") => &mut layers.colliders,
            Some("debug.skeletons") => &mut layers.skeletons,
            Some("debug.navigation") => &mut layers.navigation,
            Some("debug.shadows") => &mut layers.shadow_frustums,
            _ => continue,
        };
        *field = !*field;
    }
}

fn health_text(diagnostics: &RenderDiagnostics) -> String {
    let Some(h) = diagnostics.health() else {
        return "Unavailable".into();
    };
    let mut lines = Vec::new();
    let mut pressure = Vec::new();
    if let Some(cpu) = h.cpu_pressure.value() {
        pressure.push(format!("CPU {cpu}"));
    }
    if let Some(gpu) = h.gpu_pressure.value() {
        pressure.push(format!("GPU {gpu}"));
    }
    if let Some((used, limit)) = h.frames_in_flight.value().zip(h.frame_limit.value()) {
        pressure.push(format!("Frames {used}/{limit}"));
    }
    if !pressure.is_empty() {
        lines.push(pressure.join("   "));
    }
    if let Some(scale) = h.drs_scale_bps.value() {
        let source = h
            .drs_timing_source
            .value()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        lines.push(format!("DRS {}%{source}", f32::from(*scale) / 100.0));
    }
    if let Some(state) = h.gpu_breaker.value() {
        let recent = h
            .recent_device_losses
            .value()
            .map(|n| format!("   Recent losses {n}"))
            .unwrap_or_default();
        lines.push(format!("Breaker {state}{recent}"));
    }
    let mut io = Vec::new();
    for (label, n) in [
        ("queued", h.io_queued.value().copied().map(u64::from)),
        ("active", h.io_in_flight.value().copied().map(u64::from)),
        ("rejected", h.io_rejected.value().copied()),
    ] {
        if let Some(n) = n {
            io.push(format!("{n} {label}"));
        }
    }
    if !io.is_empty() {
        lines.push(format!("IO   {}", io.join("   ")));
    }
    for (label, n) in [
        ("Audio underruns", h.audio_underruns),
        ("Audio reopen failures", h.audio_reopen_failures),
        ("Storage quota failures", h.storage_quota_failures),
    ] {
        if let Some(n) = n.value().filter(|n| **n > 0) {
            lines.push(format!("{label} {n}"));
        }
    }
    if h.storage_free_bytes.value() == Some(&0) {
        lines.push("Storage full".into());
    }
    if lines.is_empty() {
        "Unavailable".into()
    } else {
        lines.join("\n")
    }
}

fn update_overlays(
    mut ui: NonSendMut<Ui>,
    mut hud: NonSendMut<DebugHud>,
    time: Res<RealTime>,
    diagnostics: Res<RenderDiagnostics>,
    layers: Res<DebugDrawLayers>,
    assets: Res<AssetEvents>,
    entities: Query<Entity>,
) {
    if let Some(id) = hud.metrics.mounted {
        if !time.delta.is_zero() {
            if hud.durations.len() == SAMPLE_COUNT {
                hud.durations.pop_front();
            }
            hud.durations.push_back(time.delta);
        }
        if time.elapsed >= hud.next_update
            && let Some(mut document) = ui.document_mut(id)
        {
            hud.next_update = time.elapsed.saturating_add(UPDATE_INTERVAL);
            hud.publish_metrics(
                document.data_mut(),
                time.elapsed,
                &diagnostics,
                &layers,
                &assets,
            );
        }
    }
    hud.update_inspector(&mut ui, &entities);
}

impl DebugHud {
    fn clear_pointer(&mut self, window: WindowId) {
        if self.pointer.is_some_and(|(owner, _)| owner == window) {
            self.pointer = None;
        }
    }

    fn publish_metrics(
        &mut self,
        data: &mut DataStore,
        now: Duration,
        diagnostics: &RenderDiagnostics,
        layers: &DebugDrawLayers,
        assets: &AssetEvents,
    ) {
        let seconds: f64 = self.durations.iter().map(Duration::as_secs_f64).sum();
        let average = if self.durations.is_empty() {
            0.0
        } else {
            seconds / self.durations.len() as f64
        };
        let fps = if average > 0.0 { average.recip() } else { 0.0 };
        set(
            data,
            "rate",
            text(format!("{fps:.1} FPS  /  {:.2} ms", average * 1000.0)),
        );
        let samples = self
            .durations
            .iter()
            .enumerate()
            .map(|(index, span)| {
                row(
                    index,
                    UiValue::F64((span.as_secs_f64() * 800.0).clamp(2.0, 28.0).round()),
                )
            })
            .collect();
        set(data, "samples", UiValue::List(samples));
        set(data, "health", text(health_text(diagnostics)));

        if let Some(frame) = diagnostics.latest_frame() {
            set(
                data,
                "draws",
                text(format!(
                    "{} draws  /  {} world instances",
                    frame.draw_calls, frame.world_instances
                )),
            );
            set(
                data,
                "textures",
                text(format!(
                    "Texture pool  /  {:.2} MiB cached",
                    frame.idle_texture_bytes as f64 / 1_048_576.0
                )),
            );
            let timings = diagnostics.latest_pass_timings();
            let mut sampled = timings
                .into_iter()
                .flat_map(|sample| sample.passes.iter())
                .filter(|sample| sample.target == frame.target);
            let pass_matches = sampled
                .clone()
                .zip(frame.passes.iter())
                .all(|(sample, pass)| sample.id == *pass);
            let passes = frame
                .passes
                .iter()
                .take(64)
                .enumerate()
                .map(|(index, pass)| {
                    let duration = if pass_matches {
                        sampled.next().and_then(|sample| sample.duration)
                    } else {
                        None
                    };
                    let name = match duration {
                        Some(span) => {
                            format!("{}  |  {:.3} ms", pass.0, span.as_secs_f64() * 1000.0)
                        }
                        None => pass.0.to_owned(),
                    };
                    row(index, text(name))
                })
                .collect();
            set(data, "passes", UiValue::List(passes));
        } else {
            set(data, "draws", text("Waiting for a render submission"));
            set(data, "textures", text(""));
            set(data, "passes", UiValue::List([].into()));
        }
        for (name, enabled) in [
            ("colliders", layers.colliders),
            ("skeletons", layers.skeletons),
            ("navigation", layers.navigation),
            ("shadows", layers.shadow_frustums),
        ] {
            set(data, name, UiValue::Bool(enabled));
        }

        if let Some((sequence, event)) = assets.latest_reload()
            && sequence > self.reload_cursor
        {
            self.reload_until = now.saturating_add(Duration::from_secs(3));
            self.reload_cursor = sequence;
            self.reload_event = Some(event.kind());
        }
        let toast = self
            .reload_event
            .filter(|_| now < self.reload_until)
            .map_or("", |kind| {
                if kind == AssetEventKind::ReloadFailed {
                    "Reload failed"
                } else {
                    "Asset reloaded"
                }
            });
        set(data, "reload", text(toast));
    }

    fn update_inspector(&mut self, ui: &mut Ui, entities: &Query<Entity>) {
        let Some(panel) = self.inspector.mounted else {
            return;
        };
        let hit = self.inspect_pointer(ui);
        self.set_observed_surface(ui, hit.map(|(id, _)| id));
        let inspection = hit.and_then(|(id, node)| inspect(ui, id, node, entities.iter().len()));
        if let Some(mut document) = ui.document_mut(panel) {
            write_inspector(document.data_mut(), inspection);
        }
    }

    fn set_observed_surface(&mut self, ui: &mut Ui, observed: Option<UiId>) {
        if self.observed != observed
            && let Some(id) = std::mem::replace(&mut self.observed, observed)
            && let Some(mut document) = ui.document_mut(id)
        {
            document.clear_inspection();
        }
    }

    fn inspect_pointer(&self, ui: &Ui) -> Option<(UiId, NodeId)> {
        let (window, point) = self.pointer?;
        let surfaces = ui.surfaces.borrow();
        surfaces
            .iter()
            .filter_map(|(&id, surface)| {
                if Some(id) == self.inspector.mounted
                    || Some(id) == self.metrics.mounted
                    || surface.is_internal_world_hud()
                    || !matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                    || surface.presented.is_none_or(|frame| frame.window != window)
                {
                    return None;
                }
                let document = &surface.document;
                let tree = document.tree();
                let root = document.root();
                let node = tree.inspect_hit_test(root, point.to_array())?;
                (node != root).then_some((surface.overlay_order(), (id, node)))
            })
            .max_by_key(|(order, _)| *order)
            .map(|(_, hit)| hit)
    }
}

#[derive(Debug)]
pub(crate) struct InspectionObservation {
    trace: RoutingTraceSubscription,
    observer: Arc<InspectionObserver>,
    latest_route: Option<String>,
}

struct InspectionObserver {
    previous: Option<Arc<dyn UiObserver>>,
    counters: Mutex<Option<FrameCounters>>,
}

impl std::fmt::Debug for InspectionObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InspectionObserver")
            .finish_non_exhaustive()
    }
}

impl UiObserver for InspectionObserver {
    fn on_frame(&self, stats: CoreFrameStats) {
        *crate::world_hud::hud_cache(&self.counters) = Some(stats.into());
        if let Some(previous) = &self.previous {
            previous.on_frame(stats);
        }
    }

    fn on_invalidation(&self, node: NodeId, flags: DirtyFlags, cause: InvalidationCause) {
        if let Some(previous) = &self.previous {
            previous.on_invalidation(node, flags, cause);
        }
    }

    fn wants_semantics_fingerprint(&self) -> bool {
        self.previous
            .as_ref()
            .is_some_and(|observer| observer.wants_semantics_fingerprint())
    }
}

impl InspectionObservation {
    pub(crate) fn attach(tree: &mut UiTree, root: NodeId) -> Self {
        let observer = Arc::new(InspectionObserver {
            previous: tree.observer().cloned(),
            counters: Mutex::new(None),
        });
        tree.set_observer(Some(observer.clone()));
        Self {
            trace: tree.subscribe_routing_trace(root, root),
            observer,
            latest_route: None,
        }
    }

    pub(crate) fn detach(self, tree: &mut UiTree) {
        let installed: Arc<dyn UiObserver> = self.observer.clone();
        if tree
            .observer()
            .is_some_and(|current| Arc::ptr_eq(current, &installed))
        {
            tree.set_observer(self.observer.previous.clone());
        }
    }

    fn read(&mut self) -> (&str, Option<FrameCounters>) {
        if let Some(route) = self.trace.drain().last() {
            self.latest_route = Some(format!(
                "Input {:?} / {:?} ({:?})",
                route.event(),
                route.outcome(),
                route.reason()
            ));
        }
        let counters = *crate::world_hud::hud_cache(&self.observer.counters);
        (
            self.latest_route.as_deref().unwrap_or("Waiting for input"),
            counters,
        )
    }
}

struct Inspection {
    name: String,
    bounds: [f32; 4],
    layout: &'static str,
    routing: String,
    fret_work: String,
    host_work: String,
}

fn inspect(ui: &mut Ui, id: UiId, node: NodeId, entities: usize) -> Option<Inspection> {
    let work = ui.work(id)?;
    let mut document = ui.document_mut(id)?;
    let tree = document.tree();
    let bounds = tree.visual_bounds(node)?;
    let layout = LayoutBlame::inspect(tree, node)
        .and_then(|blame| blame.issues().first().map(|issue| issue.explanation()))
        .unwrap_or("No layout issues");
    let kind = match tree.kind(node)? {
        NodeKind::Box => "Box",
        NodeKind::Text(_) => "Text",
        NodeKind::RichText(_) => "Rich text",
        NodeKind::Sprite { .. } => "Sprite",
        NodeKind::Viewport { .. } => "Viewport",
        NodeKind::RenderSlot { .. } => "Render slot",
        NodeKind::Custom { .. } => "Custom quad",
        NodeKind::Icon(_) => "Icon",
    };
    let name = format!("{}  |  {id:?}", tree.key(node).unwrap_or(kind));
    let (routing, counters) = document.inspection().read();
    let fret_work = counters.map_or_else(
        || "Waiting for a Fret frame".to_owned(),
        |work| {
            format!(
                "Fret / {} nodes / {} layouts / {} inputs",
                work.live_nodes, work.layout_passes, work.input_events
            )
        },
    );
    Some(Inspection {
        name,
        bounds: [bounds.x, bounds.y, bounds.width, bounds.height],
        layout,
        routing: routing.to_owned(),
        fret_work,
        host_work: format!(
            "GPU / {} draws / {:.1} KiB uploaded / ECS / {entities} entities",
            work.draw_calls,
            work.instance_upload_bytes
                .saturating_add(work.atlas_upload_bytes) as f64
                / 1024.0,
        ),
    })
}

fn write_inspector(data: &mut DataStore, inspection: Option<Inspection>) {
    set(data, "has_hit", UiValue::Bool(inspection.is_some()));
    let Some(inspection) = inspection else {
        set(data, "node", text("Point at a game UI element"));
        for key in ["rect", "layout", "routing", "fret_work", "host_work"] {
            set(data, key, text(""));
        }
        return;
    };
    set(data, "node", text(inspection.name));
    set(data, "layout", text(inspection.layout));
    set(data, "routing", text(inspection.routing));
    set(data, "fret_work", text(inspection.fret_work));
    set(data, "host_work", text(inspection.host_work));
    let [x, y, width, height] = inspection.bounds;
    set(
        data,
        "rect",
        text(format!(
            "{x:.0}, {y:.0}  /  {width:.0} × {height:.0} logical px"
        )),
    );
    for (key, value) in ["x", "y", "width", "height"]
        .into_iter()
        .zip(inspection.bounds)
    {
        set(data, key, UiValue::F64(f64::from(value)));
    }
}

fn row(index: usize, value: UiValue) -> UiValue {
    // FrameSample and PassSample both declare the key first and the value second.
    UiValue::List([UiValue::I64(index as i64), value].into())
}

fn set(data: &mut DataStore, name: &str, value: UiValue) {
    let path = data.path(name);
    let _ = data.set(path, value);
}

fn text(value: impl Into<Arc<str>>) -> UiValue {
    UiValue::Str(value.into())
}

#[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
#[test]
fn debug_hud_bundle_matches_its_source() {
    let source = include_str!("debug_hud.fret").replace("\r\n", "\n");
    let module = crate::parse_blueprint(&source)
        .unwrap()
        .compile(&[])
        .unwrap();
    assert_eq!(module.fretb_bytes(), Some(FRETB));
}
