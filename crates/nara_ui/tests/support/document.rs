use fret_core::{NodeId, layout::ViewportMetrics};
use fret_data::{BlueprintError, UiBlueprint};
use nara_ui::UiDocument;

#[path = "package.rs"]
pub mod package;

pub fn blueprint(source: &str) -> Result<UiBlueprint, BlueprintError> {
    package::blueprint(
        source,
        &[(
            "audio/click.wav",
            include_bytes!("../../assets/fret-ui-app/cues/click.wav"),
        )],
    )
}

pub const SOURCE: &str = r#"@fret(1)

extern callsign: String

const click_cue: AssetRef<Cue> = "audio/click.wav"

action pulse() = "hud.pulse"

skin ButtonSkin {
    when .hover { bg: #334455 }
}

component PulseButton() wraps headless::Button {
    event activate()
    stack(
        skin: ButtonSkin,
        cue_asset: click_cue,
        cue_haptic: .light,
        key: "pulse",
        w: 120px,
        h: 34px,
        a11y_label: "Pulse",
    ) as export part trigger {
        on press => emit self::activate()
        text("Pulse", hit: .none)
    }
}

export component Hud() {
    col(key: "panel", w: 200px, h: 120px) {
        text("Relay", key: "title", w: 160px, h: 26px, hit: .opaque)
        text_input(key: "callsign", w: 140px, h: 34px, value <=> callsign)
        PulseButton() {
            on activate => emit pulse()
        }
    }
}"#;

pub fn metrics() -> ViewportMetrics {
    ViewportMetrics::new([360.0, 240.0])
}

pub fn center(document: &UiDocument, node: NodeId) -> [f32; 2] {
    let bounds = document.tree().bounds(node).unwrap();
    [
        bounds.x + bounds.width * 0.5,
        bounds.y + bounds.height * 0.5,
    ]
}

pub const CALLSIGN_FONT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../reference-game/assets/fonts/NotoSansSC-Callsign.otf"
));
