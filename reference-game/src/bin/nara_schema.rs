#[cfg(not(target_arch = "wasm32"))]
use std::{
    error::Error,
    io::{self, Write},
};

#[cfg(not(target_arch = "wasm32"))]
use nara::{
    prelude::{App, MinimalPlugins},
    reflect::schema_json,
};
#[cfg(not(target_arch = "wasm32"))]
use nara_reference_game::register_game_schema;

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)?;
    register_game_schema(&mut app)?;
    writeln!(io::stdout().lock(), "{}", schema_json(&app)?)?;
    Ok(())
}
