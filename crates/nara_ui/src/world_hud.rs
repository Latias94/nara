//! Shared, screen-aligned game HUD. Offsets and velocities are in world units.
//! A 2D view ignores Z. Anchors use window points or offscreen target pixels.
//! Element sizes are physical pixels, independent of the world canvas scale.
use nara_window::{PrimaryWindowId, Window};
use std::sync::{Arc, Mutex};

use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{
    Commands, Component, Entity, IntoScheduleConfigs, Local, ParamSet, Query, Res, ResMut,
    Resource, With, World, bevy_ecs::query::Or,
};
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewMapping, WorldCanvasFrame,
    view::{RenderExtractSet, ViewEntityTransform2d},
};
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, SpatialConsumerSet, SpatialExtractSet,
};

use crate::{RenderLayers, UiValue, binding::UiBindingSet};

#[derive(Component, Debug, Clone)]
pub struct WorldLabel {
    pub text: Arc<str>,
    pub offset: Vec3,
    pub max_distance: f32,
    pub screen_size: f32,
    pub color: Color,
    pub visible: bool,
}

impl WorldLabel {
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            offset: Vec3::ZERO,
            max_distance: f32::INFINITY,
            screen_size: 16.0,
            color: Color::WHITE,
            visible: true,
        }
    }
}

#[derive(Component, Debug, Clone, Copy)]
pub struct WorldBar {
    pub value: f32,
    pub width: f32,
    pub height: f32,
    pub offset: Vec3,
    pub fill_color: Color,
    pub background_color: Color,
    pub max_distance: f32,
    pub visible: bool,
}

impl WorldBar {
    pub fn health() -> Self {
        Self {
            value: 1.0,
            width: 72.0,
            height: 6.0,
            offset: Vec3::ZERO,
            fill_color: Color::srgb(0.22, 0.85, 0.44),
            background_color: Color::BLACK.with_alpha(0.7),
            max_distance: f32::INFINITY,
            visible: true,
        }
    }

    pub fn fraction(&self) -> f32 {
        if self.value.is_nan() {
            0.0
        } else {
            self.value.clamp(0.0, 1.0)
        }
    }
}

/// Moves relative to the host transform. Expiration removes only this component.
#[derive(Component, Debug, Clone)]
pub struct FloatingText {
    pub text: Arc<str>,
    pub color: Color,
    pub velocity: Vec3,
    pub lifetime_secs: f32,
    pub elapsed_secs: f32,
    pub fade_out: bool,
}

