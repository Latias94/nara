use std::{
    error::Error,
    io::{self, Write},
};

use game_components::game_component_schemas;

fn main() -> Result<(), Box<dyn Error>> {
    let catalog = game_component_schemas()?;
    writeln!(io::stdout().lock(), "{}", catalog.to_json_string()?)?;
    Ok(())
}
