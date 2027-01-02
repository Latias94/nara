//! Paradox / Baldur's Gate 3 style nested hover-lock tooltip stack.
//!
//! Provides a framework-grounded glossary catalog, `[[term]]` / `[[id|label]]` inline link
//! extraction bridging into `DialogueRichContent` / `RichInlineCatalog`, dwell-to-lock and
//! instant-lock (`Alt` / middle-click) state transitions, ancestor cycle detection, viewport-safe
//! placement with parent-avoidance & safe-corridor awareness, window/seat ownership, and unified
//! pointer/motion/wheel capture gating so unlocked passive tooltips never steal tactical camera
//! controls while locked tooltips prevent zoom/pan/orbit bleed.
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::Range,
    sync::Arc,
};

use fret_core::text::{RichInlineBinding, RichInlineCatalog, RichInlinePart, RichTokenVisual};
use fret_render::{Color, Rect};
use nara_app::{App, CoreStage, FrameIntent, PluginError, RealTime};
use nara_ecs::{Entity, IntoScheduleConfigs, Res, ResMut, Resource};
use nara_input::{
    ButtonTransitionPhase, InputConsumptionOwner, InputEdgeKind, InputFrame, InputPointerId,
    InputSeatId, InputSet, InputWindowEvent, KeyCode, MouseButton,
};
use nara_window::WindowId;

use crate::DialogueRichContent;

/// One parsed fragment of glossary-annotated text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlossarySegment<'a> {
    Text(&'a str),
    Link { id: &'a str, label: &'a str },
}

/// Byte spans for one extracted `[[term]]` or `[[id|label]]` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlossaryLinkSpan {
    pub id: String,
    pub label: String,
    /// UTF-8 byte range in [`GlossaryParsedText::display_text`].
    pub display_byte_range: Range<usize>,
    /// UTF-8 byte range in the original source markup.
    pub source_byte_range: Range<usize>,
}

/// Result of parsing `[[term]]` and `[[id|label]]` glossary markup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlossaryParsedText<'a> {
    pub segments: Vec<GlossarySegment<'a>>,
    pub links: Vec<GlossaryLinkSpan>,
    pub display_text: String,
}

impl<'a> GlossaryParsedText<'a> {
    /// Converts parsed segments into Fret [`RichInlinePart`] items ready for
    /// [`DialogueRichContent::assemble`] and [`RichInlineCatalog`].
    ///
    /// Note: when an occurrence overrides the default entry title via `[[id|custom_label]]`,
    /// prefer [`TooltipGlossaryCatalog::assemble_rich_body`] so the explicit display label is
    /// preserved in both the rendered badge and accessible text.
    #[must_use]
    pub fn to_rich_inline_parts(&self) -> Vec<RichInlinePart<'a>> {
        self.segments
            .iter()
            .map(|segment| match *segment {
                GlossarySegment::Text(text) => RichInlinePart::Text(text),
                GlossarySegment::Link { id, .. } => RichInlinePart::Inline(id),
            })
            .collect()
    }
}

/// Extracts `[[term]]` and `[[id|label]]` glossary links without dropping malformed fragments.
///
/// Rejects unmatched `[` or `]` inside link bodies (for example `[[[term]]]`) and preserves
/// malformed fragments verbatim in `display_text`.
#[must_use]
pub fn extract_glossary_links(text: &str) -> GlossaryParsedText<'_> {
    let mut segments = Vec::new();
    let mut links = Vec::new();
    let mut display_text = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_open) = text[cursor..].find("[[") {
        let open = cursor + rel_open;
        if open > cursor {
            let literal = &text[cursor..open];
            segments.push(GlossarySegment::Text(literal));
            display_text.push_str(literal);
        }
        // Reject runs of 3+ opening brackets (`[[[term]]]`) as malformed literal text.
        let mut open_end = open;
        while text.as_bytes().get(open_end) == Some(&b'[') {
            open_end += 1;
        }
        if open_end - open > 2 {
            let literal = &text[open..open_end];
            segments.push(GlossarySegment::Text(literal));
            display_text.push_str(literal);
            cursor = open_end;
            continue;
        }

        let body_start = open + 2;
        let Some(rel_close) = text[body_start..].find("]]") else {
            let tail = &text[open..];
            segments.push(GlossarySegment::Text(tail));
            display_text.push_str(tail);
            return GlossaryParsedText {
                segments,
                links,
                display_text,
            };
        };
        let close = body_start + rel_close;
        // Reject runs of 3+ closing brackets (`[[term]]]`) as malformed literal text.
        let mut close_end = close;
        while text.as_bytes().get(close_end) == Some(&b']') {
            close_end += 1;
        }
        let inner = &text[body_start..close];
        let has_nested_brackets =
            inner.contains('[') || inner.contains(']') || (close_end - close > 2);
        let parsed = if has_nested_brackets || inner.is_empty() {
            None
        } else if let Some((id, label)) = inner.split_once('|') {
            let id = id.trim();
            let label = label.trim();
            (!id.is_empty() && !label.is_empty()).then_some((id, label))
        } else {
            let term = inner.trim();
            (!term.is_empty()).then_some((term, term))
        };

        if let Some((id, label)) = parsed {
            let display_start = display_text.len();
            display_text.push_str(label);
            let display_end = display_text.len();
            segments.push(GlossarySegment::Link { id, label });
            links.push(GlossaryLinkSpan {
                id: id.to_owned(),
                label: label.to_owned(),
                display_byte_range: display_start..display_end,
                source_byte_range: open..close + 2,
            });
            cursor = close + 2;
        } else if close_end - close > 2 && !inner.contains('[') && !inner.contains(']') {
            // Preserve the entire `[[term]]]` malformed token literally.
            let literal = &text[open..close_end];
            segments.push(GlossarySegment::Text(literal));
            display_text.push_str(literal);
            cursor = close_end;
        } else {
            // Preserve invalid markup literally and advance past `[[`.
            let literal = &text[open..body_start];
            segments.push(GlossarySegment::Text(literal));
            display_text.push_str(literal);
            cursor = body_start;
        }
    }

    if cursor < text.len() {
        let tail = &text[cursor..];
        segments.push(GlossarySegment::Text(tail));
        display_text.push_str(tail);
    }

    GlossaryParsedText {
        segments,
        links,
        display_text,
    }
}

/// Visual emphasis tone for structured tooltip stat rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TooltipStatTone {
    #[default]
    Neutral,
    Positive,
    Negative,
    Warning,
    Highlight,
}

/// Structured stat row shown inside a glossary tooltip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TooltipStatField {
    pub label: String,
    pub value: String,
    pub tone: TooltipStatTone,
}

impl TooltipStatField {
    #[must_use]
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            tone: TooltipStatTone::Neutral,
        }
    }

    #[must_use]
    pub fn with_tone(mut self, tone: TooltipStatTone) -> Self {
        self.tone = tone;
        self
    }
}

/// Context passed to dynamic glossary stat callbacks (e.g. hovered unit or tile state).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TooltipEvalContext {
    pub subject_entity: Option<Entity>,
    pub tags: BTreeMap<String, String>,
}

impl TooltipEvalContext {
    #[must_use]
    pub fn with_entity(mut self, entity: Entity) -> Self {
        self.subject_entity = Some(entity);
        self
    }

    #[must_use]
    pub fn with_tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.tags.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.get(key).map(String::as_str)
    }
}

type StatResolverFn = dyn Fn(&TooltipEvalContext) -> Vec<TooltipStatField> + Send + Sync;

/// Cloneable dynamic stat resolver callback for a glossary entry.
#[derive(Clone)]
pub struct TooltipStatResolver(Arc<StatResolverFn>);

impl fmt::Debug for TooltipStatResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TooltipStatResolver(<fn>)")
    }
}

impl TooltipStatResolver {
    #[must_use]
    pub fn new(
        resolver: impl Fn(&TooltipEvalContext) -> Vec<TooltipStatField> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(resolver))
    }

    #[must_use]
    pub fn evaluate(&self, context: &TooltipEvalContext) -> Vec<TooltipStatField> {
        (self.0)(context)
    }
}

