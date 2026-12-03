#![allow(overflowing_literals)]

use nara_ecs::Component;
use nara_reflect::Schema;

#[derive(Component, Schema)]
#[schema(id = "game.BadInteger", version = 1, attr("value" = 256u8))]
struct BadInteger;

#[derive(Component, Schema)]
#[schema(id = "game.BadSignedInteger", version = 1, attr("value" = -129i8))]
struct BadSignedInteger;

#[derive(Component, Schema)]
#[schema(id = "game.BadFloat", version = 1)]
struct BadFloat {
    #[schema(attr("value" = 1e400f64))]
    field: bool,
}

#[derive(Component, Schema)]
#[schema(id = "game.BadNarrowFloat", version = 1, attr("value" = 1e40f32))]
struct BadNarrowFloat;

fn main() {}
