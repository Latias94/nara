use std::error::Error;

use nara::{
    asset::web::{wasm_bindgen, wasm_bindgen_futures},
    ecs::Added,
    prelude::*,
};

mod game {
    include!("first_game.rs");

    pub(super) fn configure(app: &mut App) -> Result<(), Box<dyn Error>> {
        // Keep the original example's startup and fixed-tick systems verbatim.
        let _ = main;
        app.add_systems(Startup, setup)?
            .add_systems(FixedUpdate, play.before(Physics2dSet::Step))?
            .add_systems(Update, report_player)?;
        Ok(())
    }

    fn report_player(player: Single<&Transform2d, nara::ecs::With<Player>>) {
        super::report_player_x(player.translation.x);
    }
}

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function report_player_x(x) { globalThis.__nara_e2e?.player(x); }
export function report_collision() { globalThis.__nara_e2e?.collision(); }
export function report_start() { globalThis.__nara_boot_trace?.push("nara_segmented_start"); }
"#)]
extern "C" {
    fn report_player_x(x: f32);
    fn report_collision();
    fn report_start();
}

fn observe_audio(shots: Query<(), Added<AudioPlayer>>) {
    for () in &shots {
        report_collision();
    }
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    report_start();
    async {
        let mut app = crate::boot::app(DefaultPlugins::new("Nara First Game")).await?;
        game::configure(&mut app)?;
        app.add_systems(Last, observe_audio)?;
        app.run()?;
        Ok::<(), Box<dyn Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}
