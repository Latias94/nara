use nara_reflect::SchemaValue;

#[derive(SchemaValue)]
enum OverflowDiscriminant {
    #[schema(discriminant = 65536)]
    TooLarge,
}

fn main() {}
