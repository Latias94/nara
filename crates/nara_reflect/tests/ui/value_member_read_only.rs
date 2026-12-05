use nara_reflect::SchemaValue;

#[derive(SchemaValue)]
struct Stats {
    #[schema(read_only)]
    health: u32,
}

fn main() {}
