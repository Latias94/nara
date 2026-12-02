use nara::prelude::{Component, Schema};

#[derive(Component, Default, Schema)]
#[schema(id = "game.Turntable", version = 1, default, alias = "Turntable")]
pub struct Turntable {
    #[schema(alias = "Radians per second")]
    pub radians_per_second: f32,
}