/// Structured glossary definition supporting nested `[[term]]` body links and dynamic stats.
#[derive(Clone, Debug)]
pub struct TooltipGlossaryEntry {
    pub id: String,
    pub title: String,
    pub body: String,
    pub icon_tag: Option<String>,
    pub static_stats: Vec<TooltipStatField>,
    pub dynamic_stats: Option<TooltipStatResolver>,
}

impl TooltipGlossaryEntry {
    #[must_use]
    pub fn new(id: impl Into<String>, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: body.into(),
            icon_tag: None,
            static_stats: Vec::new(),
            dynamic_stats: None,
        }
    }

    #[must_use]
    pub fn with_icon(mut self, icon_tag: impl Into<String>) -> Self {
        self.icon_tag = Some(icon_tag.into());
        self
    }

    #[must_use]
    pub fn with_stat(mut self, stat: TooltipStatField) -> Self {
        self.static_stats.push(stat);
        self
    }

    #[must_use]
    pub fn with_dynamic_stats(
        mut self,
        resolver: impl Fn(&TooltipEvalContext) -> Vec<TooltipStatField> + Send + Sync + 'static,
    ) -> Self {
        self.dynamic_stats = Some(TooltipStatResolver::new(resolver));
        self
    }

    /// Parses all nested `[[term]]` / `[[id|label]]` links inside this entry's body.
    #[must_use]
    pub fn parsed_body(&self) -> GlossaryParsedText<'_> {
        extract_glossary_links(&self.body)
    }

    /// Evaluates static stats followed by any dynamic stat callback rows.
    #[must_use]
    pub fn resolve_stats(&self, context: &TooltipEvalContext) -> Vec<TooltipStatField> {
        let mut stats = self.static_stats.clone();
        if let Some(resolver) = &self.dynamic_stats {
            stats.extend(resolver.evaluate(context));
        }
        stats
    }
}

/// ECS resource mapping glossary identifiers (e.g. `"火烧连营"`, `"破防"`, `"断粮"`) to entries.
#[derive(Clone, Debug, Default, Resource)]
pub struct TooltipGlossaryCatalog {
    entries: BTreeMap<String, TooltipGlossaryEntry>,
}

impl TooltipGlossaryCatalog {
    pub fn register(&mut self, entry: TooltipGlossaryEntry) -> Option<TooltipGlossaryEntry> {
        self.entries.insert(entry.id.clone(), entry)
    }

    pub fn remove(&mut self, id: &str) -> Option<TooltipGlossaryEntry> {
        self.entries.remove(id)
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&TooltipGlossaryEntry> {
        self.entries.get(id)
    }

    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Evaluates static and dynamic stats for a registered glossary entry.
    #[must_use]
    pub fn resolve_stats(&self, id: &str, context: &TooltipEvalContext) -> Vec<TooltipStatField> {
        self.entries
            .get(id)
            .map_or_else(Vec::new, |entry| entry.resolve_stats(context))
    }

    /// Builds a [`RichInlineCatalog`] containing pill/keycap inline bindings for every registered
    /// glossary entry so tooltip bodies can be rendered through [`DialogueRichContent`].
    #[must_use]
    pub fn build_rich_inline_catalog(
        &self,
        badge_height: f32,
        fill: Color,
        ink: Color,
    ) -> RichInlineCatalog {
        let height = sanitize_badge_height(badge_height);
        let mut catalog = RichInlineCatalog::default();
        for (id, entry) in &self.entries {
            if let Some(binding) = make_glossary_badge_binding(&entry.title, height, fill, ink) {
                catalog.register(id.clone(), binding);
            }
        }
        catalog
    }

    /// Assembles a glossary entry's body with inline links resolved through `inline_catalog`,
    /// preserving per-occurrence explicit `[[id|custom_label]]` labels in both the rendered badge
    /// and accessible text so semantic text matches `parsed_body().display_text`.
    #[must_use]
    pub fn assemble_rich_body(
        &self,
        id: &str,
        inline_catalog: &RichInlineCatalog,
    ) -> Option<DialogueRichContent> {
        let entry = self.entries.get(id)?;
        let parsed = entry.parsed_body();
        let mut effective_catalog = inline_catalog.clone();
        let mut owned_keys: Vec<Option<String>> = Vec::with_capacity(parsed.segments.len());

        for (index, segment) in parsed.segments.iter().enumerate() {
            match *segment {
                GlossarySegment::Text(_) => owned_keys.push(None),
                GlossarySegment::Link { id: link_id, label } => {
                    let base = inline_catalog.get(link_id)?;
                    let base_alt = base.token(0).alt().to_owned();
                    if base_alt == label {
                        owned_keys.push(Some(link_id.to_owned()));
                    } else {
                        let override_key = format!("__glossary_label_{index}_{link_id}");
                        let height = base.token(0).size()[1];
                        let (fill, ink) = match base.visual() {
                            RichTokenVisual::Keycap { fill, ink, .. } => (*fill, *ink),
                            _ => (Color::BLACK, Color::WHITE),
                        };
                        let binding = make_glossary_badge_binding(label, height, fill, ink)?;
                        effective_catalog.register(override_key.clone(), binding);
                        owned_keys.push(Some(override_key));
                    }
                }
            }
        }

        let parts: Vec<RichInlinePart<'_>> = parsed
            .segments
            .iter()
            .zip(&owned_keys)
            .map(|(segment, key)| match (segment, key.as_deref()) {
                (GlossarySegment::Text(text), _) => RichInlinePart::Text(text),
                (GlossarySegment::Link { .. }, Some(binding_key)) => {
                    RichInlinePart::Inline(binding_key)
                }
                (GlossarySegment::Link { id: link_id, .. }, None) => {
                    RichInlinePart::Inline(link_id)
                }
            })
            .collect();
        DialogueRichContent::assemble(&effective_catalog, parts)
    }
}

fn sanitize_badge_height(badge_height: f32) -> f32 {
    if badge_height.is_finite() && badge_height > 0.0 {
        badge_height.clamp(8.0, 256.0)
    } else {
        20.0
    }
}

fn make_glossary_badge_binding(
    label: &str,
    height: f32,
    fill: Color,
    ink: Color,
) -> Option<RichInlineBinding> {
    let height = sanitize_badge_height(height);
    let char_width = height * 0.72;
    let width = (height * 0.6 + label.chars().count() as f32 * char_width).max(height);
    RichInlineBinding::new(
        [width, height],
        label,
        RichTokenVisual::Keycap {
            caption: label.into(),
            fill,
            ink,
        },
    )
}

/// Logical-pixel axis-aligned rectangle used by tooltip anchors, frames, and safe corridors.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TooltipRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl TooltipRect {
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub const fn from_size(width: f32, height: f32) -> Self {
        Self::new(0.0, 0.0, width, height)
    }

    #[must_use]
    pub fn right(self) -> f32 {
        self.x + self.width.max(0.0)
    }

    #[must_use]
    pub fn bottom(self) -> f32 {
        self.y + self.height.max(0.0)
    }

    #[must_use]
    pub fn contains_point(self, point: [f32; 2]) -> bool {
        let [px, py] = point;
        px.is_finite()
            && py.is_finite()
            && px >= self.x
            && px <= self.right()
            && py >= self.y
            && py <= self.bottom()
    }

    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    #[must_use]
    pub fn to_fret_rect(self) -> Rect {
        Rect::new(self.x, self.y, self.width.max(0.0), self.height.max(0.0))
    }

    #[must_use]
    pub const fn from_fret_rect(rect: Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }

    fn sanitized(self) -> Self {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        Self {
            x: finite(self.x),
            y: finite(self.y),
            width: finite(self.width).max(0.0),
            height: finite(self.height).max(0.0),
        }
    }
}

/// Preferred attachment edge when placing a tooltip next to its anchor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TooltipPlacementSide {
    #[default]
    Right,
    Left,
    Bottom,
    Top,
}

/// Parameters controlling viewport-safe tooltip placement and hover corridors.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TooltipPlacementConfig {
    pub viewport: TooltipRect,
    pub margin: f32,
    pub gap: f32,
    pub preferred_side: TooltipPlacementSide,
    pub corridor_padding: f32,
}

