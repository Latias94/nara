use nara_ecs::Component;
use nara_reflect::Schema;

#[derive(Component, Schema)]
#[schema(id = "game.EmptyAttributeKey", version = 1, attr("" = true))]
struct EmptyAttributeKey;

#[derive(Component, Schema)]
#[schema(id = "game.InvalidAttributeKey", version = 1)]
struct InvalidAttributeKey {
    #[schema(attr("editor.widget name" = "curve"))]
    value: bool,
}

fn main() {}
