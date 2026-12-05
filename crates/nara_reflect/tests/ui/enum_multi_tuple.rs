use nara_reflect::SchemaValue;

#[derive(SchemaValue)]
enum MultiTupleVariant {
    #[schema(discriminant = 1)]
    Pair(u32, u32),
}

fn main() {}
