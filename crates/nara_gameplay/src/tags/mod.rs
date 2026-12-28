use crate::*;

pub fn materialize_tags(_paths: &[String]) -> Result<Vec<GameplayTagSpec>, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn matches_query(
    _tags: &GameplayTagContainer,
    _query: &TagQuery,
) -> Result<bool, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn grant(
    _catalog: &GameplayCatalogAsset,
    _tags: &mut GameplayTagContainer,
    _tag: TagId,
    _source: TagSource,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn revoke(
    _catalog: &GameplayCatalogAsset,
    _tags: &mut GameplayTagContainer,
    _tag: TagId,
    _source: TagSource,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}
