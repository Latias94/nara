use nara::prelude::*;

use crate::{
    DemoResult, sim_lod,
    simulation::{self, TideportSimulation},
};

#[cfg(not(target_arch = "wasm32"))]
use crate::save_state;

#[derive(Default, Resource, UiBindable)]
pub struct TideportHud {
    pub countdown: String,
    pub tide: String,
    pub bridge: String,
    pub train: String,
    pub ferry: String,
    pub residents: String,
    pub lod: String,
    pub lod_legend: String,
    pub camera_title: String,
    pub camera_subtitle: String,
    pub time_scale: String,
    pub music: String,
    pub controls: String,
}

#[derive(Resource, Clone, Copy)]
struct HudRuntime {
    id: UiId,
    entity: Entity,
}

// Regenerate with cargo run --locked -p nara_ui --features fret-authoring --example rebuild_fretb -- --write
const HUD: &[u8] = include_bytes!("hud.fretb");

fn hud_document() -> Result<UiDocument, nara::ui::UiAssetError> {
    UiDocument::from_fretb_with_bindings(
        HUD,
        "TideportHud",
        FretHostBindings {
            externs: TideportHud::FIELDS
                .iter()
                .map(|field| format!("tideport.{field}"))
                .collect(),
            actions: [
                "tideport.bridge_toggle",
                "tideport.camera_overview",
                "tideport.camera_bridge",
                "tideport.camera_quay",
                "tideport.camera_vessels",
                "tideport.speed_down",
                "tideport.speed_up",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            ..Default::default()
        },
    )
}

pub fn install(app: &mut App, target: RenderTarget) -> DemoResult {
    let document = hud_document()?;
    let overlay = UiOverlay::new(document).with_target(target);
    let id = overlay.id();
    let entity = app.world_mut()?.spawn(overlay).id();
    app.insert_resource(HudRuntime { id, entity })?
        .bind_ui_resource_with_mode::<TideportHud>(id, "tideport", UiLivePreviewMode::Live)?
        .add_systems(
            Update,
            (
                apply_actions.before(crate::scene_visuals::update_camera),
                refresh.after(crate::scene_visuals::update_camera),
            ),
        )?
        .add_systems(PreUpdate, controls.after(InputSet::ProjectInput))?;
    Ok(())
}

fn refresh(
    simulation: Res<TideportSimulation>,
    mut hud: ResMut<TideportHud>,
    ferry: Res<crate::ferry::Ferry>,
    nav: Res<NavMesh3dQuery>,
    #[cfg(feature = "audio")] playback: Option<Res<crate::music::Playback>>,
) {
    hud.countdown = simulation.countdown_label();
    let level = crate::world::water_level(simulation.tide_height);
    let surge = level - crate::world::SEA_LEVEL;
    hud.tide = format!(
        "Tide {level:+.2} m  (surge +{surge:.2} m · seawall +{:.1} m)",
        crate::world::LAND
    );
    hud.bridge = format!(
        "Bridge {}  lift {:.0}%",
        simulation.bridge_label(),
        simulation.bridge.progress() * 100.0
    );
    hud.train = format!("Last train {}", train_label(simulation.train_status));
    let policy = nav.off_mesh_link_policy(ferry.plank);
    let gate = match policy {
        Some(OffMeshLinkPolicy::Open) => "OPEN",
        Some(OffMeshLinkPolicy::DrainOnly) => "DRAIN ONLY",
        _ => "CLOSED",
    };
    hud.ferry = format!(
        "Ferry {}  /  Gangplank {gate}  /  [5] Follow",
        ferry_label(simulation.ferry_status)
    );
    hud.residents = format!(
        "Residents {} remaining / {} evacuated / {} stranded",
        simulation.active_count(),
        simulation.evacuated,
        simulation.stranded
    );
    hud.lod = format!(
        "Sim-LOD live {} abstract {}  +{} / -{}  local stalls {}",
        sim_lod::live_count(&simulation),
        sim_lod::abstracted_count(&simulation),
        simulation.promotions,
        simulation.demotions,
        simulation.local_bank_stalls
    );
    hud.lod_legend = "Sim-LOD Legend: Orange = Live (ECS+Nav) · Blue = Abstract".into();
    let (title, subtitle) = camera_tour_copy(simulation.camera_preset);
    hud.camera_title = title.into();
    hud.camera_subtitle = match (simulation.camera_preset, simulation.ferry_status) {
        (5, simulation::FERRY_ARRIVED) => "All four evacuees have reached the outer harbor",
        (5, simulation::FERRY_SAILING) => {
            "Keep the bridge raised until the ferry clears the channel"
        }
        (5, _) if policy == Some(OffMeshLinkPolicy::DrainOnly) => {
            "Last passenger crossing · no new boarders"
        }
        _ => subtitle,
    }
    .into();
    hud.time_scale = format!("{:.0}x", simulation.time_scale);
    let (phase, _) = crate::music::score_state_for(simulation.sim_seconds).mix();
    #[cfg(feature = "audio")]
    let status = match playback {
        Some(player) if !player.music_muted => "[M] MUSIC: LIVE",
        Some(_) => "[M] MUSIC: MUTED",
        None => "MUSIC: MUTED",
    };
    #[cfg(not(feature = "audio"))]
    let status = "MUSIC: MUTED";
    hud.music = format!("{status}  /  {phase}");
    #[cfg(not(target_arch = "wasm32"))]
    let controls = "Space bridge  +/- time  V quality  H HUD  F5/F9 save";
    #[cfg(target_arch = "wasm32")]
    let controls = "Space bridge  +/- time  V quality  H HUD";
    hud.controls = controls.into();
}

pub fn camera_tour_copy(preset: u8) -> (&'static str, &'static str) {
    match preset {
        2 => (
            "Cam 2 · Drawbridge & Nav Flow",
            "Bridge walkway corridor, crossing gates & dry-quay queues · [Space] raise/lower bridge",
        ),
        3 => (
            "Cam 3 · Shoreline & Reflection Quay",
            "CoastalHarbor water, planar reflection, seawall foam & tide gauge · [+/-] advance tide",
        ),
        4 => (
            "Cam 4 · Harbor Vessels & Current",
            "Buoyant moored boats & buoys driven by WaterSurfaceSampler3d · [+/-] storm swell",
        ),
        5 => (
            "Cam 5 · Evacuation Ferry",
            "Raise the bridge with [Space] at 03:40 remaining for the last passenger",
        ),
        _ => (
            "Cam 1 · Harbor Overview",
            "[5] Boarding camera · [Space] raise bridge for ferry · [+/-] speed",
        ),
    }
}

fn train_label(status: u8) -> &'static str {
    match status {
        simulation::TRAIN_WAITING => "WAITING",
        simulation::TRAIN_CROSSING => "CROSSING",
        simulation::TRAIN_ARRIVED => "ARRIVED",
        _ => "APPROACHING",
    }
}