impl Default for TooltipPlacementConfig {
    fn default() -> Self {
        Self {
            viewport: TooltipRect::from_size(1280.0, 720.0),
            margin: 8.0,
            gap: 6.0,
            preferred_side: TooltipPlacementSide::Right,
            corridor_padding: 12.0,
        }
    }
}

/// Output of [`solve_tooltip_rect`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TooltipPlacementResult {
    pub rect: TooltipRect,
    pub side: TooltipPlacementSide,
    pub flipped_horizontal: bool,
    pub flipped_vertical: bool,
    pub clamped: bool,
    /// Safe hover corridor connecting anchor and placed tooltip so pointer traversal stays stable.
    pub corridor: TooltipRect,
}

/// Places a tooltip next to `anchor`, flipping horizontally/vertically and clamping strictly
/// inside `config.viewport` with margin and safe-corridor awareness.
#[must_use]
pub fn solve_tooltip_rect(
    anchor: TooltipRect,
    tooltip_size: [f32; 2],
    config: &TooltipPlacementConfig,
) -> TooltipPlacementResult {
    solve_tooltip_rect_avoiding(anchor, None, tooltip_size, config)
}

/// Places a nested child tooltip aligned with `link_anchor` while preferring the outer edge of
/// `parent_rect` so the child cascades cleanly without covering its parent frame.
#[must_use]
pub fn solve_tooltip_rect_avoiding(
    anchor: TooltipRect,
    parent_rect: Option<TooltipRect>,
    tooltip_size: [f32; 2],
    config: &TooltipPlacementConfig,
) -> TooltipPlacementResult {
    let viewport = config.viewport.sanitized();
    let anchor = anchor.sanitized();
    let reference = parent_rect.map_or(anchor, |parent| {
        let parent = parent.sanitized();
        TooltipRect::new(
            parent.x,
            anchor.y.clamp(parent.y, parent.bottom()),
            parent.width,
            anchor.height.min(parent.height.max(anchor.height)),
        )
    });
    let margin = if config.margin.is_finite() {
        config.margin.max(0.0)
    } else {
        0.0
    };
    let gap = if config.gap.is_finite() {
        config.gap.max(0.0)
    } else {
        0.0
    };
    let corridor_pad = if config.corridor_padding.is_finite() {
        config.corridor_padding.max(0.0)
    } else {
        0.0
    };
    let width = if tooltip_size[0].is_finite() {
        tooltip_size[0].max(0.0)
    } else {
        0.0
    };
    let height = if tooltip_size[1].is_finite() {
        tooltip_size[1].max(0.0)
    } else {
        0.0
    };

    let min_x = viewport.x + margin.min(viewport.width * 0.5);
    let max_right = viewport.right() - margin.min(viewport.width * 0.5);
    let min_y = viewport.y + margin.min(viewport.height * 0.5);
    let max_bottom = viewport.bottom() - margin.min(viewport.height * 0.5);

    let mut flipped_horizontal = false;
    let mut flipped_vertical = false;
    let mut side = config.preferred_side;

    let (raw_x, raw_y) = match config.preferred_side {
        TooltipPlacementSide::Right => {
            let right_x = reference.right() + gap;
            let left_x = reference.x - gap - width;
            let x = if right_x + width <= max_right {
                right_x
            } else if left_x >= min_x || (reference.x - min_x) > (max_right - reference.right()) {
                side = TooltipPlacementSide::Left;
                flipped_horizontal = true;
                left_x
            } else {
                right_x
            };
            let y = if anchor.y + height <= max_bottom {
                anchor.y
            } else {
                let bottom_aligned = anchor.bottom() - height;
                if bottom_aligned >= min_y {
                    flipped_vertical = true;
                    bottom_aligned
                } else {
                    anchor.y
                }
            };
            (x, y)
        }
        TooltipPlacementSide::Left => {
            let left_x = reference.x - gap - width;
            let right_x = reference.right() + gap;
            let x = if left_x >= min_x {
                left_x
            } else if right_x + width <= max_right
                || (max_right - reference.right()) > (reference.x - min_x)
            {
                side = TooltipPlacementSide::Right;
                flipped_horizontal = true;
                right_x
            } else {
                left_x
            };
            let y = if anchor.y + height <= max_bottom {
                anchor.y
            } else {
                let bottom_aligned = anchor.bottom() - height;
                if bottom_aligned >= min_y {
                    flipped_vertical = true;
                    bottom_aligned
                } else {
                    anchor.y
                }
            };
            (x, y)
        }
        TooltipPlacementSide::Bottom => {
            let below_y = reference.bottom() + gap;
            let above_y = reference.y - gap - height;
            let y = if below_y + height <= max_bottom {
                below_y
            } else if above_y >= min_y || (reference.y - min_y) > (max_bottom - reference.bottom())
            {
                side = TooltipPlacementSide::Top;
                flipped_vertical = true;
                above_y
            } else {
                below_y
            };
            let x = if anchor.x + width <= max_right {
                anchor.x
            } else {
                let right_aligned = anchor.right() - width;
                if right_aligned >= min_x {
                    flipped_horizontal = true;
                    right_aligned
                } else {
                    anchor.x
                }
            };
            (x, y)
        }
        TooltipPlacementSide::Top => {
            let above_y = reference.y - gap - height;
            let below_y = reference.bottom() + gap;
            let y = if above_y >= min_y {
                above_y
            } else if below_y + height <= max_bottom
                || (max_bottom - reference.bottom()) > (reference.y - min_y)
            {
                side = TooltipPlacementSide::Bottom;
                flipped_vertical = true;
                below_y
            } else {
                above_y
            };
            let x = if anchor.x + width <= max_right {
                anchor.x
            } else {
                let right_aligned = anchor.right() - width;
                if right_aligned >= min_x {
                    flipped_horizontal = true;
                    right_aligned
                } else {
                    anchor.x
                }
            };
            (x, y)
        }
    };

    let clamped_width = width.min(viewport.width);
    let clamped_height = height.min(viewport.height);
    let max_x = (max_right - clamped_width).max(viewport.x);
    let max_y = (max_bottom - clamped_height).max(viewport.y);
    let clamp_min_x = if width <= (max_right - min_x) {
        min_x
    } else {
        viewport.x
    };
    let clamp_min_y = if height <= (max_bottom - min_y) {
        min_y
    } else {
        viewport.y
    };

    let x = raw_x.clamp(clamp_min_x, max_x.max(clamp_min_x));
    let y = raw_y.clamp(clamp_min_y, max_y.max(clamp_min_y));
    let clamped = (x - raw_x).abs() > f32::EPSILON
        || (y - raw_y).abs() > f32::EPSILON
        || clamped_width < width
        || clamped_height < height;
    let rect = TooltipRect::new(x, y, clamped_width, clamped_height);
    let corridor = build_safe_corridor(anchor, rect, side, corridor_pad, viewport);

    TooltipPlacementResult {
        rect,
        side,
        flipped_horizontal,
        flipped_vertical,
        clamped,
        corridor,
    }
}

