use nara_reflect::SchemaValue;

#[derive(SchemaValue)]
#[schema(bitmask(bits = 0))]
struct ZeroBitmask(u8);

#[derive(SchemaValue)]
#[schema(bitmask(bits = 65))]
struct WideBitmask(u64);

fn main() {}
