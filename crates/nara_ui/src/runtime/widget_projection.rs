use crate::{
    UiBorder, UiBrush, UiColorRole, UiDimension, UiOverflow, UiPositionMode, UiStyle, UiStyleError,
    UiTextAlignment, UiTextOverflow,
    kernel::{UiKey, UiNode, UiScrollOptions, UiText, UiVisual},
    widgets::{
        OPTION_ARROW_WIDTH, SLIDER_THUMB_WIDTH, UiProgressBar, UiScrollView, UiSlider, UiToggle,
    },
};

use super::{SurfaceInteraction, UiTarget, UiTargetBinding};

#[derive(Clone, Copy)]
pub(super) struct State {
    pub(super) focused: bool,
    enabled: bool,
    ring: bool,
    adjusting: bool,
    hovered: bool,
    pressed: bool,
}

impl State {
    pub(super) fn new(
        interaction: &SurfaceInteraction,
        key: &UiKey,
        binding: Option<&UiTargetBinding>,
        enabled: bool,
    ) -> Self {
        let matches = |target: &UiTarget| &target.key == key && Some(&target.binding) == binding;
        let focused = enabled && interaction.focused.as_ref().is_some_and(matches);
        Self {
            focused,
            enabled,
            ring: focused && interaction.show_focus_ring(),
            adjusting: focused && interaction.adjusting,
            hovered: enabled && interaction.hovered.as_ref().is_some_and(matches),
            pressed: enabled && interaction.pressed_target().is_some_and(matches),
        }
    }

    fn decorate(self, visual: Option<UiVisual>) -> Result<UiVisual, UiStyleError> {
        let mut visual = visual.unwrap_or_else(|| UiVisual::role(UiColorRole::Panel));
        if !self.enabled {
            visual = visual.with_background(role(UiColorRole::Disabled));
        } else if self.pressed {
            visual = visual.with_background(role(UiColorRole::Surface));
        }
        if self.ring {
            let border = if self.adjusting {
                UiColorRole::Accent
            } else {
                UiColorRole::Focus
            };
            visual = visual.with_border(UiBorder::new(2.0, role(border))?);
        }
        Ok(visual)
    }

    fn label(self) -> UiColorRole {
        if !self.enabled {
            UiColorRole::SecondaryText
        } else if self.hovered || self.ring {
            UiColorRole::Focus
        } else {
            UiColorRole::PrimaryText
        }
    }

    fn accent(self) -> UiColorRole {
        if !self.enabled {
            UiColorRole::SecondaryText
        } else if self.hovered || self.adjusting {
            UiColorRole::Focus
        } else {
            UiColorRole::Accent
        }
    }
}

pub(super) fn progress(
    mut node: UiNode,
    visual: Option<UiVisual>,
    progress: &UiProgressBar,
) -> Result<UiNode, UiStyleError> {
    node.style = node.style.with_overflow(UiOverflow::Clip);
    node = node.with_visual(
        visual
            .unwrap_or_else(|| UiVisual::role(UiColorRole::Panel))
            .with_background(progress.track.clone()),
    );
    if progress.fraction() > 0.0 {
        node = node.with_child(block(
            0.0,
            0.0,
            progress.fraction(),
            1.0,
            progress.fill.clone(),
        ));
    }
    if let Some(label) = &progress.label {
        node = node.with_child(text(0.0, 1.0, label, UiColorRole::PrimaryText)?);
    }
    Ok(node)
}

pub(super) fn toggle(
    node: UiNode,
    visual: Option<UiVisual>,
    toggle: &UiToggle,
    state: State,
) -> Result<UiNode, UiStyleError> {
    let mark = if toggle.checked {
        state.accent()
    } else {
        UiColorRole::Surface
    };
    let check = UiNode::new(
        UiStyle::flex()
            .with_position_mode(UiPositionMode::Absolute)
            .with_left(UiDimension::Px(8.0))
            .with_top(UiDimension::Percent(0.25))
            .with_width(UiDimension::Px(16.0))
            .with_height(UiDimension::Percent(0.50)),
    )
    .with_visual(UiVisual::role(mark).with_border(UiBorder::new(1.0, role(state.label()))?));
    let label = absolute(0.0, 0.14, 1.0, 0.86)
        .with_width(UiDimension::Auto)
        .with_left(UiDimension::Px(30.0))
        .with_right(UiDimension::Px(6.0));
    Ok(node
        .with_visual(state.decorate(visual)?)
        .with_child(check)
        .with_child(label_node(label, &toggle.label, state.label())?))
}

pub(super) fn slider(
    node: UiNode,
    visual: Option<UiVisual>,
    slider: UiSlider,
    state: State,
) -> Result<UiNode, UiStyleError> {
    let fraction = slider.fraction();
    let track = block(0.0, 0.42, 1.0, 0.16, role(UiColorRole::Surface));
    let fill = block(0.0, 0.42, fraction, 0.16, role(state.accent()));
    let thumb = block(
        fraction * (1.0 - SLIDER_THUMB_WIDTH),
        0.20,
        SLIDER_THUMB_WIDTH,
        0.60,
        role(state.label()),
    );
    Ok(node
        .with_visual(state.decorate(visual)?)
        .with_children([track, fill, thumb]))
}

pub(super) fn option(
    node: UiNode,
    visual: Option<UiVisual>,
    label: Option<&str>,
    state: State,
) -> Result<UiNode, UiStyleError> {
    let edge = OPTION_ARROW_WIDTH;
    Ok(node.with_visual(state.decorate(visual)?).with_children([
        text(0.0, edge, "<", state.accent())?,
        text(edge, 1.0 - 2.0 * edge, label.unwrap_or(""), state.label())?,
        text(1.0 - edge, edge, ">", state.accent())?,
    ]))
}

pub(super) fn scroll(mut node: UiNode, visual: Option<UiVisual>, scroll: UiScrollView) -> UiNode {
    node = node.with_scroll(
        UiScrollOptions::new(scroll.offset.to_array(), scroll.show_scrollbar)
            .with_axes(scroll.axis.horizontal(), scroll.axis.vertical()),
    );
    if let Some(visual) = visual {
        node = node.with_visual(visual);
    }
    node
}

fn block(left: f32, top: f32, width: f32, height: f32, brush: UiBrush) -> UiNode {
    UiNode::new(absolute(left, top, width, height))
        .with_visual(UiVisual::role(UiColorRole::Surface).with_background(brush))
}

fn text(left: f32, width: f32, label: &str, color: UiColorRole) -> Result<UiNode, UiStyleError> {
    label_node(absolute(left, 0.14, width, 0.86), label, color)
}

fn label_node(style: UiStyle, label: &str, color: UiColorRole) -> Result<UiNode, UiStyleError> {
    Ok(
        UiNode::new(style.with_overflow(UiOverflow::Clip)).with_text(
            UiText::new(label, 14.0)?
                .with_alignment(UiTextAlignment::Center)
                .with_brush(role(color))
                .with_overflow(UiTextOverflow::Clip),
        ),
    )
}

fn absolute(left: f32, top: f32, width: f32, height: f32) -> UiStyle {
    UiStyle::flex()
        .with_position_mode(UiPositionMode::Absolute)
        .with_left(UiDimension::Percent(left))
        .with_top(UiDimension::Percent(top))
        .with_width(UiDimension::Percent(width))
        .with_height(UiDimension::Percent(height))
}

fn role(role: UiColorRole) -> UiBrush {
    UiBrush::Role(role)
}
