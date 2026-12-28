use crate::*;

pub fn compile_ron(source: &str) -> Result<Vec<u8>, GameplayError> {
    wire::encode_validated(&authoring::parse_ron(source)?)
}

pub fn compile_catalog(spec: &GameplayCatalogSpec) -> Result<GameplayCatalogAsset, GameplayError> {
    wire::validation::check_budget(spec)?;
    let spec = authoring::normalize(spec.clone())?;
    let bytes = wire::encode_validated(&spec)?;
    Ok(GameplayCatalogAsset {
        spec,
        digest: wire::catalog_digest(&bytes),
    })
}
