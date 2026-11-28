use nara_core::Vec2;
use nara_ecs::{Component, Entity, bevy_ecs::message::Message};
use nara_input::InputBinding;

use crate::{
    UiActionId, UiActivationSource, UiBrush, UiColorRole, UiDimension, UiNode, UiStyle, UiSurfaceId,
};

pub(crate) const OPTION_ARROW_WIDTH: f32 = 0.24;
pub(crate) const SLIDER_THUMB_WIDTH: f32 = 0.06;

fn control_node() -> UiNode {
    UiNode::new(
        UiStyle::flex()
            .with_width(UiDimension::Percent(1.0))
            .with_height(UiDimension::Px(32.0))
            .with_flex_shrink(0.0),
    )
}

/// A labelled checkbox whose value lives on the entity.
#[derive(Debug, Clone, PartialEq, Eq, Component)]
#[require(UiNode = control_node())]
pub struct UiToggle {
    pub checked: bool,
    pub label: String,
    pub enabled: bool,
}

impl UiToggle {
    #[must_use]
    pub fn new(label: impl Into<String>, checked: bool) -> Self {
        Self {
            checked,
            label: label.into(),
            enabled: true,
        }
    }
}

impl Default for UiToggle {
    fn default() -> Self {
        Self::new("Toggle", false)
    }
}

/// A read-only indicator. Presentation clamps `value` to the unit interval.
#[derive(Debug, Clone, PartialEq, Component)]
#[require(UiNode = control_node())]
pub struct UiProgressBar {
    pub value: f32,
    pub track: UiBrush,
    pub fill: UiBrush,
    pub label: Option<String>,
}

impl UiProgressBar {
    #[must_use]
    pub fn new(value: f32) -> Self {
        Self {
            value,
            track: UiBrush::Role(UiColorRole::Panel),
            fill: UiBrush::Role(UiColorRole::Positive),
            label: None,
        }
    }

    pub(crate) fn fraction(&self) -> f32 {
        unit_interval(self.value)
    }
}

impl Default for UiProgressBar {
    fn default() -> Self {
        Self::new(0.0)
    }
}

/// A horizontal slider. A finite increasing range is required for interaction.
/// A missing or invalid step permits continuous dragging and 5% directional steps.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(UiNode = control_node())]
pub struct UiSlider {
    pub value: f32,
    pub min: f32,
    pub max: f32,
    pub step: Option<f32>,
    pub enabled: bool,
}

impl UiSlider {
    #[must_use]
    pub const fn new(value: f32, min: f32, max: f32) -> Self {
        Self {
            value,
            min,
            max,
            step: None,
            enabled: true,
        }
    }

    pub(crate) fn interactive(self) -> bool {
        self.enabled && self.range().is_some()
    }

    pub(crate) fn fraction(self) -> f32 {
        let Some((min, max)) = self.range() else {
            return 0.0;
        };
        ((self.bounded_value(min, max) - min) / (max - min)) as f32
    }

    pub(crate) fn displayed_value(self) -> f32 {
        self.range()
            .map_or(0.0, |(min, max)| self.bounded_value(min, max) as f32)
    }

    pub(crate) fn at_fraction(self, fraction: f32) -> Option<f32> {
        let (min, max) = self.range()?;
        let fraction = unit_interval(fraction) as f64;
        let distance = (max - min) * fraction;
        let value = match self.valid_step() {
            Some(step) if 0.0 < fraction && fraction < 1.0 => {
                min + (distance / step).round() * step
            }
            _ => min + distance,
        };
        Some(value.clamp(min, max) as f32)
    }

    pub(crate) fn stepped(self, forward: bool) -> Option<f32> {
        let (min, max) = self.range()?;
        let value = self.bounded_value(min, max);
        let direction = if forward { 1.0 } else { -1.0 };
        let next = match self.valid_step() {
            Some(step) => {
                let index = (value - min) / step;
                let nearest = index.round();
                let next_index = if (min + nearest * step) as f32 == value as f32 {
                    nearest + direction
                } else if forward {
                    index.ceil()
                } else {
                    index.floor()
                };
                min + next_index * step
            }
            None => value + direction * (max - min) * 0.05,
        };
        Some(next.clamp(min, max) as f32)
    }

    fn range(self) -> Option<(f64, f64)> {
        (self.min.is_finite() && self.max.is_finite() && self.min < self.max)
            .then_some((self.min as f64, self.max as f64))
    }

    fn valid_step(self) -> Option<f64> {
        self.step
            .filter(|step| step.is_finite() && *step > 0.0)
            .map(f64::from)
    }

    fn bounded_value(self, min: f64, max: f64) -> f64 {
        if self.value.is_nan() {
            min
        } else {
            f64::from(self.value).clamp(min, max)
        }
    }
}

impl Default for UiSlider {
    fn default() -> Self {
        Self::new(0.0, 0.0, 1.0)
    }
}

/// A switcher over a list of labels. An empty list disables interaction.
#[derive(Debug, Clone, PartialEq, Eq, Component)]
#[require(UiNode = control_node())]
pub struct UiOptionPicker {
    pub options: Vec<String>,
    pub selected: usize,
    pub wrap: bool,
    pub enabled: bool,
}

