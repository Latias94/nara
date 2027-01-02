fn key(value: u128) -> AssetProductRef {
    let text = format!("{value:032x}");
    AssetProductRef::primary(text.parse().unwrap())
}