fn ferry_label(status: u8) -> &'static str {
    match status {
        simulation::FERRY_SAILING => "SAILING",
        simulation::FERRY_ARRIVED => "ARRIVED",
        _ => "WAITING",
    }
}

fn apply_actions(
    mut actions: MessageReader<UiActionEvent>,
    runtime: Res<HudRuntime>,
    mut simulation: ResMut<TideportSimulation>,
) {
    for action in actions.read().filter(|action| action.ui == runtime.id) {
        match action.name.as_deref() {
            Some("tideport.bridge_toggle") => {
                simulation.bridge.target_closed = !simulation.bridge.target_closed;
            }
            Some("tideport.camera_overview") => simulation.camera_preset = 1,
            Some("tideport.camera_bridge") => simulation.camera_preset = 2,
            Some("tideport.camera_quay") => simulation.camera_preset = 3,
            Some("tideport.camera_vessels") => simulation.camera_preset = 4,
            Some("tideport.speed_down") => {
                simulation.time_scale = (simulation.time_scale * 0.5).max(1.0);
            }
            Some("tideport.speed_up") => {
                simulation.time_scale = (simulation.time_scale * 2.0).min(8.0);
            }
            _ => {}
        }
    }
}

fn controls(world: &mut World) {
    #[cfg(feature = "audio")]
    if world
        .resource::<ButtonInput<KeyCode>>()
        .just_pressed(KeyCode::KeyM)
        && let Some(mut playback) = world.get_resource_mut::<crate::music::Playback>()
    {
        playback.music_muted = !playback.music_muted;
    }
    let (bridge, preset, faster, slower, quality, hud_toggle, save, load, left, right, up, down) = {
        let keys = world.resource::<ButtonInput<KeyCode>>();
        (
            keys.just_pressed(KeyCode::Space),
            [
                (KeyCode::Digit1, 1_u8),
                (KeyCode::Digit2, 2_u8),
                (KeyCode::Digit3, 3_u8),
                (KeyCode::Digit4, 4_u8),
                (KeyCode::Digit5, 5_u8),
            ]
            .into_iter()
            .find_map(|(key, value)| keys.just_pressed(key).then_some(value)),
            keys.just_pressed(KeyCode::Equal),
            keys.just_pressed(KeyCode::Minus),
            keys.just_pressed(KeyCode::KeyV),
            keys.just_pressed(KeyCode::KeyH),
            keys.just_pressed(KeyCode::F5),
            keys.just_pressed(KeyCode::F9),
            keys.pressed(KeyCode::KeyA),
            keys.pressed(KeyCode::KeyD),
            keys.pressed(KeyCode::KeyW),
            keys.pressed(KeyCode::KeyS),
        )
    };
    let mouse_orbit = world
        .resource::<ButtonInput<MouseButton>>()
        .pressed(MouseButton::Right);
    let (mouse_x, mouse_y) = if mouse_orbit {
        world
            .resource::<InputFrame>()
            .edges()
            .iter()
            .filter_map(|edge| match &edge.kind {
                InputEdgeKind::MouseMotion { delta, .. } => Some(*delta),
                _ => None,
            })
            .fold((0.0, 0.0), |(x, y), delta| (x + delta.x, y + delta.y))
    } else {
        (0.0, 0.0)
    };

    if bridge {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.bridge.target_closed = !simulation.bridge.target_closed;
    }
    if let Some(preset) = preset {
        world.resource_mut::<TideportSimulation>().camera_preset = preset;
        if preset == 4 {
            sim_lod::reconcile_for_focus(world, 2);
        } else if preset == 1 {
            sim_lod::reconcile_for_focus(world, 0);
        }
    }
    if faster || slower {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.time_scale = if faster {
            (simulation.time_scale * 2.0).min(8.0)
        } else {
            (simulation.time_scale * 0.5).max(1.0)
        };
    }
    if quality {
        let current = world.resource::<TideportSimulation>().quality_tier;
        let next_quality =
            RenderQualityTier::ALL[(current as usize + 1) % RenderQualityTier::ALL.len()];
        crate::world::apply_quality(world, next_quality);
    }
    if hud_toggle {
        let visible = {
            let mut simulation = world.resource_mut::<TideportSimulation>();
            simulation.hud_visible = !simulation.hud_visible;
            simulation.hud_visible
        };
        let entity = world.resource::<HudRuntime>().entity;
        if let Some(mut overlay) = world.get_mut::<UiOverlay>(entity) {
            overlay.visible = visible;
        }
    }
    if left {
        crate::scene_visuals::overview_orbit(world, -1.0);
    }
    if right {
        crate::scene_visuals::overview_orbit(world, 1.0);
    }
    if up {
        crate::scene_visuals::overview_tilt(world, -1.0);
    }
    if down {
        crate::scene_visuals::overview_tilt(world, 1.0);
    }
    if mouse_orbit {
        crate::scene_visuals::overview_orbit(world, mouse_x * 0.008);
        crate::scene_visuals::overview_tilt(world, mouse_y * 0.008);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if save
            && let Some(message) =
                save_status("F5 save", save_state::save_file(world).map(|()| true))
        {
            eprintln!("{message}");
        }
        if load && let Some(message) = save_status("F9 load", save_state::load_file(world)) {
            eprintln!("{message}");
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = (save, load);
}

#[cfg(not(target_arch = "wasm32"))]
fn save_status(action: &str, result: DemoResult<bool>) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => Some(format!("Tideport {action}: no saved game found")),
        Err(error) => Some(format!("Tideport {action} failed: {error}")),
    }
}

#[test]
fn hud_binds_every_field_and_action() -> DemoResult {
    let bound = hud_document()?.host_contract();
    let declared = UiDocument::from_fretb(HUD, "TideportHud")?.host_contract();
    assert_eq!(bound, declared);
    assert_eq!(bound.paths.len(), TideportHud::FIELDS.len());
    assert_eq!(bound.actions.len(), 7);
    Ok(())
}

#[cfg(feature = "ui-source")]
#[test]
fn hud_bundle_matches_its_source() -> DemoResult {
    let compiled = compile_fretb(include_str!("hud.fret"))?;
    assert!(
        compiled == HUD,
        "hud.fretb is stale. Run the nara_ui rebuild_fretb example with --write."
    );
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn save_status_reports_the_action_and_cause() {
    for action in ["F5 save", "F9 load"] {
        let message = save_status(action, Err("snapshot rejected".into())).unwrap();
        assert_eq!(
            message,
            format!("Tideport {action} failed: snapshot rejected")
        );
    }
    assert_eq!(
        save_status("F9 load", Ok(false)).as_deref(),
        Some("Tideport F9 load: no saved game found")
    );
    assert!(save_status("F5 save", Ok(true)).is_none());
}
