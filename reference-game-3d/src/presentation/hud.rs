use std::error::Error;

use nara::{
    ecs::{Local, With},
    prelude::*,
    ui::{UiAlign, UiBrush, UiColor, UiEdges, UiJustify, UiStyle, UiStyleError, UiVisual},
};

use crate::simulation::{Phase, Run};

const PANEL: UiColor = UiColor::rgba(0.012, 0.025, 0.037, 0.93);
const HEADING: UiColor = UiColor::rgba(0.35, 0.86, 0.98, 1.0);
const TEXT: UiColor = UiColor::rgba(0.88, 0.94, 0.98, 1.0);
const CONTROLS: &str =
    "WASD / Arrows  Move     Space  Jump     E  Fire pulse     Esc  Pause     R  Restart";

#[derive(Component)]
struct Objective;

pub(super) fn install(app: &mut App) -> Result<(), Box<dyn Error>> {
    let world = app.world_mut()?;
    let initial_objective = objective(world.resource::<Run>());
    let root = world
        .spawn((
            UiRoot::default(),
            UiRuntimeKey::new("relay-vault", "hud")?,
            UiNode::new(
                UiStyle::fill()
                    .with_padding(UiEdges::all(16.0)?)
                    .with_align_items(UiAlign::Start)
                    .with_justify_content(UiJustify::SpaceBetween),
            ),
        ))
        .id();
    let plate = UiStyle::flex().with_padding(UiEdges::symmetric(13.0, 8.0)?);
    let mission = world
        .spawn((
            ChildOf(root),
            UiNode::new(plate.with_gap(3.0)),
            UiVisual::solid(PANEL),
        ))
        .id();
    world.spawn((ChildOf(mission), label("RELAY VAULT", 14.0, HEADING)?));
    world.spawn((
        ChildOf(mission),
        Objective,
        label(initial_objective, 18.0, TEXT)?,
    ));
    world.spawn((
        ChildOf(root),
        UiNode::new(plate),
        UiVisual::solid(PANEL),
        label(CONTROLS, 14.0, TEXT)?,
    ));
    app.add_systems(Update, update)?;
    Ok(())
}

fn label(text: &str, size: f32, color: UiColor) -> Result<UiText, UiStyleError> {
    Ok(UiText::new(text, size)?.with_brush(UiBrush::Solid(color)))
}

fn objective(run: &Run) -> &'static str {
    if run.paused {
        return "Paused. Press Esc to resume.";
    }
    match run.phase {
        Phase::FindCell => "Jump the ridge and collect the amber power cell.",
        Phase::ChargeGate => "Press E to fire a pulse at the blue relay.",
        Phase::Escape => "Pass through the gate and reach the green exit.",
        Phase::Won => "Vault cleared. Press R to start a new run.",
    }
}

fn update(
    run: Res<Run>,
    mut last: Local<Option<&'static str>>,
    mut labels: Query<&mut UiText, With<Objective>>,
) {
    let content = objective(&run);
    if *last != Some(content)
        && let Ok(mut text) = labels.single_mut()
    {
        *text = text.clone().with_content(content);
        *last = Some(content);
    }
}
