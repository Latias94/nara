use nara::{
    ecs::{
        DetectChanges, NonSendMut, Res, ResMut, Resource, World,
        bevy_ecs::{change_detection::Tick, error::Result as SystemResult},
    },
    input::{
        ActionMaps, ActiveInputDevice, BindingRevision, GamepadDevices, InputSeatId, PromptFamily,
    },
    prelude::RenderTarget,
    ui::{FretHostBindings, Ui, UiDocument, UiId, UiValue},
};

use crate::{
    Failure, Round, RoundStatus, arena,
    campaign::{Campaign, Sector},
    simulation::GameplayActive,
};

use super::settings::{PromptDevices, Prompts, Settings};

// Rebuild with the nara_ui example `rebuild_fretb -- --write`.
const HUD: &[u8] = include_bytes!("hud.fretb");
const DEFAULT_CONTROLS: &str =
    "WASD / ARROWS   Fly               R / ENTER   Restart               ESC   Quit";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Readout {
    sector: Sector,
    entering_sector: bool,
    save_notice: Option<&'static str>,
    status: RoundStatus,
    cells: usize,
    shields: u32,
    shield_capacity: u32,
    seconds: u64,
}

#[derive(Resource)]
pub(super) struct HudState {
    id: UiId,
    round: Option<Readout>,
    controls: Option<(Option<Tick>, PromptFamily, BindingRevision)>,
}

impl HudState {
    pub(super) fn id(&self) -> UiId {
        self.id
    }
}

pub(super) fn setup(world: &mut World, target: RenderTarget) -> SystemResult {
    let document = UiDocument::from_fretb_with_bindings(
        HUD,
        "Hud",
        FretHostBindings {
            externs: [
                "hud.visible",
                "hud.callsign",
                "hud.objective",
                "hud.clock",
                "hud.warning",
                "hud.cells",
                "hud.cell_fraction",
                "hud.shields",
                "hud.shield_fraction",
                "hud.controls",
                "hud.show_result",
                "hud.escaped",
                "hud.result",
                "hud.reason",
            ]
            .map(String::from)
            .into(),
            ..Default::default()
        },
    )?;
    let id = world
        .get_non_send_mut::<Ui>()
        .ok_or("Night Relay HUD requires UiPlugin")?
        .mount(document, nara::ui::UiSurfaceMode::ScreenOverlay { target });
    world.insert_resource(HudState {
        id,
        round: None,
        controls: None,
    });
    Ok(())
}

pub(super) fn update(
    (round, campaign, warnings): (
        Res<Round>,
        Res<Campaign>,
        Option<Res<super::storage::SaveWarnings>>,
    ),
    (active, settings): (Option<Res<GameplayActive>>, Option<Res<Settings>>),
    maps: Res<ActionMaps>,
    device: Res<ActiveInputDevice>,
    (pads, extra): (Option<Res<GamepadDevices>>, Option<Res<PromptDevices>>),
    mut ui: NonSendMut<Ui>,
    mut state: ResMut<HudState>,
) {
    let Some(mut document) = ui.document_mut(state.id()) else {
        return;
    };
    let data = document.data_mut();
    let mut set = |name, value| {
        let path = data.path(name);
        let _ = data.set(path, value);
    };

    let controls = active.as_ref().and(settings.as_ref());
    let prompts = Prompts::new(&maps, &device, pads.as_deref(), extra.as_deref());
    let control_source = (
        controls.map(|settings| settings.last_changed()),
        prompts.family,
        maps.evaluator().revision(InputSeatId::PRIMARY),
    );
    if state.controls != Some(control_source) {
        let (prompt, callsign) = controls.map_or_else(
            || (DEFAULT_CONTROLS.into(), "".into()),
            |settings| {
                let name = if settings.callsign.is_empty() {
                    "—"
                } else {
                    &settings.callsign
                };
                (
                    prompts.hud(settings).into(),
                    format!("Callsign  {name}").into(),
                )
            },
        );
        set("hud.controls", UiValue::Str(prompt));
        set("hud.callsign", UiValue::Str(callsign));
        state.controls = Some(control_source);
    }

    set(
        "hud.visible",
        UiValue::Bool(active.as_ref().is_none_or(|active| active.0)),
    );
    set(
        "hud.show_result",
        UiValue::Bool(active.is_none() && round.status() != RoundStatus::Running),
    );

    let remaining = round.remaining();
    let readout = Readout {
        sector: campaign.sector,
        entering_sector: campaign.pending.is_some(),
        save_notice: if warnings.is_some_and(|warnings| warnings.can_retry()) {
            Some("Storage full. Pause to retry saving.")
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            {
                campaign.save_notice()
            }
            #[cfg(target_arch = "wasm32")]
            {
                None
            }
        },
        status: round.status(),
        cells: round.collected(),
        shields: round.shields(),
        shield_capacity: round.shield_capacity(),
        seconds: remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
    };
    if state.round == Some(readout) {
        return;
    }
    state.round = Some(readout);

    let objective = match (readout.sector, round.can_extract()) {
        (Sector::One, false) => "Collect all three amber cells to power the exit.",
        (Sector::One, true) => "Gate powered. Fly to the exit.",
        (Sector::Two, false) => "Sector 2 - Collect all three amber cells.",
        (Sector::Two, true) => "Sector 2 - Gate powered. Fly to the exit.",
    };
    let objective = match readout.save_notice {
        Some(notice) => format!("{objective}  {notice}").into(),
        None => objective.into(),
    };
    let (result, reason) = match readout.status {
        RoundStatus::Running => ("", ""),
        RoundStatus::Escaped if readout.entering_sector => {
            ("EXTRACTION COMPLETE", "Entering Sector 2…")
        }
        RoundStatus::Escaped => (
            "EXTRACTION COMPLETE",
            "All three cells recovered. Press R or Enter to fly again.",
        ),
        RoundStatus::Failed(Failure::TimeExpired) => {
            ("SIGNAL LOST", "Time expired. Press R or Enter to retry.")
        }
        RoundStatus::Failed(Failure::ShieldDepleted) => (
            "SIGNAL LOST",
            "Shields depleted. Press R or Enter to retry.",
        ),
    };

    for (name, value) in [
        ("hud.objective", objective),
        (
            "hud.clock",
            format!(
                "TIME  {:02}:{:02}",
                readout.seconds / 60,
                readout.seconds % 60
            )
            .into(),
        ),
        (
            "hud.cells",
            format!("Cells  {}/{}", readout.cells, arena::CELL_COUNT).into(),
        ),
        (
            "hud.shields",
            format!("Shields  {}/{}", readout.shields, readout.shield_capacity).into(),
        ),
        ("hud.result", result.into()),
        ("hud.reason", reason.into()),
    ] {
        set(name, UiValue::Str(value));
    }
    set(
        "hud.warning",
        UiValue::Bool(readout.seconds <= 8 || readout.shields <= 1),
    );
    set(
        "hud.escaped",
        UiValue::Bool(readout.status == RoundStatus::Escaped),
    );
    set(
        "hud.cell_fraction",
        UiValue::F64(readout.cells as f64 / arena::CELL_COUNT as f64),
    );
    set(
        "hud.shield_fraction",
        UiValue::F64(
            (f64::from(readout.shields) / f64::from(readout.shield_capacity.max(1))).min(1.0),
        ),
    );
}