fn build_safe_corridor(
    anchor: TooltipRect,
    tooltip: TooltipRect,
    side: TooltipPlacementSide,
    pad: f32,
    viewport: TooltipRect,
) -> TooltipRect {
    let (left, right, top, bottom) = match side {
        TooltipPlacementSide::Right | TooltipPlacementSide::Left => {
            let gap_l = if tooltip.x >= anchor.right() {
                anchor.right()
            } else {
                tooltip.right()
            };
            let gap_r = if tooltip.x >= anchor.right() {
                tooltip.x
            } else {
                anchor.x
            };
            let (bridge_l, bridge_r) = if gap_r >= gap_l {
                (gap_l - pad, gap_r + pad)
            } else {
                (anchor.x.min(tooltip.x), anchor.right().max(tooltip.right()))
            };
            let t = anchor.y.min(tooltip.y) - pad;
            let b = anchor.bottom().max(tooltip.bottom()) + pad;
            (bridge_l, bridge_r, t, b)
        }
        TooltipPlacementSide::Bottom | TooltipPlacementSide::Top => {
            let t_edge = if tooltip.y >= anchor.bottom() {
                anchor.bottom()
            } else {
                tooltip.bottom()
            };
            let b_edge = if tooltip.y >= anchor.bottom() {
                tooltip.y
            } else {
                anchor.y
            };
            let (bridge_t, bridge_b) = if b_edge >= t_edge {
                (t_edge - pad, b_edge + pad)
            } else {
                (
                    anchor.y.min(tooltip.y),
                    anchor.bottom().max(tooltip.bottom()),
                )
            };
            let l = anchor.x.min(tooltip.x) - pad;
            let r = anchor.right().max(tooltip.right()) + pad;
            (l, r, bridge_t, bridge_b)
        }
    };
    let clamped_l = left.clamp(viewport.x, viewport.right());
    let clamped_r = right.clamp(clamped_l, viewport.right());
    let clamped_t = top.clamp(viewport.y, viewport.bottom());
    let clamped_b = bottom.clamp(clamped_t, viewport.bottom());
    TooltipRect::new(
        clamped_l,
        clamped_t,
        (clamped_r - clamped_l).max(0.0),
        (clamped_b - clamped_t).max(0.0),
    )
}

/// Configuration for [`TooltipStackState`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TooltipStackConfig {
    /// Hover dwell time in seconds before a tooltip automatically locks.
    /// Set to `0.0` to disable dwell auto-lock (instant hotkey lock still works).
    pub lock_dwell_seconds: f32,
    /// Maximum nested tooltip stack depth (clamped to at least 1).
    pub max_depth: usize,
    pub viewport_margin: f32,
    pub frame_gap: f32,
    pub corridor_padding: f32,
    pub preferred_side: TooltipPlacementSide,
    pub default_tooltip_size: [f32; 2],
    /// Decay rate (per second) for `highlight_pulse` after cycle-focus highlights an ancestor.
    pub highlight_decay_rate: f32,
}

impl Default for TooltipStackConfig {
    fn default() -> Self {
        Self {
            lock_dwell_seconds: 0.65,
            max_depth: 6,
            viewport_margin: 8.0,
            frame_gap: 6.0,
            corridor_padding: 12.0,
            preferred_side: TooltipPlacementSide::Right,
            default_tooltip_size: [300.0, 160.0],
            highlight_decay_rate: 2.5,
        }
    }
}

/// One live tooltip frame in the nested stack.
#[derive(Clone, Debug, PartialEq)]
pub struct TooltipFrame {
    pub id: u64,
    pub glossary_id: String,
    pub depth: usize,
    pub anchor: TooltipRect,
    pub requested_size: [f32; 2],
    pub rect: TooltipRect,
    pub corridor: TooltipRect,
    pub side: TooltipPlacementSide,
    pub locked: bool,
    pub dwell_elapsed: f32,
    /// Normalized lock progress in `0.0..=1.0` for UI ring or progress-bar rendering.
    pub lock_progress: f32,
    /// Decaying pulse in `0.0..=1.0` raised when cycle detection focuses this existing frame.
    pub highlight_pulse: f32,
    pub eval_context: TooltipEvalContext,
}

/// Outcome returned when opening a root or nested child tooltip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TooltipSpawnOutcome {
    /// A new frame was pushed (or an existing unlocked frame at the same slot was updated).
    Opened { frame_id: u64, depth: usize },
    /// Cycle detected (`A -> B -> A`): existing ancestor frame was focused and highlighted.
    FocusedExisting { frame_id: u64, depth: usize },
    /// Stack is already at `config.max_depth`.
    DepthLimitReached { max_depth: usize },
    /// Glossary ID was not registered in [`TooltipGlossaryCatalog`].
    UnknownGlossaryId,
    /// Parent frame must be locked before spawning a nested child tooltip.
    ParentNotLocked,
    /// Referenced parent frame ID does not exist in the stack.
    MissingParent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum PointerPresence {
    /// No pointer event has been observed yet (for example in hotkey-only or headless tests).
    #[default]
    Unknown,
    Inside([f32; 2]),
    /// Pointer explicitly left the owning window or lost focus/capture.
    Left,
}

/// ECS resource owning the active nested hover-lock tooltip stack.
#[derive(Clone, Debug, Resource)]
pub struct TooltipStackState {
    pub config: TooltipStackConfig,
    viewport: TooltipRect,
    frames: Vec<TooltipFrame>,
    owner: Option<(WindowId, InputSeatId)>,
    pointer: PointerPresence,
    captured_buttons: BTreeSet<MouseButton>,
    last_tick_frame: Option<u64>,
    next_frame_id: u64,
}

impl Default for TooltipStackState {
    fn default() -> Self {
        Self::new(TooltipStackConfig::default())
    }
}

impl TooltipStackState {
    #[must_use]
    pub fn new(config: TooltipStackConfig) -> Self {
        Self {
            config,
            viewport: TooltipRect::from_size(1280.0, 720.0),
            frames: Vec::new(),
            owner: None,
            pointer: PointerPresence::Unknown,
            captured_buttons: BTreeSet::new(),
            last_tick_frame: None,
            next_frame_id: 1,
        }
    }

    /// Associates this tooltip stack with an explicit `(WindowId, InputSeatId)` endpoint so
    /// multi-window and split-seat input routing only acts on matching events.
    pub fn set_owner(&mut self, window: WindowId, seat: InputSeatId) {
        self.owner = Some((window, seat));
    }

    /// Clears explicit endpoint ownership.
    pub fn clear_owner(&mut self) {
        self.owner = None;
    }

    /// Returns the owning `(WindowId, InputSeatId)` if bound.
    #[must_use]
    pub const fn owner(&self) -> Option<(WindowId, InputSeatId)> {
        self.owner
    }

    /// Updates the logical viewport bounds and reflows every open tooltip frame and corridor in
    /// parent-to-child order so resized windows never leave clipped tooltips behind.
    pub fn set_viewport(&mut self, viewport: TooltipRect) {
        let viewport = viewport.sanitized();
        if self.viewport == viewport {
            return;
        }
        self.viewport = viewport;
        self.reflow_frames();
    }

    #[must_use]
    pub const fn viewport(&self) -> TooltipRect {
        self.viewport
    }

    #[must_use]
    pub fn frames(&self) -> &[TooltipFrame] {
        &self.frames
    }

    #[must_use]
    pub fn top(&self) -> Option<&TooltipFrame> {
        self.frames.last()
    }

    #[must_use]
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    #[must_use]
    pub fn has_locked_tooltip(&self) -> bool {
        self.frames.iter().any(|frame| frame.locked)
    }

    /// Returns `true` when pointer input (such as tactical camera zoom, pan, or orbit) must be
    /// captured by a locked tooltip.
    ///
    /// Unlocked passive tooltips NEVER capture the pointer.
    #[must_use]
    pub fn is_pointer_captured(&self) -> bool {
        if !self.has_locked_tooltip() {
            return false;
        }
        if !self.captured_buttons.is_empty() {
            return true;
        }
        match self.pointer {
            PointerPresence::Inside(pos) => self.is_point_in_locked_region(pos),
            PointerPresence::Unknown => true,
            PointerPresence::Left => false,
        }
    }

    /// Returns `true` if `point` lies inside any locked frame's rect, active corridor, or anchor.
    #[must_use]
    pub fn is_point_in_locked_region(&self, point: [f32; 2]) -> bool {
        self.frames.iter().any(|frame| {
            frame.locked
                && (frame.rect.contains_point(point)
                    || frame.corridor.contains_point(point)
                    || frame.anchor.contains_point(point))
        })
    }

    /// Returns `true` if `point` lies inside any active tooltip frame's rectangle.
    #[must_use]
    pub fn is_point_in_any_frame(&self, point: [f32; 2]) -> bool {
        self.frames
            .iter()
            .any(|frame| frame.rect.contains_point(point))
    }

