use nara_reflect::SchemaValue;

#[derive(SchemaValue)]
#[schema(bitmask(bits = 16))]
struct Flags(u8);

fn main() {}