#[cfg(test)]
mod tests {
    use nara::ui::core::layout::ViewportMetrics;

    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn post_update_sees_new_capacity_even_when_restart_tick_was_skipped_by_hud()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{PilotInput, RunRules, route::STEP};
        let mut app = crate::replay_probe::test_app()?;
        app.init_resource::<Campaign>()?
            .add_systems(nara::app::CoreStage::PostUpdate, update)?;
        setup(app.world_mut()?, RenderTarget::PrimaryWindow).unwrap();
        let shields = |world: &World| {
            let id = world.resource::<HudState>().id();
            let doc = world.non_send::<Ui>().document(id).unwrap();
            let data = doc.data();
            data.get(data.find_path("hud.shields").unwrap())
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        };
        app.update_with_delta(STEP)?;
        assert_eq!(shields(app.world()), "Shields  3/3");
        let world = app.world_mut()?;
        world
            .query::<&mut RunRules>()
            .single_mut(world)?
            .shield_charges = 5;
        app.update_with_delta(STEP)?;
        assert_eq!(app.world().resource::<Round>().shield_capacity(), 3);
        app.world_mut()?.resource_mut::<PilotInput>().restart = true;
        app.update_with_delta(STEP * 2)?;
        assert_eq!(app.world().resource::<Round>().elapsed, STEP);
        assert_eq!(shields(app.world()), "Shields  5/5");
        Ok(())
    }

    #[test]
    fn mounted_hud_draws_both_meter_tracks_and_proportional_fills() {
        let mut world = World::new();
        world.insert_non_send(Ui::default());
        setup(&mut world, RenderTarget::PrimaryWindow).unwrap();

        let id = world.resource::<HudState>().id();
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(id).unwrap();
        let data = document.data_mut();
        for (name, value) in [
            ("hud.visible", UiValue::Bool(true)),
            ("hud.cell_fraction", UiValue::F64(1.0 / 3.0)),
            ("hud.shield_fraction", UiValue::F64(0.75)),
        ] {
            let path = data.path(name);
            let _ = data.set(path, value);
        }
        document
            .prepare(ViewportMetrics::new([520.0, 460.0]), 1.0, 0.0)
            .unwrap();

        let tree = document.tree();
        let track = |key| {
            let mut nodes = vec![document.root()];
            while let Some(node) = nodes.pop() {
                if tree.key(node) == Some(key) {
                    return node;
                }
                nodes.extend_from_slice(tree.children(node));
            }
            panic!("HUD meter track {key} is missing");
        };

        for (key, fraction) in [("cell-bar", 1.0 / 3.0), ("shield-bar", 0.75)] {
            let track = track(key);
            let fill = tree.children(track)[0];
            let bounds = tree.bounds(track).unwrap();
            let fill_bounds = tree.bounds(fill).unwrap();
            assert_eq!(bounds.height, 9.0);
            assert!(bounds.width > 0.0);
            assert_eq!(tree.style(track).unwrap().background.a, 1.0);
            assert_eq!(fill_bounds.height, bounds.height);
            assert!((fill_bounds.width / bounds.width - fraction).abs() < 0.01);
        }
    }
}

#[cfg(all(test, feature = "hot-reload"))]
#[test]
fn hud_bundle_matches_its_source() {
    let source = include_str!("hud.fret").replace("\r\n", "\n");
    let module = nara::ui::parse_blueprint(&source)
        .unwrap()
        .compile(&[])
        .unwrap();
    assert_eq!(module.fretb_bytes(), Some(HUD));
}
