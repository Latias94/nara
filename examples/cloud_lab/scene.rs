use crate::{
    forms::Family,
    lighting::{Rig, direction},
    pipeline::CloudLabPipeline,
};
use nara::{prelude::*, render_core::ViewPipelineId, render_wgpu::RenderPassRegistry};

const STAGES: [&str; 7] = [
    "01 Ellipsoids",
    "02 Distance",
    "03 Voxels",
    "04 Erosion",
    "05 Shadows",
    "06 Scattering",
    "07 Composite",
];
const ACTIONS: [&str; 24] = [
    "lab.orbit",
    "lab.sun",
    "lab.fly",
    "lab.pause",
    "lab.new_seed",
    "lab.reset",
    "lab.cumulus",
    "lab.cnimbus",
    "lab.cirrus",
    "lab.lenticular",
    "lab.mammatus",
    "lab.strato",
    "lab.supercell",
    "lab.sea",
    "lab.inspect",
    "lab.alpine",
    "lab.silver",
    "lab.dawn",
    "lab.gold",
    "lab.ember",
    "lab.storm",
    "lab.moon",
    "lab.compare",
    "lab.slice",
];

#[derive(Clone, Copy, Default, PartialEq)]
enum Mode {
    #[default]
    Orbit,
    Sun,
    Fly,
}

#[derive(Resource, Clone, Copy, PartialEq)]
pub struct Studio {
    pub family: Family,
    pub rig: Rig,
    pub seed: u32,
    pub sun: [f32; 2],
    pub angles: [f32; 2],
    pub focus: Vec3,
    pub distance: f32,
    zoom: f32,
    pub seconds: f32,
    pub paused: bool,
    pub stage: u32,
    pub compare: bool,
    pub slice: bool,
    mode: Mode,
    visible: bool,
    drag: Option<MouseButton>,
    cursor: Option<Vec2>,
}
impl Default for Studio {
    fn default() -> Self {
        Self::new(Family::Cumulus, Rig::Gold)
    }
}
impl Studio {
    pub fn new(family: Family, rig: Rig) -> Self {
        let [height, distance, pitch, _] = family.profile();
        Self {
            family,
            rig,
            seed: 42,
            sun: rig.light().angles,
            angles: [0., pitch],
            focus: Vec3::Y * height,
            distance,
            zoom: distance,
            seconds: 0.,
            paused: false,
            stage: 7,
            compare: false,
            slice: false,
            mode: Mode::Orbit,
            visible: true,
            drag: None,
            cursor: None,
        }
    }
    pub fn eye(self) -> Vec3 {
        self.focus - direction(self.angles) * self.distance
    }
    pub fn diagnostic(self) -> u32 {
        if self.compare && self.stage == 7 {
            1
        } else {
            self.stage
        }
    }
    fn action(&mut self, action: &str) {
        match action {
            "lab.orbit" => self.mode = Mode::Orbit,
            "lab.sun" => self.mode = Mode::Sun,
            "lab.fly" => self.mode = Mode::Fly,
            "lab.pause" => self.paused = !self.paused,
            "lab.new_seed" => self.seed = self.seed.wrapping_add(1),
            "lab.reset" => *self = Self::default(),
            "lab.inspect" => {
                self.stage = self.diagnostic() % 7 + 1;
                if self.stage == 7 {
                    self.compare = false;
                }
            }
            "lab.compare" => self.compare = !self.compare,
            "lab.slice" => self.slice = !self.slice,
            "lab.hide" => self.visible = !self.visible,
            _ => {
                if let Some(index) = ACTIONS[6..14].iter().position(|a| *a == action) {
                    let next = Self::new(Family::ALL[index], self.rig);
                    self.family = next.family;
                    self.angles = next.angles;
                    self.focus = next.focus;
                    self.distance = next.distance;
                    self.zoom = next.zoom;
                } else if let Some(index) = ACTIONS[15..22].iter().position(|a| *a == action) {
                    self.rig = Rig::ALL[index];
                    self.sun = self.rig.light().angles;
                }
            }
        }
    }
    fn pointer(&mut self, frame: &InputFrame) {
        for (index, edge) in frame.edges().iter().enumerate() {
            match edge.kind {
                InputEdgeKind::PointerButton {
                    button,
                    phase,
                    position,
                    ..
                } => {
                    if phase == ButtonTransitionPhase::Released {
                        if self.drag == Some(button) {
                            self.drag = None;
                        }
                    } else if !frame.is_consumed(index)
                        && matches!(button, MouseButton::Left | MouseButton::Right)
                    {
                        self.drag = Some(button);
                        self.cursor = position.or(self.cursor);
                    }
                }
                InputEdgeKind::PointerLeft { .. } | InputEdgeKind::PointerCaptureLost { .. } => {
                    self.drag = None;
                    self.cursor = None;
                }
                InputEdgeKind::PointerMoved { position, .. } => {
                    if let (Some(previous), Some(button)) =
                        (self.cursor.replace(position), self.drag)
                    {
                        let d = (position - previous) * 0.005;
                        if button == MouseButton::Right || self.mode == Mode::Sun {
                            self.sun[0] += d.x;
                            self.sun[1] = (self.sun[1] - d.y).clamp(-0.18, 1.55);
                        } else {
                            let eye = self.eye();
                            let sign = if self.mode == Mode::Fly { 1. } else { -1. };
                            self.angles[0] += sign * d.x;
                            self.angles[1] = (self.angles[1] - sign * d.y).clamp(-1.53, 1.53);
                            if self.mode == Mode::Fly {
                                self.focus = eye + direction(self.angles) * self.distance;
                            }
                        }
                    }
                }
                InputEdgeKind::Wheel { delta, unit, .. } if !frame.is_consumed(index) => {
                    let scale = if matches!(unit, nara::input::MouseWheelUnit::Lines) {
                        0.12
                    } else {
                        0.002
                    };
                    self.zoom = (self.zoom * (-delta.y * scale).exp()).clamp(0.12, 28.);
                }
                _ => {}
            }
        }
    }
}