    /// Hovers a root world/UI element bound to `(window, seat)`.
    pub fn hover_root_for_seat(
        &mut self,
        endpoint: (WindowId, InputSeatId),
        catalog: &TooltipGlossaryCatalog,
        glossary_id: &str,
        anchor: TooltipRect,
        tooltip_size: Option<[f32; 2]>,
        eval_context: TooltipEvalContext,
    ) -> TooltipSpawnOutcome {
        if !self.has_locked_tooltip() {
            self.owner = Some(endpoint);
        } else if self.owner.is_some_and(|existing| existing != endpoint) {
            return TooltipSpawnOutcome::Opened {
                frame_id: self.frames[0].id,
                depth: 0,
            };
        }
        self.hover_root(catalog, glossary_id, anchor, tooltip_size, eval_context)
    }

    /// Hovers a root world/UI element to open an unlocked tooltip at depth 0.
    ///
    /// If a locked tooltip stack is already open, passive world hovers do not replace it until
    /// the stack is unwound or cleared.
    pub fn hover_root(
        &mut self,
        catalog: &TooltipGlossaryCatalog,
        glossary_id: &str,
        anchor: TooltipRect,
        tooltip_size: Option<[f32; 2]>,
        eval_context: TooltipEvalContext,
    ) -> TooltipSpawnOutcome {
        if !catalog.contains(glossary_id) {
            return TooltipSpawnOutcome::UnknownGlossaryId;
        }
        if self.has_locked_tooltip() {
            if let Some(existing) = self
                .frames
                .iter_mut()
                .find(|frame| frame.glossary_id == glossary_id)
            {
                existing.highlight_pulse = 1.0;
                return TooltipSpawnOutcome::FocusedExisting {
                    frame_id: existing.id,
                    depth: existing.depth,
                };
            }
            return TooltipSpawnOutcome::Opened {
                frame_id: self.frames[0].id,
                depth: 0,
            };
        }
        if self
            .frames
            .first()
            .is_some_and(|root| root.glossary_id == glossary_id && !root.locked)
        {
            let size = tooltip_size.unwrap_or(self.config.default_tooltip_size);
            let placement = solve_tooltip_rect(
                anchor,
                size,
                &self.placement_config(self.config.preferred_side),
            );
            let root = &mut self.frames[0];
            root.anchor = anchor.sanitized();
            root.requested_size = size;
            root.rect = placement.rect;
            root.corridor = placement.corridor;
            root.side = placement.side;
            root.eval_context = eval_context;
            return TooltipSpawnOutcome::Opened {
                frame_id: root.id,
                depth: 0,
            };
        }
        self.frames.clear();
        self.captured_buttons.clear();
        let frame = self.create_frame(CreateFrameSpec {
            glossary_id,
            depth: 0,
            anchor,
            parent_rect: None,
            tooltip_size,
            preferred_side: self.config.preferred_side,
            eval_context,
        });
        let frame_id = frame.id;
        self.frames.push(frame);
        TooltipSpawnOutcome::Opened { frame_id, depth: 0 }
    }

    /// Hovers an inline glossary link inside a locked parent tooltip to spawn a nested child.
    ///
    /// - Enforces parent lock state (`ParentNotLocked`).
    /// - Detects cycles across `parent_index` and its ancestors (`A -> B -> A`), focusing and
    ///   highlighting the existing ancestor instead of recursing infinitely.
    /// - Re-hovering the same unlocked direct child updates its anchor, corridor, size, and
    ///   dynamic evaluation context while preserving dwell progress.
    /// - Places child tooltips against the parent frame's outer edge to avoid covering the parent.
    /// - Enforces `config.max_depth`.
    pub fn hover_link(
        &mut self,
        catalog: &TooltipGlossaryCatalog,
        parent_frame_id: u64,
        glossary_id: &str,
        link_anchor: TooltipRect,
        tooltip_size: Option<[f32; 2]>,
        eval_context: TooltipEvalContext,
    ) -> TooltipSpawnOutcome {
        if !catalog.contains(glossary_id) {
            return TooltipSpawnOutcome::UnknownGlossaryId;
        }
        let Some(parent_index) = self
            .frames
            .iter()
            .position(|frame| frame.id == parent_frame_id)
        else {
            return TooltipSpawnOutcome::MissingParent;
        };
        if !self.frames[parent_index].locked {
            return TooltipSpawnOutcome::ParentNotLocked;
        }

        // Cycle detection strictly across `parent_index` and its ancestors (`0..=parent_index`).
        if let Some(existing) = self.frames[..=parent_index]
            .iter_mut()
            .find(|frame| frame.glossary_id == glossary_id)
        {
            existing.highlight_pulse = 1.0;
            return TooltipSpawnOutcome::FocusedExisting {
                frame_id: existing.id,
                depth: existing.depth,
            };
        }

        let parent_rect = self.frames[parent_index].rect;
        let preferred_side = self.frames[parent_index].side;
        let child_depth = parent_index + 1;

        // Re-hovering the same unlocked direct child updates geometry and context while keeping dwell.
        if self
            .frames
            .get(child_depth)
            .is_some_and(|child| !child.locked && child.glossary_id == glossary_id)
        {
            let size = tooltip_size.unwrap_or(self.config.default_tooltip_size);
            let placement = solve_tooltip_rect_avoiding(
                link_anchor,
                Some(parent_rect),
                size,
                &self.placement_config(preferred_side),
            );
            let child = &mut self.frames[child_depth];
            child.anchor = link_anchor.sanitized();
            child.requested_size = size;
            child.rect = placement.rect;
            child.corridor = placement.corridor;
            child.side = placement.side;
            child.eval_context = eval_context;
            let frame_id = child.id;
            self.frames.truncate(child_depth + 1);
            return TooltipSpawnOutcome::Opened {
                frame_id,
                depth: child_depth,
            };
        }

        // If an already-locked descendant shares `glossary_id`, focus & highlight it cleanly.
        if let Some(existing) = self.frames[child_depth..]
            .iter_mut()
            .find(|frame| frame.locked && frame.glossary_id == glossary_id)
        {
            existing.highlight_pulse = 1.0;
            return TooltipSpawnOutcome::FocusedExisting {
                frame_id: existing.id,
                depth: existing.depth,
            };
        }

        // Unwind any existing descendants above `parent_index` before opening the new child.
        self.frames.truncate(child_depth);

        let max_depth = self.config.max_depth.max(1);
        if child_depth >= max_depth {
            return TooltipSpawnOutcome::DepthLimitReached { max_depth };
        }

        let frame = self.create_frame(CreateFrameSpec {
            glossary_id,
            depth: child_depth,
            anchor: link_anchor,
            parent_rect: Some(parent_rect),
            tooltip_size,
            preferred_side,
            eval_context,
        });
        let frame_id = frame.id;
        self.frames.push(frame);
        TooltipSpawnOutcome::Opened {
            frame_id,
            depth: child_depth,
        }
    }

    /// Dismisses the top frame only if it is unlocked; locked frames remain open.
    pub fn leave_hover(&mut self) -> bool {
        if self.frames.last().is_some_and(|frame| !frame.locked) {
            self.frames.pop();
            true
        } else {
            false
        }
    }

    /// Instantly locks the top tooltip (`Alt` / middle-click / explicit call).
    pub fn lock_top(&mut self) -> bool {
        let Some(top) = self.frames.last_mut() else {
            return false;
        };
        let was_unlocked = !top.locked;
        top.locked = true;
        top.lock_progress = 1.0;
        if self.config.lock_dwell_seconds.is_finite() && self.config.lock_dwell_seconds > 0.0 {
            top.dwell_elapsed = self.config.lock_dwell_seconds;
        }
        was_unlocked
    }

    /// Unwinds the topmost tooltip frame (`ESC` / right-click).
    pub fn pop(&mut self) -> Option<TooltipFrame> {
        let popped = self.frames.pop();
        if !self.has_locked_tooltip() {
            self.captured_buttons.clear();
        }
        popped
    }

    /// Closes every active tooltip frame (click outside all frames).
    pub fn clear(&mut self) {
        self.frames.clear();
        self.captured_buttons.clear();
    }

    /// Updates the tracked pointer position in logical viewport pixels.
    pub fn handle_pointer_move(&mut self, position: [f32; 2]) {
        if position[0].is_finite() && position[1].is_finite() {
            self.pointer = PointerPresence::Inside(position);
        }
    }

