use nara::{
    asset::add_asset,
    ecs::{
        DetectChanges, DetectChangesMut,
        bevy_ecs::{change_detection::Tick, error::Result as SystemResult},
    },
    prelude::*,
    ui::prelude::{
        UiAlign, UiBorder, UiBrush, UiColor, UiCornerRadii, UiDimension, UiEdges, UiFlexDirection,
        UiFlexWrap, UiJustify, UiNineSlice, UiProgressBar, UiSemanticRole, UiSemantics, UiStyle,
        UiTextAlignment, UiTheme, UiThemePalette, UiVisual,
    },
};

use crate::{
    Failure, Round, RoundStatus, arena,
    campaign::{Campaign, Sector},
    simulation::GameplayActive,
};

use super::settings::Settings;

pub(super) const DOMAIN: &str = "night-relay";
pub(super) const CALLSIGN_KEY: &str = "pilot-callsign";
pub(super) const PANEL: UiColor = UiColor::rgba(0.008, 0.018, 0.029, 0.96);
pub(super) const CONTROL: UiColor = UiColor::rgba(0.013, 0.032, 0.050, 1.0);
pub(super) const EDGE: UiColor = UiColor::rgba(0.045, 0.135, 0.180, 1.0);
pub(super) const LIGHT: UiColor = UiColor::rgba(0.83, 0.94, 0.98, 1.0);
pub(super) const SECONDARY: UiColor = UiColor::rgba(0.37, 0.53, 0.61, 1.0);
pub(super) const CYAN: UiColor = UiColor::rgba(0.18, 0.75, 0.83, 1.0);
pub(super) const AMBER: UiColor = UiColor::rgba(1.0, 0.65, 0.20, 1.0);
const INK: UiColor = UiColor::rgba(0.003, 0.007, 0.014, 1.0);
const MINT: UiColor = UiColor::rgba(0.25, 0.93, 0.72, 1.0);
const LEGACY_CONTROLS: &str =
    "WASD / ARROWS   Fly               R / ENTER   Restart               ESC   Quit";

#[derive(Component)]
pub(super) enum Label {
    Vitals,
    Objective,
    Cells,
    Shields,
    Controls,
    Callsign,
    Result,
    Reason,
}