#[derive(Resource, UiBindable)]
struct Hud {
    status: String,
    pause_label: String,
    visible: bool,
    mode: f32,
    family: f32,
    rig: f32,
    show_compare: bool,
    show_slice: bool,
    show_inspect: bool,
}
impl From<Studio> for Hud {
    fn from(s: Studio) -> Self {
        Self {
            status: format!(
                "{:?} · {:?} · Seed #{} · {}",
                s.family,
                s.rig,
                s.seed,
                STAGES[s.diagnostic() as usize - 1]
            ),
            pause_label: if s.paused { "Resume" } else { "Pause" }.into(),
            visible: s.visible,
            mode: s.mode as u32 as f32,
            family: s.family as u32 as f32,
            rig: s.rig as u32 as f32,
            show_compare: s.compare,
            show_slice: s.slice,
            show_inspect: s.diagnostic() != 7,
        }
    }
}
fn controls(
    mut studio: ResMut<Studio>,
    mut hud: ResMut<Hud>,
    mut events: MessageReader<UiActionEvent>,
    keys: Res<ButtonInput<KeyCode>>,
    frame: Res<InputFrame>,
    time: Res<VirtualTime>,
) {
    use KeyCode::*;
    let mut s = *studio;
    for event in events.read() {
        if let Some(name) = event.name.as_deref() {
            s.action(name);
        }
    }
    let boost = keys.pressed(ShiftLeft) || keys.pressed(ShiftRight);
    for (key, action) in [
        Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8,
    ]
    .into_iter()
    .zip(&ACTIONS[6..14])
    .chain(
        [F1, F2, F3, F4, F5, F6, F7]
            .into_iter()
            .zip(&ACTIONS[15..22]),
    ) {
        if keys.just_pressed(key) && (key != F3 || boost) {
            s.action(action);
        }
    }
    for (key, action) in [
        (Space, "lab.pause"),
        (KeyR, "lab.reset"),
        (KeyN, "lab.new_seed"),
        (KeyI, "lab.inspect"),
        (KeyC, "lab.compare"),
        (KeyX, "lab.slice"),
        (KeyH, "lab.hide"),
    ] {
        if keys.just_pressed(key) {
            s.action(action);
        }
    }
    if s != *studio {
        *hud = s.into();
    }
    s.pointer(&frame);
    let axis = |a, b| f32::from(keys.pressed(a)) - f32::from(keys.pressed(b));
    let f = direction(s.angles);
    let movement = f * axis(KeyW, KeyS)
        + f.cross(Vec3::Y).normalize() * axis(KeyD, KeyA)
        + Vec3::Y * axis(KeyE, KeyQ);
    let dt = time.delta_seconds().min(0.08);
    s.focus += movement.normalize_or_zero() * dt * if boost { 7. } else { 1.75 };
    s.distance = if (s.distance - s.zoom).abs() < 0.0001 {
        s.zoom
    } else {
        s.zoom + (s.distance - s.zoom) * (-14. * dt).exp()
    };
    studio.set_if_neq(s);
}
fn animate(mut s: ResMut<Studio>, time: Res<VirtualTime>) {
    if !s.paused && !time.delta.is_zero() {
        s.seconds += time.delta_seconds().min(0.08);
    }
}

