use crate::*;

pub fn parse_ron(source: &str) -> Result<GameplayCatalogSpec, GameplayError> {
    let limit = GameplayLimits::MAX.max_source_bytes;
    if source.len() > limit {
        return Err(GameplayError::LimitExceeded {
            budget: "source bytes",
            limit,
            actual: source.len(),
        });
    }
    // Initialize the desktop RON reader without admitting an unvalidated catalog.
    ron::de::Deserializer::from_str(source)
        .map_err(|error| GameplayError::Codec(error.to_string()))?;
    Err(GameplayError::InvalidState)
}

#[cfg(test)]
mod tests {
    use crate::{FacingQ15, GameplayCatalogSpec, SpatialUnits, fixture::sample_catalog_spec};
    #[test]
    fn catalog_specs_round_trip_and_geometry_bounds_survive_deserialization() {
        let spec = sample_catalog_spec();
        let text = ron::to_string(&spec).unwrap();
        assert_eq!(ron::from_str::<GameplayCatalogSpec>(&text).unwrap(), spec);
        assert!(ron::from_str::<SpatialUnits>("1073741825").is_err());
        assert!(ron::from_str::<FacingQ15>("(-32768,0,0)").is_err());
    }
}
