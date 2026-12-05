use nara_reflect::SchemaValue;

#[derive(SchemaValue)]
enum DuplicateDiscriminant {
    #[schema(discriminant = 4)]
    First,
    #[schema(discriminant = 4)]
    Second,
}

fn main() {}
