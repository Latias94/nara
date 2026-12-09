use std::error::Error;

use nara::{
    asset::web::{wasm_bindgen, wasm_bindgen_futures},
    ecs::Added,
    prelude::*,
};

mod game {
    include!("first_game.rs");

    pub(super) fn add_observers(app: &mut App) -> Result<(), Box<dyn Error>> {
        let _ = main;
        app.add_systems(Update, report_player)?
            .add_systems(Last, super::observe_audio)?;
        Ok(())
    }

    fn report_player(player: Single<&Transform2d, nara::ecs::With<Player>>) {
        super::report_player_x(player.translation.x);
    }
}

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function report_player_x(x) { globalThis.__nara_e2e?.player(x); }
export function report_collision() { globalThis.__nara_e2e?.collision(); }
export function report_start(phase) { globalThis.__nara_boot_trace?.push(`nara_segmented_start:${phase}`); }
"#)]
extern "C" {
    fn report_player_x(x: f32);
    fn report_collision();
    fn report_start(phase: &str);
}

fn observe_audio(shots: Query<(), Added<AudioPlayer>>) {
    for () in &shots {
        report_collision();
    }
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    report_start("enter");
    async {
        let mut app = crate::boot::app(DefaultPlugins::new("Nara First Game")).await?;
        game::configure(&mut app)?;
        game::add_observers(&mut app)?;
        app.run()?;
        report_start("done");
        Ok::<(), Box<dyn Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}
