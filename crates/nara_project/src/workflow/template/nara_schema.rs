use std::{
    error::Error,
    io::{self, Write},
};

use game_components::register_game_components;
use nara::{MinimalPlugins, prelude::App, reflect::schema_json};

fn main() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)?;
    register_game_components(&mut app)?;
    writeln!(io::stdout().lock(), "{}", schema_json(&app)?)?;
    Ok(())
}