    /// Marks the pointer as having left the owning window or lost focus/capture, clearing
    /// stale hover/button capture state and dismissing any unlocked passive tooltip.
    pub fn handle_pointer_left_or_blur(&mut self) {
        self.pointer = PointerPresence::Left;
        self.captured_buttons.clear();
        self.leave_hover();
    }

    /// Handles a primary mouse click at `position`.
    ///
    /// Uses the same locked-region hit check as wheel/motion capture:
    /// - Clicking inside a locked tooltip region returns `true` (consumed by tooltip UI).
    /// - Clicking outside all frames clears the stack and returns `false`.
    /// - Clicking on an unlocked passive frame (with no locked region underneath) does NOT
    ///   capture the click; if a locked stack is open elsewhere, clicking outside locked frames
    ///   clears the stack.
    pub fn handle_primary_click(&mut self, position: [f32; 2]) -> bool {
        self.handle_pointer_move(position);
        if self.frames.is_empty() {
            return false;
        }
        if self.is_point_in_locked_region(position) {
            return true;
        }
        if !self.is_point_in_any_frame(position) || self.has_locked_tooltip() {
            self.clear();
        }
        false
    }

    /// Advances dwell-to-lock timers and ancestor highlight pulses once per `RealTime::frame`.
    pub fn tick_for_frame(&mut self, frame: u64, dt_seconds: f32) {
        if self.last_tick_frame == Some(frame) {
            return;
        }
        self.last_tick_frame = Some(frame);
        self.tick(dt_seconds);
    }

    /// Advances dwell-to-lock timers and ancestor highlight pulses by `dt_seconds`.
    pub fn tick(&mut self, dt_seconds: f32) {
        if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
            return;
        }
        let decay = if self.config.highlight_decay_rate.is_finite() {
            self.config.highlight_decay_rate.max(0.0)
        } else {
            2.5
        };
        for frame in &mut self.frames {
            if frame.highlight_pulse > 0.0 {
                frame.highlight_pulse = (frame.highlight_pulse - dt_seconds * decay).max(0.0);
            }
        }
        let dwell_target = self.config.lock_dwell_seconds;
        if let Some(top) = self.frames.last_mut()
            && !top.locked
            && dwell_target.is_finite()
            && dwell_target > 0.0
        {
            top.dwell_elapsed = (top.dwell_elapsed + dt_seconds).min(dwell_target);
            top.lock_progress = (top.dwell_elapsed / dwell_target).clamp(0.0, 1.0);
            if top.dwell_elapsed >= dwell_target {
                top.locked = true;
                top.lock_progress = 1.0;
            }
        }
    }

    fn matches_endpoint(&self, window: WindowId, seat: InputSeatId) -> bool {
        self.owner.is_none_or(|owner| owner == (window, seat))
    }

    fn reflow_frames(&mut self) {
        let mut parent_rect: Option<TooltipRect> = None;
        let mut preferred = self.config.preferred_side;
        for index in 0..self.frames.len() {
            let anchor = self.frames[index].anchor;
            let size = self.frames[index].requested_size;
            let placement = solve_tooltip_rect_avoiding(
                anchor,
                parent_rect,
                size,
                &self.placement_config(preferred),
            );
            let frame = &mut self.frames[index];
            frame.rect = placement.rect;
            frame.corridor = placement.corridor;
            frame.side = placement.side;
            parent_rect = Some(placement.rect);
            preferred = placement.side;
        }
    }

    fn placement_config(&self, preferred_side: TooltipPlacementSide) -> TooltipPlacementConfig {
        TooltipPlacementConfig {
            viewport: self.viewport,
            margin: self.config.viewport_margin,
            gap: self.config.frame_gap,
            preferred_side,
            corridor_padding: self.config.corridor_padding,
        }
    }

    fn create_frame(&mut self, spec: CreateFrameSpec<'_>) -> TooltipFrame {
        let size = spec
            .tooltip_size
            .unwrap_or(self.config.default_tooltip_size);
        let placement = solve_tooltip_rect_avoiding(
            spec.anchor,
            spec.parent_rect,
            size,
            &self.placement_config(spec.preferred_side),
        );
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
        TooltipFrame {
            id,
            glossary_id: spec.glossary_id.to_owned(),
            depth: spec.depth,
            anchor: spec.anchor.sanitized(),
            requested_size: size,
            rect: placement.rect,
            corridor: placement.corridor,
            side: placement.side,
            locked: false,
            dwell_elapsed: 0.0,
            lock_progress: 0.0,
            highlight_pulse: 0.0,
            eval_context: spec.eval_context,
        }
    }
}

struct CreateFrameSpec<'a> {
    glossary_id: &'a str,
    depth: usize,
    anchor: TooltipRect,
    parent_rect: Option<TooltipRect>,
    tooltip_size: Option<[f32; 2]>,
    preferred_side: TooltipPlacementSide,
    eval_context: TooltipEvalContext,
}

/// Installs [`TooltipGlossaryCatalog`], [`TooltipStackState`], and input/dwell routing into `app`.
pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<TooltipGlossaryCatalog>()?
        .init_resource::<TooltipStackState>()?
        .add_systems(
            CoreStage::First,
            sync_tooltip_stack
                .after(InputSet::CaptureInput)
                .before(InputSet::RouteUi),
        )?
        .add_systems(
            FrameIntent,
            sync_tooltip_stack
                .after(InputSet::CaptureInput)
                .before(InputSet::RouteUi),
        )?;
    Ok(())
}