impl FloatingText {
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            color: Color::WHITE,
            velocity: Vec3::Y,
            lifetime_secs: 1.0,
            elapsed_secs: 0.0,
            fade_out: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorldHudContent {
    Label {
        text: Arc<str>,
        color: Color,
        screen_size: f32,
    },
    Bar {
        value: f32,
        size: Vec2,
        fill_color: Color,
        background_color: Color,
    },
    FloatingText {
        text: Arc<str>,
        color: Color,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedWorldHudItem {
    pub entity: Entity,
    pub view: RenderViewId,
    pub target: RenderTarget,
    /// Clamped center in logical window points (target pixels for offscreen views).
    pub position: Vec2,
    pixels_per_point: f32,
    pub content: WorldHudContent,
}

/// Candidate projections for binding and successful presentations for input consumers.
#[derive(Resource, Debug, Default)]
pub struct ProjectedWorldHud {
    items: Vec<ProjectedWorldHudItem>,
    ranges: std::collections::HashMap<RenderViewId, std::ops::Range<usize>>,
    rows: Mutex<std::collections::HashMap<RenderViewId, CachedRows>>,
    #[cfg(feature = "wgpu")]
    presented: Mutex<std::collections::HashMap<RenderTarget, HudPresentation>>,
}

#[cfg(feature = "wgpu")]
use nara_render_core::{RenderFramePacket, RenderImageRegistration, RenderPresentationStamp};

#[cfg(feature = "wgpu")]
#[derive(Debug)]
pub(crate) struct HudPresentation {
    stamp: RenderPresentationStamp,
    registration: Option<RenderImageRegistration>,
    views: std::collections::HashMap<RenderViewId, Arc<[ProjectedWorldHudItem]>>,
}

#[cfg(feature = "wgpu")]
impl ProjectedWorldHud {
    /// The last successfully displayed rows for this physical target and exact view.
    /// An empty slice denotes a visible view without labels. A stale stamp returns None.
    pub fn presented_items(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        stamp: RenderPresentationStamp,
    ) -> Option<Arc<[ProjectedWorldHudItem]>> {
        let presentations = self
            .presented
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = presentations.get(&target)?;
        if current.stamp != stamp
            || current
                .registration
                .as_ref()
                .is_some_and(|registration| !registration.is_live())
        {
            return None;
        }
        current.views.get(&view).cloned()
    }

    pub(crate) fn capture(&self, frame: &RenderFramePacket) -> HudPresentation {
        let target = frame.target().logical_id();
        let views = frame
            .composited_views()
            .iter()
            .map(|view| {
                let rows = self
                    .items_for_view(view.id)
                    .iter()
                    .cloned()
                    .map(|mut item| {
                        item.target = target;
                        item
                    })
                    .collect();
                (view.id, rows)
            })
            .collect();
        HudPresentation {
            stamp: frame.presentation_stamp(),
            registration: frame.image_registration().cloned(),
            views,
        }
    }

    pub(crate) fn present(&self, target: RenderTarget, snapshot: HudPresentation) {
        let mut presented = self
            .presented
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        presented.retain(|_, current| {
            current
                .registration
                .as_ref()
                .is_none_or(RenderImageRegistration::is_live)
        });
        presented.insert(target, snapshot);
    }

    pub(crate) fn retire(&self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        let mut presented = self
            .presented
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if stamp.is_none_or(|stamp| {
            presented
                .get(&target)
                .is_some_and(|current| current.stamp == stamp)
        }) {
            presented.remove(&target);
        }
    }

    pub(crate) fn clear_presentations(&self) {
        self.presented
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
}

#[derive(Debug)]
struct CachedRows {
    scale: f32,
    value: UiValue,
}

impl ProjectedWorldHud {
    /// Current extraction in view, entity, then component order. These candidates
    /// can still be discarded. Use presented_items to pair a read with world input.
    pub fn items(&self) -> &[ProjectedWorldHudItem] {
        &self.items
    }

    /// Projection emits a contiguous run for each view, in extraction order.
    pub fn items_for_view(&self, view: RenderViewId) -> &[ProjectedWorldHudItem] {
        self.ranges
            .get(&view)
            .map_or(&[], |range| &self.items[range.clone()])
    }

    fn publish(&mut self, next: &mut Vec<ProjectedWorldHudItem>) {
        let cache = self
            .rows
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for run in next.chunk_by(|a, b| a.view == b.view) {
            let view = run[0].view;
            if self
                .ranges
                .get(&view)
                .is_none_or(|range| &self.items[range.clone()] != run)
            {
                cache.remove(&view);
            }
        }
        self.ranges.clear();
        for (index, item) in next.iter().enumerate() {
            self.ranges.entry(item.view).or_insert(index..index).end = index + 1;
        }
        cache.retain(|view, _| self.ranges.contains_key(view));
        std::mem::swap(&mut self.items, next);
    }

    /// One keyed Fret list per view. Divide physical pixels by the overlay's scale.
    /// Declare the Fret struct in wire order: id and kind (String), x and y (Number),
    /// text (String), color (Color), font_size, width, height and value (Number),
    /// then background (Color). Compiled Fret rows use positional fields.
    pub fn overlay_rows(&self, view: RenderViewId, scale: f32) -> UiValue {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        // Keep only the most recent scale for each nonempty view.
        let mut cache = self.rows.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(row) = cache.get(&view).filter(|row| row.scale == scale) {
            return row.value.clone();
        }
        let pixels = |value: f32| UiValue::F64(f64::from(value) / f64::from(scale));
        let tint = |color: Color| {
            UiValue::Color(fret_render::Color::from_linear(
                color.r, color.g, color.b, color.a,
            ))
        };
        let rows = self
            .items_for_view(view)
            .iter()
            .map(|item| {
                let (kind, text, color, font_size, size, value, background) = match &item.content {
                    WorldHudContent::Label {
                        text,
                        color,
                        screen_size,
                    } => (
                        "label",
                        text.as_ref(),
                        *color,
                        *screen_size,
                        Vec2::ZERO,
                        0.0,
                        Color::TRANSPARENT,
                    ),
                    WorldHudContent::FloatingText { text, color } => (
                        "floating",
                        text.as_ref(),
                        *color,
                        16.0,
                        Vec2::ZERO,
                        0.0,
                        Color::TRANSPARENT,
                    ),
                    WorldHudContent::Bar {
                        value,
                        size,
                        fill_color,
                        background_color,
                    } => (
                        "bar",
                        "",
                        *fill_color,
                        0.0,
                        *size,
                        *value,
                        *background_color,
                    ),
                };
                UiValue::List(
                    [
                        UiValue::Str(format!("{}-{kind}", item.entity.to_bits()).into()),
                        UiValue::Str(kind.into()),
                        pixels(item.position.x * item.pixels_per_point),
                        pixels(item.position.y * item.pixels_per_point),
                        UiValue::Str(text.into()),
                        tint(color),
                        pixels(font_size),
                        pixels(size.x),
                        pixels(size.y),
                        UiValue::F64(f64::from(value)),
                        tint(background),
                    ]
                    .into(),
                )
            })
            .collect();
        let value = UiValue::List(rows);
        if matches!(&value, UiValue::List(rows) if !rows.is_empty()) {
            cache.insert(
                view,
                CachedRows {
                    scale,
                    value: value.clone(),
                },
            );
        }
        value
    }
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.init_resource::<ProjectedWorldHud>()?
        .add_systems(
            CoreStage::PostUpdate,
            advance_floating_text.in_set(SpatialConsumerSet::FloatingText),
        )?
        .add_systems(
            CoreStage::Extract,
            queue_world_hud
                .in_set(crate::UiExtractSet::SyncOverlays)
                .in_set(SpatialExtractSet::PublishViews)
                .after(RenderExtractSet::Views)
                .before(UiBindingSet),
        )
}

fn queue_world_hud(mut commands: Commands) {
    commands.run_system_cached(collect_world_hud);
}

fn advance_floating_text(
    mut commands: Commands,
    time: Res<VirtualTime>,
    mut texts: Query<(Entity, &mut FloatingText)>,
) {
    for (entity, mut text) in &mut texts {
        text.elapsed_secs += time.delta_seconds();
        if !text.lifetime_secs.is_finite()
            || !(0.0..text.lifetime_secs).contains(&text.elapsed_secs)
        {
            commands.entity(entity).remove::<FloatingText>();
        }
    }
}

struct Projection<'a> {
    view: &'a ExtractedView,
    eye: Option<Vec3>,
    min: Vec2,
    max: Vec2,
    canvas: Option<WorldCanvasFrame>,
    pixels_per_point: f32,
}

impl<'a> Projection<'a> {
    fn new(
        view: &'a ExtractedView,
        canvas: Option<WorldCanvasFrame>,
        pixels_per_point: f32,
    ) -> Self {
        let eye = match view.mapping {
            ViewMapping::TwoD(mapping) => Some(mapping.clip_to_world(Vec2::ZERO).extend(0.0)),
            ViewMapping::ThreeD(mapping) => mapping.camera_world_position().or_else(|| {
                let origin = mapping.clip_to_world_matrix().z_axis;
                (origin.w != 0.0).then(|| origin.truncate() / origin.w)
            }),
        }
        .filter(|eye| eye.is_finite());
        let viewport = view.viewport;
        let min = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
        let max = min
            + Vec2::new(
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            );
        Self {
            view,
            eye,
            min,
            max,
            canvas,
            pixels_per_point,
        }
    }

    fn project(&self, point: Vec3, max_distance: f32) -> Option<Vec2> {
        if max_distance.is_nan() || max_distance < 0.0 {
            return None;
        }
        let pixel = match self.view.mapping {
            ViewMapping::TwoD(_) => {
                let point = point.truncate();
                if !point.is_finite() || point.distance(self.eye?.truncate()) > max_distance {
                    return None;
                }
                self.view.world_to_viewport(point)?
            }
            ViewMapping::ThreeD(_) => {
                if !point.is_finite()
                    || (max_distance.is_finite() && point.distance(self.eye?) > max_distance)
                {
                    return None;
                }
                let pixel = self.view.world_to_viewport_3d(point)?;
                if !(-1e-5..=1.00001).contains(&pixel.z) {
                    return None;
                }
                pixel.truncate()
            }
        };
        if !pixel.is_finite() {
            return None;
        }
        let pixel = pixel.clamp(self.min, self.max);
        let Some(canvas) = self.canvas else {
            return Some(pixel / self.pixels_per_point);
        };
        let extent = canvas.extent();
        let uv = pixel / Vec2::new(extent.width as f32, extent.height as f32);
        let mapping = canvas.mapping();
        // HUD anchors can sit on the closed far edge. Input uses half-open UVs.
        let mut point = mapping.uv_to_panel(uv.min(Vec2::splat(1.0_f32.next_down())).to_array())?;
        for axis in 0..2 {
            if uv[axis] >= 1.0 {
                point[axis] = mapping.content_rect().max[axis];
            }
        }
        Some(Vec2::from_array(point))
    }
}

type HudSource<'a> = (
    Entity,
    &'a GlobalTransform,
    Option<&'a InheritedVisibility>,
    Option<&'a RenderLayers>,
    Option<&'a WorldLabel>,
    Option<&'a WorldBar>,
    Option<&'a FloatingText>,
);
type HasHud = Or<(With<WorldLabel>, With<WorldBar>, With<FloatingText>)>;

fn collect_world_hud(
    views: Option<Res<ExtractedViews>>,
    presentation: Option<Res<nara_render_data::CameraPresentationPoses>>,
    sources: Query<HudSource, HasHud>,
    (windows, primary): (Query<&Window>, Option<Res<PrimaryWindowId>>),
    mut scratch: Local<Vec<ProjectedWorldHudItem>>,
    mut access: ParamSet<(&World, ResMut<ProjectedWorldHud>)>,
) {
    let world = access.p0();
    let resolve = world.get_resource::<ViewEntityTransform2d>();
    let primary = primary.map(|primary| primary.0);
    let canvas = views.as_ref().and_then(|views| views.world_canvas());
    for view in views.iter().flat_map(|views| views.as_slice()) {
        if view.viewport.extent().is_empty() {
            continue;
        }
        let layers = RenderLayers::from(view.view_layers);
        let window = view.target.window_id(primary);
        let resolution = window
            .and_then(|id| windows.iter().find(|window| window.id == id))
            .map(|window| window.resolution);
        let frame = match (canvas, window) {
            (Some(canvas), Some(_)) => {
                let Some(frame) =
                    resolution.and_then(|resolution| WorldCanvasFrame::new(canvas, resolution))
                else {
                    continue;
                };
                Some(frame)
            }
            _ => None,
        };
        let pixels_per_point = resolution.map_or(1.0, |resolution| resolution.scale_factor as f32);
        if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
            continue;
        }
        let projection = Projection::new(view, frame, pixels_per_point);
        let start = scratch.len();
        for (entity, transform, visibility, source_layers, label, bar, floating) in &sources {
            if visibility.is_some_and(|visible| !visible.get())
                || !layers.intersects(source_layers.copied().unwrap_or_default())
            {
                continue;
            }
            let origin = if view.mapping_2d().is_some()
                && let Some(resolve) = resolve
            {
                let Some(pose) = (resolve.0)(world, entity, view) else {
                    continue;
                };
                pose.translation.extend(0.0)
            } else {
                presentation
                    .as_deref()
                    .map_or_else(
                        || transform.affine(),
                        |poses| poses.resolve(entity, transform),
                    )
                    .translation
                    .into()
            };
            let mut push = |position, content| {
                scratch.push(ProjectedWorldHudItem {
                    pixels_per_point,
                    entity,
                    view: view.id,
                    target: view.target,
                    position,
                    content,
                })
            };
            if let Some(label) = label
                && label.visible
                && !label.text.is_empty()
                && label.screen_size.is_finite()
                && label.screen_size > 0.0
                && let Some(position) =
                    projection.project(origin + label.offset, label.max_distance)
            {
                push(
                    position,
                    WorldHudContent::Label {
                        text: label.text.clone(),
                        color: label.color,
                        screen_size: label.screen_size,
                    },
                );
            }
            if let Some(bar) = bar
                && bar.visible
                && bar.width.is_finite()
                && bar.height.is_finite()
                && bar.width > 0.0
                && bar.height > 0.0
                && let Some(position) = projection.project(origin + bar.offset, bar.max_distance)
            {
                push(
                    position,
                    WorldHudContent::Bar {
                        value: bar.fraction(),
                        size: Vec2::new(bar.width, bar.height),
                        fill_color: bar.fill_color,
                        background_color: bar.background_color,
                    },
                );
            }
            if let Some(text) = floating
                && !text.text.is_empty()
                && (0.0..text.lifetime_secs).contains(&text.elapsed_secs)
                && let Some(position) =
                    projection.project(origin + text.velocity * text.elapsed_secs, f32::INFINITY)
            {
                let alpha = if text.fade_out {
                    1.0 - text.elapsed_secs / text.lifetime_secs
                } else {
                    1.0
                };
                push(
                    position,
                    WorldHudContent::FloatingText {
                        text: text.text.clone(),
                        color: text.color.with_alpha(text.color.a * alpha),
                    },
                );
            }
        }
        scratch[start..].sort_unstable_by_key(|item| {
            (
                item.entity,
                match item.content {
                    WorldHudContent::Label { .. } => 0,
                    WorldHudContent::Bar { .. } => 1,
                    WorldHudContent::FloatingText { .. } => 2,
                },
            )
        });
    }
    let mut hud = access.p1();
    if hud.items != *scratch {
        hud.publish(&mut scratch);
    }
    scratch.clear();
}