impl UiOptionPicker {
    #[must_use]
    pub fn new(options: impl IntoIterator<Item = impl Into<String>>, selected: usize) -> Self {
        Self {
            options: options.into_iter().map(Into::into).collect(),
            selected,
            ..Self::default()
        }
    }

    pub(crate) fn interactive(&self) -> bool {
        self.enabled && !self.options.is_empty()
    }

    pub(crate) fn current(&self) -> Option<usize> {
        Some(self.selected.min(self.options.len().checked_sub(1)?))
    }

    pub(crate) fn stepped(&self, forward: bool) -> Option<usize> {
        let current = self.current()?;
        let last = self.options.len() - 1;
        Some(match (current, forward, self.wrap) {
            (0, false, true) => last,
            (index, true, true) if index == last => 0,
            (index, true, _) => (index + 1).min(last),
            (index, false, _) => index.saturating_sub(1),
        })
    }
}

impl Default for UiOptionPicker {
    fn default() -> Self {
        Self {
            options: Vec::new(),
            selected: 0,
            wrap: false,
            enabled: true,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UiScrollAxis {
    #[default]
    Vertical,
    Horizontal,
    Both,
}

impl UiScrollAxis {
    pub(crate) const fn horizontal(self) -> bool {
        matches!(self, Self::Horizontal | Self::Both)
    }

    pub(crate) const fn vertical(self) -> bool {
        matches!(self, Self::Vertical | Self::Both)
    }
}

/// A clipped viewport. `offset` addresses its content in authored logical units.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(UiNode)]
pub struct UiScrollView {
    pub axis: UiScrollAxis,
    pub offset: Vec2,
    pub wheel_step: f32,
    pub show_scrollbar: bool,
}

impl UiScrollView {
    #[must_use]
    pub fn new(axis: UiScrollAxis) -> Self {
        Self {
            axis,
            ..Self::default()
        }
    }
}

impl Default for UiScrollView {
    fn default() -> Self {
        Self {
            axis: UiScrollAxis::Vertical,
            offset: Vec2::ZERO,
            wheel_step: 36.0,
            show_scrollbar: true,
        }
    }
}

/// The last input modality used to interact with a UI surface.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UiFocusMode {
    #[default]
    Pointer,
    Keyboard,
    Gamepad,
}

/// Sends an existing UI action for a pressed physical button on the active modal root.
/// The bindings can be replaced when the game's control settings change.
#[derive(Debug, Clone, PartialEq, Eq, Component)]
pub struct UiBackAction {
    pub action: UiActionId,
    pub bindings: Vec<InputBinding>,
}

impl UiBackAction {
    #[must_use]
    pub fn new(action: UiActionId, bindings: impl IntoIterator<Item = InputBinding>) -> Self {
        Self {
            action,
            bindings: bindings.into_iter().collect(),
        }
    }
}

/// Interaction events emitted in route order. Widget values remain on their ECS components.
#[derive(Debug, Clone, PartialEq)]
pub enum UiWidgetEvent {
    Focused {
        target: Entity,
        surface_id: UiSurfaceId,
    },
    Hovered {
        target: Entity,
        surface_id: UiSurfaceId,
    },
    Clicked {
        target: Entity,
        surface_id: UiSurfaceId,
        source: UiActivationSource,
    },
    Toggled {
        target: Entity,
        surface_id: UiSurfaceId,
        checked: bool,
    },
    SliderChanged {
        target: Entity,
        surface_id: UiSurfaceId,
        value: f32,
    },
    OptionChanged {
        target: Entity,
        surface_id: UiSurfaceId,
        selected: usize,
    },
    TextChanged {
        target: Entity,
        surface_id: UiSurfaceId,
        value: String,
    },
    TextSubmitted {
        target: Entity,
        surface_id: UiSurfaceId,
        value: String,
    },
}

impl Message for UiWidgetEvent {}

impl UiWidgetEvent {
    #[must_use]
    pub const fn target(&self) -> Entity {
        match self {
            Self::Focused { target, .. }
            | Self::Hovered { target, .. }
            | Self::Clicked { target, .. }
            | Self::Toggled { target, .. }
            | Self::SliderChanged { target, .. }
            | Self::OptionChanged { target, .. }
            | Self::TextChanged { target, .. }
            | Self::TextSubmitted { target, .. } => *target,
        }
    }

    #[must_use]
    pub const fn surface_id(&self) -> UiSurfaceId {
        match self {
            Self::Focused { surface_id, .. }
            | Self::Hovered { surface_id, .. }
            | Self::Clicked { surface_id, .. }
            | Self::Toggled { surface_id, .. }
            | Self::SliderChanged { surface_id, .. }
            | Self::OptionChanged { surface_id, .. }
            | Self::TextChanged { surface_id, .. }
            | Self::TextSubmitted { surface_id, .. } => *surface_id,
        }
    }
}

pub(crate) fn unit_interval(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}