fn sync_tooltip_stack(
    mut stack: ResMut<TooltipStackState>,
    mut input: Option<ResMut<InputFrame>>,
    time: Option<Res<RealTime>>,
) {
    if let Some(time) = time {
        stack.tick_for_frame(time.frame, time.delta_seconds());
    }
    let Some(input) = input.as_deref_mut() else {
        return;
    };
    if input.is_resolved() {
        return;
    }
    let edge_count = input.edges().len();
    for index in 0..edge_count {
        if input.is_consumed(index) {
            continue;
        }
        let edge_window = WindowId::new(input.edges()[index].window.get());
        let edge_seat = input.edges()[index].seat;
        if !stack.matches_endpoint(edge_window, edge_seat) {
            continue;
        }
        let kind = input.edges()[index].kind.clone();
        match kind {
            InputEdgeKind::Window(
                InputWindowEvent::Focused(false)
                | InputWindowEvent::ApplicationSuspended
                | InputWindowEvent::SurfaceRetired
                | InputWindowEvent::CloseRequested,
            ) => {
                stack.handle_pointer_left_or_blur();
            }
            InputEdgeKind::Window(InputWindowEvent::Resized { logical_size }) => {
                stack.set_viewport(TooltipRect::from_size(logical_size.x, logical_size.y));
            }
            InputEdgeKind::Window(InputWindowEvent::ViewportMetricsChanged {
                logical_width,
                logical_height,
                ..
            }) => {
                stack.set_viewport(TooltipRect::from_size(logical_width, logical_height));
            }
            InputEdgeKind::PointerLeft {
                pointer: InputPointerId::PRIMARY,
            }
            | InputEdgeKind::PointerCaptureLost {
                pointer: InputPointerId::PRIMARY,
            } => {
                stack.handle_pointer_left_or_blur();
            }
            InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position,
            } => {
                stack.handle_pointer_move([position.x, position.y]);
                if stack.is_pointer_captured() {
                    input.consume_by(index, InputConsumptionOwner::Ui);
                }
            }
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                ..
            } => {
                // Consume raw relative mouse motion inside locked tooltips or tooltip-owned drags
                // so relative camera pan/orbit (`MouseMotionAxis`) never leaks through.
                if stack.is_pointer_captured() {
                    input.consume_by(index, InputConsumptionOwner::Ui);
                }
            }
            InputEdgeKind::Key {
                key: KeyCode::AltLeft | KeyCode::AltRight,
                phase: ButtonTransitionPhase::Pressed,
            } => {
                if stack.lock_top() {
                    if stack.owner.is_none() {
                        stack.owner = Some((edge_window, edge_seat));
                    }
                    input.consume_by(index, InputConsumptionOwner::Ui);
                }
            }
            InputEdgeKind::Key {
                key: KeyCode::Escape,
                phase: ButtonTransitionPhase::Pressed,
            } => {
                if stack.pop().is_some() {
                    input.consume_by(index, InputConsumptionOwner::Ui);
                }
            }
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button,
                phase: ButtonTransitionPhase::Pressed,
                position,
            } => {
                if let Some(pos) = position {
                    stack.handle_pointer_move([pos.x, pos.y]);
                }
                match button {
                    MouseButton::Middle => {
                        let locked_now = stack.lock_top();
                        if locked_now && stack.owner.is_none() {
                            stack.owner = Some((edge_window, edge_seat));
                        }
                        if locked_now || stack.is_pointer_captured() {
                            stack.captured_buttons.insert(MouseButton::Middle);
                            input.consume_by(index, InputConsumptionOwner::Ui);
                        }
                    }
                    MouseButton::Right => {
                        if stack.has_locked_tooltip() && stack.pop().is_some() {
                            input.consume_by(index, InputConsumptionOwner::Ui);
                        }
                    }
                    MouseButton::Left => {
                        let consumed = match position {
                            Some(pos) => stack.handle_primary_click([pos.x, pos.y]),
                            None => stack.is_pointer_captured(),
                        };
                        if consumed {
                            stack.captured_buttons.insert(MouseButton::Left);
                            input.consume_by(index, InputConsumptionOwner::Ui);
                        }
                    }
                    other => {
                        if stack.is_pointer_captured() {
                            stack.captured_buttons.insert(other);
                            input.consume_by(index, InputConsumptionOwner::Ui);
                        }
                    }
                }
            }
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button,
                phase: ButtonTransitionPhase::Released,
                position,
            } => {
                if let Some(pos) = position {
                    stack.handle_pointer_move([pos.x, pos.y]);
                }
                // Consume only releases whose matching press was captured by the tooltip stack,
                // preserving release/cancel delivery for drags that originated in the world.
                if stack.captured_buttons.remove(&button) {
                    input.consume_by(index, InputConsumptionOwner::Ui);
                }
            }
            InputEdgeKind::Wheel {
                pointer: InputPointerId::PRIMARY,
                position,
                ..
            } => {
                if let Some(pos) = position {
                    stack.handle_pointer_move([pos.x, pos.y]);
                }
                if stack.is_pointer_captured() {
                    input.consume_by(index, InputConsumptionOwner::Ui);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;
    use nara_input::{InputEdge, InputWindowId};

    fn sample_catalog() -> TooltipGlossaryCatalog {
        let mut catalog = TooltipGlossaryCatalog::default();
        catalog.register(
            TooltipGlossaryEntry::new(
                "火烧连营",
                "火烧连营",
                "引燃相连营寨，使目标陷入[[破防]]并触发[[cut_supply|绝粮]]。",
            )
            .with_icon("icon.fire_chain")
            .with_stat(
                TooltipStatField::new("基础火伤", "150%").with_tone(TooltipStatTone::Highlight),
            )
            .with_dynamic_stats(|ctx| {
                let wind = ctx.tag("wind").unwrap_or("无风");
                vec![TooltipStatField::new("当前风向", wind).with_tone(TooltipStatTone::Positive)]
            }),
        );
        catalog.register(
            TooltipGlossaryEntry::new("破防", "破防", "护甲清零，受[[火烧连营]]伤害额外提升 30%。")
                .with_icon("icon.armor_break"),
        );
        catalog.register(
            TooltipGlossaryEntry::new("cut_supply", "断粮", "士气每回合下降 20 点，无法恢复兵力。")
                .with_icon("icon.supply"),
        );
        catalog
    }

    #[test]
    fn extract_glossary_links_parses_terms_aliases_rejects_triple_brackets_and_preserves_labels() {
        let catalog = sample_catalog();
        let entry = catalog.get("火烧连营").unwrap();
        let parsed = extract_glossary_links(&entry.body);
        assert_eq!(
            parsed.display_text,
            "引燃相连营寨，使目标陷入破防并触发绝粮。"
        );
        assert_eq!(parsed.links.len(), 2);
        assert_eq!(parsed.links[0].id, "破防");
        assert_eq!(parsed.links[0].label, "破防");
        assert_eq!(parsed.links[1].id, "cut_supply");
        assert_eq!(parsed.links[1].label, "绝粮");

        // Explicit alias label `绝粮` must be preserved in RichInline accessible text (not overwritten by `断粮`).
        let inline_catalog = catalog.build_rich_inline_catalog(20.0, Color::BLACK, Color::WHITE);
        let rich = catalog
            .assemble_rich_body("火烧连营", &inline_catalog)
            .expect("all inline glossary ids should assemble cleanly");
        assert_eq!(rich.accessible_text(), parsed.display_text);

        // Triple brackets and malformed markup degrade cleanly without inventing fake links.
        let malformed =
            extract_glossary_links("前[[[term]]] 与 [[term]]] 与 [[未闭合 或 [[]] 或 [[|空键]] 后");
        assert!(malformed.links.is_empty());
        assert_eq!(
            malformed.display_text,
            "前[[[term]]] 与 [[term]]] 与 [[未闭合 或 [[]] 或 [[|空键]] 后"
        );
    }

    #[test]
    fn dwell_lock_rehover_child_update_cycle_detection_and_parent_avoidance_work_end_to_end() {
        let catalog = sample_catalog();
        let mut stack = TooltipStackState::new(TooltipStackConfig {
            lock_dwell_seconds: 0.5,
            max_depth: 4,
            ..Default::default()
        });
        let anchor = TooltipRect::new(100.0, 100.0, 80.0, 28.0);
        let ctx = TooltipEvalContext::default().with_tag("wind", "东南风");

        let root_out = stack.hover_root(&catalog, "火烧连营", anchor, None, ctx);
        let TooltipSpawnOutcome::Opened {
            frame_id: root_id,
            depth: 0,
        } = root_out
        else {
            panic!("expected root opened, got {root_out:?}");
        };
        assert!(!stack.is_pointer_captured());

        // Dwell locks at 0.5s.
        stack.tick(0.25);
        assert!((stack.top().unwrap().lock_progress - 0.5).abs() < 1e-4);
        stack.tick(0.25);
        assert!(stack.top().unwrap().locked);
        assert!(stack.is_pointer_captured());

        let parent_rect = stack.frames()[0].rect;
        // Hover link inside parent: child must attach outside parent_rect (no overlap!).
        let link_a = TooltipRect::new(parent_rect.x + 20.0, parent_rect.y + 30.0, 64.0, 22.0);
        let TooltipSpawnOutcome::Opened {
            frame_id: child_id,
            depth: 1,
        } = stack.hover_link(&catalog, root_id, "破防", link_a, None, Default::default())
        else {
            panic!("expected child opened");
        };
        assert!(!stack.frames()[1].rect.intersects(parent_rect));

        // Re-hovering the same unlocked direct child with moved anchor & new context updates it
        // instead of hitting cycle detection!
        stack.tick(0.2);
        let link_moved = TooltipRect::new(parent_rect.x + 20.0, parent_rect.y + 60.0, 64.0, 22.0);
        let updated_ctx = TooltipEvalContext::default().with_tag("stack", "2");
        assert_eq!(
            stack.hover_link(&catalog, root_id, "破防", link_moved, None, updated_ctx),
            TooltipSpawnOutcome::Opened {
                frame_id: child_id,
                depth: 1,
            }
        );
        assert_eq!(stack.frames()[1].anchor, link_moved);
        assert_eq!(stack.frames()[1].eval_context.tag("stack"), Some("2"));
        assert!(stack.frames()[1].dwell_elapsed > 0.0);
        assert_eq!(stack.frames()[1].highlight_pulse, 0.0);

        // Lock child, then hover ancestor A -> cycle detected!
        assert!(stack.lock_top());
        assert_eq!(
            stack.hover_link(
                &catalog,
                child_id,
                "火烧连营",
                link_moved,
                None,
                Default::default()
            ),
            TooltipSpawnOutcome::FocusedExisting {
                frame_id: root_id,
                depth: 0,
            }
        );
        assert_eq!(stack.frames()[0].highlight_pulse, 1.0);

        // Shrinking viewport reflows all open frames inside the new bounds.
        stack.set_viewport(TooltipRect::from_size(520.0, 320.0));
        for frame in stack.frames() {
            assert!(frame.rect.x >= 0.0 && frame.rect.y >= 0.0);
            assert!(frame.rect.right() <= 520.0 && frame.rect.bottom() <= 320.0);
        }
    }

    #[test]
    fn multi_stage_app_frame_ticks_dwell_only_once_and_filters_window_seat_and_motion() {
        #[derive(Default, Resource)]
        struct ObservedConsumptions(Vec<bool>);

        let mut app = App::new();
        app.add_plugin(nara_input::InputPlugin).unwrap();
        install(&mut app).unwrap();
        app.init_resource::<ObservedConsumptions>().unwrap();
        app.add_systems(
            CoreStage::First,
            (|input: Res<InputFrame>, mut observed: ResMut<ObservedConsumptions>| {
                if !input.edges().is_empty() {
                    observed.0 = (0..input.edges().len())
                        .map(|i| input.is_consumed(i))
                        .collect();
                }
            })
            .after(InputSet::RouteUi),
        )
        .unwrap();

        let catalog = sample_catalog();
        app.world_mut().unwrap().insert_resource(catalog.clone());

        let win_a = WindowId::new(1);
        let win_b = WindowId::new(2);
        let seat_1 = InputSeatId::PRIMARY;
        let seat_2 = InputSeatId::new(2);

        {
            let mut stack = app.world_mut().unwrap().resource_mut::<TooltipStackState>();
            stack.config.lock_dwell_seconds = 0.6;
            stack.hover_root_for_seat(
                (win_a, seat_1),
                &catalog,
                "火烧连营",
                TooltipRect::new(100.0, 100.0, 80.0, 28.0),
                None,
                Default::default(),
            );
        }

        // Advance one normal App frame (runs both CoreStage::First and FrameIntent) with dt = 0.2s.
        // Dwell must advance by 0.2s ONCE (not 0.4s!).
        app.update_with_delta(std::time::Duration::from_millis(200))
            .unwrap();
        {
            let stack = app.world().resource::<TooltipStackState>();
            assert!(!stack.top().unwrap().locked);
            assert!(
                (stack.top().unwrap().dwell_elapsed - 0.2).abs() < 1e-3,
                "expected single tick of 0.2s, got {}",
                stack.top().unwrap().dwell_elapsed
            );
        }

        // Lock on win_a / seat_1, then verify win_b / seat_2 CANNOT dismiss or steal it,
        // while MouseMotion and already-locked Middle click on win_a / seat_1 ARE consumed.
        let locked_point = {
            let mut stack = app.world_mut().unwrap().resource_mut::<TooltipStackState>();
            stack.lock_top();
            let rect = stack.frames()[0].rect;
            Vec2::new(rect.x + 12.0, rect.y + 12.0)
        };

        {
            let world = app.world_mut().unwrap();
            // Wrong window Escape: must be ignored & NOT consumed.
            world.write_message(InputEdge::new(
                InputWindowId::new(win_b.get()),
                seat_1,
                InputEdgeKind::Key {
                    key: KeyCode::Escape,
                    phase: ButtonTransitionPhase::Pressed,
                },
            ));
            // Wrong seat Escape: must be ignored & NOT consumed.
            world.write_message(InputEdge::new(
                InputWindowId::new(win_a.get()),
                seat_2,
                InputEdgeKind::Key {
                    key: KeyCode::Escape,
                    phase: ButtonTransitionPhase::Pressed,
                },
            ));
            // Owning endpoint move inside locked tooltip, middle press, raw MouseMotion, middle release.
            world.write_message(InputEdge::new(
                InputWindowId::new(win_a.get()),
                seat_1,
                InputEdgeKind::PointerMoved {
                    pointer: InputPointerId::PRIMARY,
                    position: locked_point,
                },
            ));
            world.write_message(InputEdge::new(
                InputWindowId::new(win_a.get()),
                seat_1,
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button: MouseButton::Middle,
                    phase: ButtonTransitionPhase::Pressed,
                    position: Some(locked_point),
                },
            ));
            world.write_message(InputEdge::new(
                InputWindowId::new(win_a.get()),
                seat_1,
                InputEdgeKind::MouseMotion {
                    pointer: InputPointerId::PRIMARY,
                    delta: Vec2::new(18.0, -7.0),
                },
            ));
            world.write_message(InputEdge::new(
                InputWindowId::new(win_a.get()),
                seat_1,
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button: MouseButton::Middle,
                    phase: ButtonTransitionPhase::Released,
                    position: Some(locked_point),
                },
            ));
        }

        app.update_with_delta(std::time::Duration::from_millis(16))
            .unwrap();

        let stack = app.world().resource::<TooltipStackState>();
        let observed = &app.world().resource::<ObservedConsumptions>().0;
        assert_eq!(
            stack.depth(),
            1,
            "wrong window/seat must not dismiss tooltip"
        );
        assert_eq!(observed.len(), 6);
        assert!(!observed[0], "wrong window Escape must not be consumed");
        assert!(!observed[1], "wrong seat Escape must not be consumed");
        assert!(observed[2], "pointer move inside locked tooltip consumed");
        assert!(observed[3], "already-locked middle press consumed");
        assert!(observed[4], "raw MouseMotion consumed so camera never pans");
        assert!(observed[5], "matching captured button release consumed");

        // PointerLeft clears stale capture so pointer is no longer captured.
        app.world_mut()
            .unwrap()
            .resource_mut::<TooltipStackState>()
            .handle_pointer_left_or_blur();
        assert!(
            !app.world()
                .resource::<TooltipStackState>()
                .is_pointer_captured()
        );
    }

    #[test]
    fn max_depth_is_enforced_and_placement_flips_and_clamps_inside_viewport() {
        let mut catalog = TooltipGlossaryCatalog::default();
        for i in 0..4 {
            catalog.register(TooltipGlossaryEntry::new(
                format!("term_{i}"),
                format!("词条 {i}"),
                "说明",
            ));
        }
        let mut stack = TooltipStackState::new(TooltipStackConfig {
            max_depth: 3,
            ..Default::default()
        });
        let anchor = TooltipRect::new(40.0, 40.0, 60.0, 20.0);
        let TooltipSpawnOutcome::Opened { frame_id: f0, .. } =
            stack.hover_root(&catalog, "term_0", anchor, None, Default::default())
        else {
            panic!("expected root");
        };
        stack.lock_top();
        let TooltipSpawnOutcome::Opened { frame_id: f1, .. } =
            stack.hover_link(&catalog, f0, "term_1", anchor, None, Default::default())
        else {
            panic!("expected depth 1");
        };
        stack.lock_top();
        let TooltipSpawnOutcome::Opened { frame_id: f2, .. } =
            stack.hover_link(&catalog, f1, "term_2", anchor, None, Default::default())
        else {
            panic!("expected depth 2");
        };
        stack.lock_top();
        assert_eq!(
            stack.hover_link(&catalog, f2, "term_3", anchor, None, Default::default()),
            TooltipSpawnOutcome::DepthLimitReached { max_depth: 3 }
        );

        let config = TooltipPlacementConfig {
            viewport: TooltipRect::from_size(800.0, 600.0),
            margin: 10.0,
            gap: 8.0,
            preferred_side: TooltipPlacementSide::Right,
            corridor_padding: 12.0,
        };
        let corner = TooltipRect::new(720.0, 540.0, 60.0, 40.0);
        let placed = solve_tooltip_rect(corner, [260.0, 180.0], &config);
        assert_eq!(placed.side, TooltipPlacementSide::Left);
        assert!(placed.flipped_horizontal);
        assert!(placed.flipped_vertical);
        assert!(placed.rect.x >= 10.0 && placed.rect.y >= 10.0);
        assert!(placed.rect.right() <= 790.0 && placed.rect.bottom() <= 590.0);
    }
}
