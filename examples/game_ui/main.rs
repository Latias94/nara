//! A standalone Fret menu with an ECS binding, CJK input, sound, and gamepad navigation.

use std::error::Error;

use nara::{
    ecs::bevy_ecs::message::MessageReader,
    prelude::*,
    ui::{
        FontFace, Ui, UiActionEvent, UiDocument, UiId, UiSounds, UiSurfaceMode, UiValue,
        binding::{UiBindable, UiBindingAppExt},
        parse_blueprint,
    },
};

mod verify;

type ExampleResult<T> = Result<T, Box<dyn Error>>;
const CUE: &str = "audio/pickup.wav";

#[derive(Debug, Default, Resource)]
struct Menu {
    callsign: String,
    pulses: u32,
}

impl UiBindable for Menu {
    const FIELDS: &'static [&'static str] = &["callsign", "pulses"];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        match field {
            "callsign" => Some(UiValue::Str(self.callsign.as_str().into())),
            "pulses" => Some(UiValue::I64(self.pulses.into())),
            _ => None,
        }
    }

    fn set_ui_field(&mut self, field: &str, value: &UiValue) -> bool {
        if let ("callsign", UiValue::Str(value)) = (field, value)
            && self.callsign != value.as_ref()
        {
            self.callsign = value.to_string();
            return true;
        }
        false
    }
}

#[derive(Resource)]
struct MenuDocument(UiId);

fn main() -> ExampleResult<()> {
    let verify = match std::env::args().nth(1).as_deref() {
        None => false,
        Some("--verify-window") => true,
        Some(flag) => return Err(format!("unknown option {flag}").into()),
    };
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara Game UI")
            .with_window_size(640, 400)
            .without_gamepad(),
    )?;
    #[cfg(all(
        feature = "gamepad",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if !verify {
        app.add_plugin(nara::input::GamepadPlugin::process_owned(true))?;
    }
    #[cfg(feature = "debug-hud")]
    app.add_plugin(nara::ui::UiDebugHudPlugin)?;

    let mut document = UiDocument::new(parse_blueprint(include_str!("menu.fret"))?, "Menu")?;
    document.register_font_face(&FontFace::from_bytes(
        include_bytes!("../../reference-game/assets/fonts/NotoSansSC-Callsign.otf").to_vec(),
        0,
    )?);
    let world = app.world_mut()?;
    let id = world.non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let sound = AudioClip::from_bytes(include_bytes!("../assets/pickup.wav"))?;
    world.resource_mut::<UiSounds>().insert(CUE, sound);
    app.insert_resource(MenuDocument(id))?
        .init_resource::<Menu>()?
        .bind_ui_resource::<Menu>(id, "menu")?
        .add_systems(Update, apply_actions)?;

    let completion = verify.then(|| verify::install(&mut app)).transpose()?;
    app.run()?;
    if let Some(completion) = completion {
        completion.try_recv()??;
        println!("Nara Game UI verified native menu, gamepad cue, CJK IME, and steady GPU work");
    }
    Ok(())
}

fn apply_actions(
    id: Res<MenuDocument>,
    mut menu: ResMut<Menu>,
    mut events: MessageReader<UiActionEvent>,
) {
    for event in events.read().filter(|event| event.ui == id.0) {
        if event.name.as_deref() == Some("menu.pulse") {
            menu.pulses = menu.pulses.saturating_add(1);
        }
    }
}
