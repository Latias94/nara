use nara_ecs::Component;
use nara_reflect::Schema;

#[derive(Component, Schema)]
#[schema(id = "game.DuplicateComponentAttribute", version = 1)]
#[schema(attr("script.export" = true, "script.export" = false))]
struct DuplicateComponentAttribute;

#[derive(Component, Schema)]
#[schema(id = "game.DuplicateFieldAttribute", version = 1)]
struct DuplicateFieldAttribute {
    #[schema(attr("editor.widget" = "curve"))]
    #[schema(attr("editor.widget" = "slider"))]
    value: bool,
}

fn main() {}
