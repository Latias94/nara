//! F3 frame metrics and F12 inspection of presented Fret game UI.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use fret_core::{InputEvent, NodeKind, UiAction, UiValue};
use fret_data::{DataStore, parse_blueprint};
use nara_app::{
    App, CoreStage, FrameIntent, FrameIntentSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime,
};
use nara_asset::{AssetEventKind, AssetEvents};
use nara_core::Vec2;
use nara_ecs::{
    IntoScheduleConfigs, NonSend, NonSendMut, Res, ResMut, bevy_ecs::message::MessageReader,
};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputSet, InputWindowEvent, InputWindowId,
    KeyCode,
};
use nara_render_core::{
    RenderTarget,
    gpu::{DebugDrawLayers, RenderDiagnostics},
};
use nara_window::WindowId;

use crate::{UI_PLUGIN_ID, Ui, UiActionEvent, UiDocument, UiId, UiInputSeat, UiSurfaceMode};

const ID: PluginId = PluginId::new("nara.ui.debug-hud");
const SAMPLE_COUNT: usize = 48;
const UPDATE_INTERVAL: Duration = Duration::from_millis(125);

#[cfg(test)]
mod tests;

/// Installs the in-game Fret developer overlays. Both start closed.
#[derive(Debug, Default, Clone, Copy)]
pub struct UiDebugHudPlugin;

impl Plugin for UiDebugHudPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(ID, PluginCategory::Runtime).requires_plugins(&[UI_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let templates = parse_blueprint(include_str!("debug_hud.fret")).map_err(setup_error)?;
        let metrics = UiDocument::new(templates.clone(), "Metrics").map_err(setup_error)?;
        let inspector = UiDocument::new(templates, "Inspector").map_err(setup_error)?;
        app.init_resource::<RenderDiagnostics>()?
            .init_resource::<DebugDrawLayers>()?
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
            .add_systems(CoreStage::Extract, update_overlays)?;
        app.world_mut()?.insert_non_send(DebugHud {
            metrics: Panel::new(metrics),
            inspector: Panel::new(inspector),
            held: [false; 2],
            pointer: None,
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
    mounted: Option<UiId>,
    closed: Option<UiDocument>,
}

impl Panel {
    fn new(document: UiDocument) -> Self {
        Self {
            mounted: None,
            closed: Some(document),
        }
    }

    fn toggle(&mut self, ui: &mut Ui) {
        if let Some(id) = self.mounted.take() {
            self.closed = ui.unmount(id).map(|mut document| {
                document.dispatch(InputEvent::WindowFocus(false));
                document.drain_actions();
                document.drain_cues();
                document
            });
        } else if let Some(document) = self.closed.take() {
            self.mounted = Some(ui.mount(
                document,
                UiSurfaceMode::ScreenOverlay {
                    target: RenderTarget::PrimaryWindow,
                },
            ));
        }
    }
}

struct DebugHud {
    metrics: Panel,
    inspector: Panel,
    held: [bool; 2],
    pointer: Option<(WindowId, Vec2)>,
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
            if matches!(
                event,
                InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired
            ) {
                hud.held = [false; 2];
            }
            if hud.pointer.is_some_and(|(owner, _)| owner == window) {
                hud.pointer = None;
            }
            continue;
        }
        if edge.seat != seat.0 {
            continue;
        }
        match edge.kind {
            InputEdgeKind::PointerMoved { position, .. } => hud.pointer = Some((window, position)),
            InputEdgeKind::PointerLeft { .. } | InputEdgeKind::PointerCaptureLost { .. } => {
                hud.pointer = None
            }
            InputEdgeKind::Key {
                key: key @ (KeyCode::F3 | KeyCode::F12),
                phase,
            } => {
                let is_metrics = key == KeyCode::F3;
                let slot = usize::from(!is_metrics);
                if phase == ButtonTransitionPhase::Released {
                    hud.held[slot] = false;
                } else if !frame.is_consumed(index) {
                    if !std::mem::replace(&mut hud.held[slot], true) {
                        if is_metrics {
                            hud.metrics.toggle(&mut ui);
                            diagnostics.set_enabled(hud.metrics.mounted.is_some());
                            hud.durations.clear();
                            hud.next_update = Duration::ZERO;
                            hud.reload_cursor = assets.sequence();
                            hud.reload_event = None;
                            hud.reload_until = Duration::ZERO;
                        } else {
                            hud.inspector.toggle(&mut ui);
                        }
                    }
                    frame.consume(index);
                }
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

fn update_overlays(
    mut ui: NonSendMut<Ui>,
    mut hud: NonSendMut<DebugHud>,
    time: Res<RealTime>,
    diagnostics: Res<RenderDiagnostics>,
    layers: Res<DebugDrawLayers>,
    assets: Res<AssetEvents>,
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
    if let Some(id) = hud.inspector.mounted {
        let hit = hud.inspect_pointer(&ui);
        if let Some(mut document) = ui.document_mut(id) {
            write_inspector(document.data_mut(), hit);
        }
    }
}

impl DebugHud {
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
                    "height",
                    UiValue::F64((span.as_secs_f64() * 800.0).clamp(2.0, 28.0).round()),
                )
            })
            .collect();
        set(data, "samples", UiValue::List(samples));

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
                    row(index, "label", text(name))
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

    fn inspect_pointer(&self, ui: &Ui) -> Option<Inspection> {
        let (window, point) = self.pointer?;
        let surfaces = ui.surfaces.borrow();
        for (&id, surface) in surfaces.iter().rev() {
            if Some(id) == self.inspector.mounted
                || Some(id) == self.metrics.mounted
                || !matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                || surface.presented.is_none_or(|frame| frame.window != window)
            {
                continue;
            }
            let tree = surface.document.tree();
            let root = surface.document.root();
            let Some(node) = tree
                .inspect_hit_test(root, point.to_array())
                .filter(|node| *node != root)
            else {
                continue;
            };
            let Some(bounds) = tree.visual_bounds(node) else {
                continue;
            };
            let name = tree
                .key(node)
                .or_else(|| {
                    Some(match tree.kind(node)? {
                        NodeKind::Box => "Box",
                        NodeKind::Text(_) => "Text",
                        NodeKind::RichText(_) => "Rich text",
                        NodeKind::Sprite { .. } => "Sprite",
                        NodeKind::Viewport { .. } => "Viewport",
                        NodeKind::Custom { .. } => "Custom quad",
                        NodeKind::Icon(_) => "Icon",
                    })
                })
                .unwrap_or("Node");
            return Some(Inspection {
                name: format!("{name}  |  {id:?}"),
                bounds: [bounds.x, bounds.y, bounds.width, bounds.height],
            });
        }
        None
    }
}

struct Inspection {
    name: String,
    bounds: [f32; 4],
}

fn write_inspector(data: &mut DataStore, inspection: Option<Inspection>) {
    set(data, "has_hit", UiValue::Bool(inspection.is_some()));
    let Some(inspection) = inspection else {
        set(data, "node", text("Point at a game UI element"));
        set(data, "rect", text(""));
        return;
    };
    set(data, "node", text(inspection.name));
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

fn row(index: usize, field: &str, value: UiValue) -> UiValue {
    UiValue::Object(Arc::new(BTreeMap::from([
        ("id".into(), UiValue::I64(index as i64)),
        (field.into(), value),
    ])))
}

fn set(data: &mut DataStore, name: &str, value: UiValue) {
    let path = data.path(name);
    let _ = data.set(path, value);
}

fn text(value: impl Into<Arc<str>>) -> UiValue {
    UiValue::Str(value.into())
}
