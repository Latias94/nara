#[cfg(feature = "serde")]
mod catalog_format;
mod contracts;
mod creation_templates;
mod derive_asset_demand;
mod derive_nested;
mod derive_positive;
mod derive_ranges;
mod derive_ui;
mod dynamic_map;
mod math_schema;
mod numeric_domains;
mod numeric_intervals;
#[cfg(feature = "runtime")]
mod runtime_access;
#[cfg(any(feature = "serde", feature = "postcard"))]
mod runtime_wire;
mod schema;
mod schema_diff;
#[cfg(feature = "runtime")]
mod schema_registration;
mod shape_builders;
mod value_contract;