#[derive(Component)]
pub(super) enum Gauge {
    Cells,
    Shields,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Readout {
    sector: Sector,
    entering_sector: bool,
    status: RoundStatus,
    cells: usize,
    shields: u32,
    shield_capacity: u32,
    seconds: u64,
}

#[derive(Resource)]
pub(super) struct HudState {
    root: Entity,
    result_panel: Entity,
    round: Option<Readout>,
    controls: Option<(Option<Tick>, InputDeviceKind)>,
}

pub(super) fn setup(world: &mut World) -> SystemResult {
    let bezel = add_asset(world, gauge_bezel()?)?;
    let nine_slice = UiNineSlice::new(3.0, 3.0, 3.0, 3.0)?;
    world.insert_resource(UiTheme::new(
        1,
        UiThemePalette {
            surface: INK,
            panel: UiColor::rgba(0.038, 0.104, 0.139, 1.0),
            primary_text: LIGHT,
            secondary_text: SECONDARY,
            accent: CYAN,
            positive: MINT,
            warning: AMBER,
            danger: UiColor::rgba(0.91, 0.21, 0.14, 1.0),
            disabled: UiColor::rgba(0.020, 0.031, 0.043, 1.0),
            focus: AMBER,
        },
    )?);
    let padding = UiEdges::symmetric(24.0, 22.0)?;
    let root = world
        .spawn((
            UiRoot::default(),
            UiRuntimeKey::new(DOMAIN, "hud")?,
            UiNode::new(
                UiStyle::fill()
                    .with_justify_content(UiJustify::SpaceBetween)
                    .with_padding(padding),
            ),
        ))
        .id();
    let plate = UiVisual::solid(PANEL)
        .with_border(UiBorder::new(1.0, UiBrush::Solid(EDGE))?)
        .with_radii(UiCornerRadii::all(7.0)?);
    let top = world
        .spawn((
            ChildOf(root),
            plate.clone(),
            UiNode::new(
                UiStyle::flex()
                    .with_flex_direction(UiFlexDirection::Row)
                    .with_flex_wrap(UiFlexWrap::Wrap)
                    .with_align_items(UiAlign::Center)
                    .with_justify_content(UiJustify::SpaceBetween)
                    .with_gap(14.0)
                    .with_padding(UiEdges::symmetric(18.0, 10.0)?),
            ),
        ))
        .id();
    let mission = world
        .spawn((ChildOf(top), UiNode::new(UiStyle::flex().with_gap(1.0))))
        .id();
    let identity = world
        .spawn((
            ChildOf(mission),
            UiNode::new(
                UiStyle::flex()
                    .with_flex_direction(UiFlexDirection::Row)
                    .with_flex_wrap(UiFlexWrap::Wrap)
                    .with_align_items(UiAlign::Center),
            ),
        ))
        .id();
    world.spawn((
        ChildOf(identity),
        UiRuntimeKey::new(DOMAIN, "mission-title")?,
        UiNode::new(UiStyle::flex().with_padding(UiEdges::new(0.0, 14.0, 0.0, 0.0)?)),
        text("NIGHT RELAY", 28.0, CYAN)?,
    ));
    world.spawn((
        ChildOf(identity),
        Label::Callsign,
        UiRuntimeKey::new(DOMAIN, CALLSIGN_KEY)?,
        text("", 14.0, LIGHT)?,
    ));
    world.spawn((
        ChildOf(mission),
        Label::Objective,
        UiRuntimeKey::new(DOMAIN, "objective")?,
        text("", 15.0, SECONDARY)?,
    ));
    let instruments = world
        .spawn((
            ChildOf(top),
            UiNode::new(
                UiStyle::flex()
                    .with_flex_direction(UiFlexDirection::Row)
                    .with_flex_wrap(UiFlexWrap::Wrap)
                    .with_align_items(UiAlign::Center)
                    .with_gap(16.0),
            ),
        ))
        .id();
    world.spawn((
        ChildOf(instruments),
        Label::Vitals,
        UiRuntimeKey::new(DOMAIN, "vitals")?,
        text("", 19.0, LIGHT)?,
    ));
    let frame = |tint| UiVisual::image_asset(bezel, tint).with_nine_slice(nine_slice);
    gauge(world, instruments, Gauge::Cells, frame(AMBER), AMBER)?;
    gauge(world, instruments, Gauge::Shields, frame(CYAN), CYAN)?;

    world.spawn((
        ChildOf(root),
        Label::Controls,
        UiRuntimeKey::new(DOMAIN, "controls")?,
        plate.clone(),
        UiNode::new(UiStyle::flex().with_padding(UiEdges::symmetric(16.0, 10.0)?)),
        text(LEGACY_CONTROLS, 16.0, SECONDARY)?.with_alignment(UiTextAlignment::Center),
    ));
    let result = world
        .spawn((
            ChildOf(root),
            plate,
            UiNode::new(
                UiStyle::absolute(0.0, 0.0, 0.0, 132.0)
                    .with_left(UiDimension::Percent(0.26))
                    .with_top(UiDimension::Percent(0.41))
                    .with_width(UiDimension::Percent(0.48))
                    .with_justify_content(UiJustify::Center)
                    .with_gap(7.0)
                    .with_z_index(1)
                    .with_visible(false),
            ),
        ))
        .id();
    world.spawn((
        ChildOf(result),
        Label::Result,
        UiRuntimeKey::new(DOMAIN, "result-title")?,
        text("", 31.0, MINT)?.with_alignment(UiTextAlignment::Center),
    ));
    world.spawn((
        ChildOf(result),
        Label::Reason,
        UiRuntimeKey::new(DOMAIN, "result-reason")?,
        text("", 16.0, LIGHT)?.with_alignment(UiTextAlignment::Center),
    ));
    world.insert_resource(HudState {
        root,
        result_panel: result,
        round: None,
        controls: None,
    });
    Ok(())
}

fn gauge(
    world: &mut World,
    parent: Entity,
    kind: Gauge,
    frame: UiVisual,
    tint: UiColor,
) -> SystemResult {
    let (label, key, name) = match kind {
        Gauge::Cells => (Label::Cells, "cell-bar", "Power cells"),
        Gauge::Shields => (Label::Shields, "shield-bar", "Shields"),
    };
    let meter = world
        .spawn((
            ChildOf(parent),
            UiNode::new(
                UiStyle::flex()
                    .with_width(UiDimension::Px(118.0))
                    .with_flex_shrink(0.0)
                    .with_gap(3.0),
            ),
        ))
        .id();
    world.spawn((ChildOf(meter), label, text("", 14.0, LIGHT)?));
    // The progress widget paints its own track. Keep the shared bezel on its parent.
    let frame = world
        .spawn((
            ChildOf(meter),
            frame,
            UiNode::new(
                UiStyle::flex()
                    .with_height(UiDimension::Px(15.0))
                    .with_padding(UiEdges::all(3.0)?),
            ),
        ))
        .id();
    world.spawn((
        ChildOf(frame),
        kind,
        UiRuntimeKey::new(DOMAIN, key)?,
        UiNode::new(UiStyle::flex().with_height(UiDimension::Px(9.0))),
        UiSemantics::new(UiSemanticRole::Status, name)?,
        UiProgressBar {
            track: UiBrush::Solid(INK),
            fill: UiBrush::Solid(tint),
            ..UiProgressBar::new(0.0)
        },
    ));
    Ok(())
}

fn gauge_bezel() -> Result<ImageAsset, nara::asset::image::ImageAssetCreateError> {
    const SIZE: u32 = 10;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x.min(SIZE - x - 1);
            let dy = y.min(SIZE - y - 1);
            let alpha = match (dx + dy, dx.min(dy)) {
                (0, _) => 0,
                (_, 0) => 132,
                (_, 1) => 68,
                (_, 2) => 31,
                _ => 0,
            };
            pixels.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    ImageAsset::new(
        ImageExtent::new(SIZE, SIZE),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )
}

fn text(content: &str, size: f32, color: UiColor) -> Result<UiText, nara::ui::UiStyleError> {
    Ok(UiText::new(content, size)?.with_brush(UiBrush::Solid(color)))
}

pub(super) fn update(
    round: Res<Round>,
    campaign: Res<Campaign>,
    (active, settings, device): (
        Option<Res<GameplayActive>>,
        Option<Res<Settings>>,
        Option<Res<ActiveInputDevice>>,
    ),
    (mut labels, mut gauges, mut nodes): (
        Query<(&Label, &mut UiText)>,
        Query<(&Gauge, &mut UiProgressBar)>,
        Query<&mut UiNode>,
    ),
    mut state: ResMut<HudState>,
) {
    let controls = active.as_ref().and(settings.as_ref());
    let device = device
        .as_ref()
        .map_or(InputDeviceKind::default(), |device| device.primary());
    let control_source = (controls.map(|settings| settings.last_changed()), device);
    if state.controls != Some(control_source) {
        state.controls = Some(control_source);
        let prompt = controls.map_or_else(
            || LEGACY_CONTROLS.into(),
            |settings| settings.prompt(device),
        );
        let callsign = controls.map_or_else(String::new, |settings| {
            let name = if settings.callsign.is_empty() {
                "—"
            } else {
                &settings.callsign
            };
            format!("Callsign  {name}")
        });
        for (label, mut text) in &mut labels {
            let content = match label {
                Label::Controls => &prompt,
                Label::Callsign => &callsign,
                _ => continue,
            };
            let next = text.clone().with_content(content.as_str());
            text.set_if_neq(next);
        }
    }

    for (entity, visible) in [
        (state.root, active.as_ref().is_none_or(|active| active.0)),
        (
            state.result_panel,
            active.is_none() && round.status() != RoundStatus::Running,
        ),
    ] {
        if let Ok(mut node) = nodes.get_mut(entity) {
            let style = node.style();
            if style.visible() != visible {
                *node = UiNode::new(style.with_visible(visible));
            }
        }
    }

    let remaining = round.remaining();
    // A new round starts at full charge. Hot reload can change the next round's rules mid-flight.
    let shield_capacity = state
        .round
        .filter(|last| last.sector == campaign.sector && !round.elapsed.is_zero())
        .map_or(round.shields(), |last| last.shield_capacity)
        .max(1);
    let readout = Readout {
        sector: campaign.sector,
        entering_sector: campaign.pending.is_some(),
        status: round.status(),
        cells: round.collected(),
        shields: round.shields(),
        shield_capacity,
        seconds: remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
    };
    if state.round == Some(readout) {
        return;
    }
    state.round = Some(readout);

    for (kind, mut bar) in &mut gauges {
        let value = match kind {
            Gauge::Cells => readout.cells as f32 / arena::CELL_COUNT as f32,
            Gauge::Shields => readout.shields as f32 / readout.shield_capacity as f32,
        };
        if bar.value != value {
            bar.value = value;
        }
    }

    for (label, mut text) in &mut labels {
        let next = match label {
            Label::Vitals => text
                .clone()
                .with_content(format!(
                    "TIME  {:02}:{:02}",
                    readout.seconds / 60,
                    readout.seconds % 60,
                ))
                .with_brush(UiBrush::Solid(
                    if readout.seconds <= 8 || readout.shields <= 1 {
                        AMBER
                    } else {
                        LIGHT
                    },
                )),
            Label::Cells => {
                text.clone()
                    .with_content(format!("Cells  {}/{}", readout.cells, arena::CELL_COUNT))
            }
            Label::Shields => text.clone().with_content(format!(
                "Shields  {}/{}",
                readout.shields, readout.shield_capacity,
            )),
            Label::Controls | Label::Callsign => continue,
            Label::Objective => {
                text.clone()
                    .with_content(match (readout.sector, round.can_extract()) {
                        (Sector::One, false) => "Collect all three amber cells to power the exit.",
                        (Sector::One, true) => "Gate powered. Fly to the exit.",
                        (Sector::Two, false) => "Sector 2 - Collect all three amber cells.",
                        (Sector::Two, true) => "Sector 2 - Gate powered. Fly to the exit.",
                    })
            }
            Label::Result => {
                let (caption, color) = match readout.status {
                    RoundStatus::Running => ("", LIGHT),
                    RoundStatus::Escaped => ("EXTRACTION COMPLETE", MINT),
                    RoundStatus::Failed(_) => ("SIGNAL LOST", AMBER),
                };
                text.clone()
                    .with_content(caption)
                    .with_brush(UiBrush::Solid(color))
            }
            Label::Reason => text.clone().with_content(match readout.status {
                RoundStatus::Running => "",
                RoundStatus::Escaped if readout.entering_sector => "Entering Sector 2…",
                RoundStatus::Escaped => "All three cells recovered. Press R or Enter to fly again.",
                RoundStatus::Failed(Failure::TimeExpired) => {
                    "Time expired. Press R or Enter to retry."
                }
                RoundStatus::Failed(Failure::ShieldDepleted) => {
                    "Shields depleted. Press R or Enter to retry."
                }
            }),
        };
        text.set_if_neq(next);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara::{
        app::App,
        asset::AssetPlugin,
        input::{InputPlugin, InputPointerId, InputSeatId, InputWindowId},
        ui::{
            UiPlugin, UiSize, UiSurfaceContentTransform, UiSurfaceEndpoint, UiSurfaceId,
            UiSurfaceSlot, install_ui_surface,
            kernel::{UiLocalKey, UiPaintPrimitive, UiResolvedBrush},
            ui_candidate_frame,
        },
    };

    use super::*;

    #[test]
    fn both_gauges_have_visible_tracks_and_share_one_nine_slice_image() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin::default()))
            .unwrap();
        let surface = UiSurfaceId::new(1).unwrap();
        let endpoint = UiSurfaceEndpoint::new(
            InputWindowId::PRIMARY,
            InputSeatId::PRIMARY,
            InputPointerId::PRIMARY,
        );
        let transform =
            UiSurfaceContentTransform::direct(UiSize::new(1152.0, 768.0).unwrap(), 1.0).unwrap();
        let world = app.world_mut().unwrap();
        install_ui_surface(
            world,
            UiSurfaceSlot::new(surface, endpoint, transform).unwrap(),
        )
        .unwrap();
        setup(world).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let frame = ui_candidate_frame(app.world(), surface).unwrap().unwrap();

        for name in ["cell-bar", "shield-bar"] {
            let key = UiLocalKey::runtime(DOMAIN, name).unwrap();
            let layout = frame
                .layouts()
                .iter()
                .find(|fact| fact.key().and_then(|key| key.local_key()) == Some(&key))
                .unwrap();
            assert!(layout.visible());
            assert_eq!(layout.rect().size().height(), 9.0);
        }

        let frames = frame
            .paint()
            .iter()
            .filter_map(|paint| match paint {
                UiPaintPrimitive::Rect {
                    brush:
                        Some(UiResolvedBrush::Image {
                            image,
                            slice: Some(_),
                            ..
                        }),
                    ..
                } => Some(image),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], frames[1]);
    }
}
