//! Night Relay, a 2D game built on Nara's public runtime APIs.

use nara::prelude::{Component, Schema};

pub const TITLE: &str = "Night Relay";
pub const WINDOW_SIZE: (u32, u32) = (1152, 768);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Component, Schema)]
#[schema(id = "night-relay.LootDropEntry", version = 1, alias = "Supply Drop")]
pub struct LootDropEntry {
    pub item_id: u32,
    pub weight: u32,
}

/// Select a supply by replayable ticket in table order. A zero weight disables a row.
pub fn sample_drop(entries: &[LootDropEntry], ticket: u64) -> Option<&LootDropEntry> {
    let total = entries.iter().try_fold(0_u64, |total, entry| {
        total.checked_add(u64::from(entry.weight))
    })?;
    let mut offset = ticket.checked_rem(total)?;
    for entry in entries {
        let weight = u64::from(entry.weight);
        if offset < weight {
            return Some(entry);
        }
        offset -= weight;
    }
    None
}

#[cfg(all(
    feature = "simulation",
    feature = "source",
    not(target_arch = "wasm32")
))]
fn development_root() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    use std::path::{Path, PathBuf};

    let is_project = |root: &Path| {
        nara_cook::project::read_project_paths(root)
            .is_ok_and(|paths| root.join(paths.assets).is_dir())
    };
    let root = match std::env::var_os("NARA_PROJECT_ROOT") {
        Some(root) => PathBuf::from(root),
        None => {
            let current = std::env::current_dir()?;
            let reference = current.join("reference-game");
            if !is_project(&current) && is_project(&reference) {
                reference
            } else {
                current
            }
        }
    };
    if !is_project(&root) {
        return Err(format!(
            "{} is not the Night Relay project directory. Run from the project directory or set NARA_PROJECT_ROOT",
            root.display()
        )
        .into());
    }
    Ok(root.canonicalize()?)
}

#[cfg(all(feature = "source", not(target_arch = "wasm32")))]
fn open_authored_assets(
    root: &std::path::Path,
) -> Result<nara::asset::RuntimeAssetSource, Box<dyn std::error::Error>> {
    let paths = nara_cook::project::read_project_paths(root)?;
    Ok(
        nara::asset::RuntimeAssetSource::from_project_dir_with_scan_options(
            root,
            &paths.assets,
            (&paths).into(),
        )?,
    )
}

#[derive(Clone, Copy, Debug, Component, Schema)]
#[schema(id = "night-relay.RunRules", version = 1, default, alias = "Run Rules")]
pub struct RunRules {
    #[schema(alias = "Time limit (seconds)", range = 1..=180)]
    pub time_limit_seconds: u32,
    #[schema(alias = "Flight speed", range = 40.0..=300.0)]
    pub move_speed: f32,
    #[schema(alias = "Shield charges", range = 1..=5)]
    pub shield_charges: u32,
}

#[cfg(all(feature = "simulation", any(feature = "source", feature = "desktop")))]
impl RunRules {
    fn checked(self) -> Result<Self, &'static str> {
        if !(1..=180).contains(&self.time_limit_seconds)
            || !(40.0..=300.0).contains(&self.move_speed)
            || !(1..=5).contains(&self.shield_charges)
        {
            return Err("round rules require 1–180 seconds, a speed of 40–300, and 1–5 shields");
        }
        Ok(self)
    }
}

impl Default for RunRules {
    fn default() -> Self {
        Self {
            time_limit_seconds: 38,
            move_speed: 184.0,
            shield_charges: 3,
        }
    }
}

#[cfg(all(feature = "simulation", any(feature = "source", feature = "desktop")))]
mod arena;
#[cfg(all(feature = "simulation", any(feature = "source", feature = "desktop")))]
mod audio;
#[cfg(all(feature = "simulation", any(feature = "source", feature = "desktop")))]
mod campaign;
#[cfg(feature = "desktop")]
pub mod desktop;
// Exercise the same settings codec and action map without the window or GPU shell.
#[cfg(all(
    test,
    feature = "simulation",
    feature = "source",
    not(feature = "desktop"),
    not(target_arch = "wasm32")
))]
mod desktop {
    mod settings;
}
#[cfg(all(
    feature = "simulation",
    feature = "source",
    not(target_arch = "wasm32")
))]
pub mod headless;
#[cfg(all(
    feature = "simulation",
    any(feature = "source", feature = "desktop"),
    not(target_arch = "wasm32")
))]
mod route;
#[cfg(any(
    feature = "schema",
    all(feature = "simulation", any(feature = "source", feature = "desktop"))
))]
mod scene_roles;
#[cfg(all(feature = "simulation", any(feature = "source", feature = "desktop")))]
mod simulation;

#[cfg(all(not(target_arch = "wasm32"), feature = "desktop"))]
pub mod replay_probe;

#[cfg(feature = "schema")]
pub use scene_roles::register_game_schema;
#[cfg(all(feature = "simulation", any(feature = "source", feature = "desktop")))]
pub use simulation::{Failure, GamePlugin, PilotInput, Round, RoundStatus};