pub fn setup(
    app: &mut App,
    target: RenderTarget,
    studio: Studio,
    interactive: bool,
) -> crate::Result {
    app.insert_resource(studio)?;
    install_systems(app, interactive)?;
    let world = app.world_mut()?;
    {
        let mut registry = world.non_send_mut::<RenderPassRegistry>();
        registry.remove_view_pass(ViewPipelineId::RENDER_3D);
        registry.register_view_pass(ViewPipelineId::RENDER_3D, CloudLabPipeline::default())?;
    }
    world.spawn((
        Camera3d {
            target,
            msaa: MsaaSamples::Off,
            ..Default::default()
        },
        Transform3d::from_translation(studio.eye()).looking_at(studio.focus, Vec3::Y),
        HdrSettings::aces(),
        BloomSettings {
            enabled: true,
            mode: BloomMode::MipChain,
            threshold: 1.15,
            soft_knee: 0.28,
            intensity: 0.075,
            radius: 5.,
        },
    ));
    if interactive {
        let doc = UiDocument::from_fretb_with_bindings(
            include_bytes!("cloud_lab.fretb"),
            "Studio",
            FretHostBindings {
                externs: Hud::FIELDS
                    .iter()
                    .map(|field| format!("lab.{field}"))
                    .collect(),
                actions: ACTIONS.iter().map(|s| (*s).into()).collect(),
                ..Default::default()
            },
        )?;
        let overlay = UiOverlay::new(doc).with_target(target);
        let id = overlay.id();
        world.spawn(overlay);
        app.insert_resource(Hud::from(studio))?
            .bind_ui_resource::<Hud>(id, "lab")?;
    }
    Ok(())
}

#[test]
fn hud_actions_match_presets_and_comparison_order() {
    let mut studio = Studio::default();
    for (name, family) in ACTIONS[6..14].iter().zip(Family::ALL) {
        studio.action(name);
        assert_eq!(studio.family, family);
    }
    for (name, rig) in ACTIONS[15..22].iter().zip(Rig::ALL) {
        studio.action(name);
        assert_eq!(studio.rig, rig);
        assert_eq!(studio.sun, rig.light().angles);
    }
    studio.action("lab.compare");
    for stage in 1..=6 {
        assert!(studio.compare);
        assert_eq!(studio.diagnostic(), stage);
        studio.action("lab.inspect");
    }
    assert_eq!(studio.diagnostic(), 7);
    assert!(!studio.compare);
    studio.action("lab.reset");
    assert!(studio == Studio::default());
}

fn install_systems(app: &mut App, interactive: bool) -> Result<(), PluginError> {
    app.add_systems(Update, animate)?;
    if interactive {
        app.add_systems(Update, controls.before(animate))?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn cloud_lab_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, true).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
