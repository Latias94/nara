use crate::*;
use std::collections::BTreeMap;

#[cfg(feature = "cooked")]
use crate::wire::validation;
#[cfg(not(feature = "cooked"))]
#[path = "../wire/validation.rs"]
mod validation;

pub const MAX_GAMEPLAY_SOURCE_BYTES: usize = GameplayLimits::MAX.max_source_bytes;

pub fn parse_ron(source: &str) -> Result<GameplayCatalogSpec, GameplayError> {
    let limit = MAX_GAMEPLAY_SOURCE_BYTES;
    if source.len() > limit {
        return Err(GameplayError::LimitExceeded {
            budget: "source bytes",
            limit,
            actual: source.len(),
        });
    }
    // RON charges enum, variant, sequence and element per nested query. Reserve
    // another 16 levels for the enclosing catalog, ability and combo.
    let spec = ron::Options::default()
        .with_recursion_limit(4 * GameplayLimits::MAX.max_tag_depth + 16)
        .from_str(source)
        .map_err(|error| GameplayError::Codec(error.to_string()))?;
    normalize(spec)
}

pub(crate) fn normalize(
    mut spec: GameplayCatalogSpec,
) -> Result<GameplayCatalogSpec, GameplayError> {
    validation::check_budget(&spec)?;
    let authored = std::mem::take(&mut spec.tags);
    spec.tags = validation::materialize(&authored)?;
    // Authored IDs are local symbols. Parent and subtree ranges are derived from paths.
    let mut ids = BTreeMap::new();
    for tag in &authored {
        if tag.id.0 == 0 {
            return Err(GameplayError::InvalidId {
                domain: "tag",
                id: "0".into(),
            });
        }
        let dense = spec.tag_id(&tag.path).ok_or(GameplayError::InvalidState)?;
        if ids.insert(tag.id, dense).is_some() {
            return Err(GameplayError::DuplicateId {
                domain: "tag",
                id: tag.id.0.to_string(),
            });
        }
    }
    let remap = |tag: &mut TagId| -> Result<(), GameplayError> {
        *tag = *ids
            .get(tag)
            .ok_or_else(|| GameplayError::UnknownReference {
                domain: "tag",
                id: tag.0.to_string(),
            })?;
        Ok(())
    };
    // A supplied parent is an assertion about the tree, never an alternate edge.
    for tag in &authored {
        if let Some(mut parent) = tag.parent {
            remap(&mut parent)?;
            if spec.tag(ids[&tag.id]).and_then(|dense| dense.parent) != Some(parent) {
                return Err(GameplayError::InvalidCatalog {
                    path: tag.path.clone(),
                    reason: "parent does not match tag path".into(),
                });
            }
        }
    }
    for effect in &mut spec.effects {
        for tag in &mut effect.grants {
            remap(tag)?;
        }
    }
    let queries = spec
        .effects
        .iter_mut()
        .filter_map(|e| e.requires.as_mut())
        .chain(spec.abilities.iter_mut().flat_map(|a| {
            a.requires
                .iter_mut()
                .chain(a.combos.iter_mut().filter_map(|t| t.requires.as_mut()))
        }))
        .chain(
            spec.interactables
                .iter_mut()
                .filter_map(|i| i.requires.as_mut()),
        );
    for root in queries {
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            match node {
                TagQuery::Has(t) | TagQuery::Exact(t) => remap(t)?,
                TagQuery::All(v) | TagQuery::Any(v) | TagQuery::None(v) => pending.extend(v),
            }
        }
    }
    spec.attributes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    spec.effects.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    spec.abilities.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    spec.interactables.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    validation::validate(&spec)?;
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::parse_ron;
    use crate::{
        FacingQ15, GameplayCatalogSpec, GameplayError, GameplayLimits, SpatialUnits, TagId,
        TagQuery, fixture::sample_catalog_spec,
    };

    #[test]
    fn ron_rejects_unknown_catalog_and_nested_fields() {
        let source = ron::to_string(&sample_catalog_spec()).unwrap();
        for field in ["rules_version:", "pulse_interval:"] {
            let bad = source.replacen(field, &format!("unexpected:0,{field}"), 1);
            assert!(matches!(parse_ron(&bad), Err(GameplayError::Codec(_))));
        }
    }

    #[test]
    fn ron_allows_full_query_depth_but_rejects_excessive_parser_recursion() {
        let mut spec = sample_catalog_spec();
        let mut query = TagQuery::Has(TagId(1));
        for _ in 1..GameplayLimits::MAX.max_tag_depth {
            query = TagQuery::All(vec![query]);
        }
        spec.abilities[0].requires = Some(query);
        let source = ron::to_string(&spec).unwrap();
        assert_eq!(parse_ron(&source).unwrap(), spec);
        let leaf = ron::to_string(&TagQuery::Has(TagId(1))).unwrap();
        let nested = format!("{}{leaf}{}", "All([".repeat(8), "])".repeat(8));
        let deep = source.replace(&leaf, &nested);
        assert!(matches!(parse_ron(&deep), Err(GameplayError::Codec(_))));
    }

    #[test]
    fn catalog_specs_round_trip_and_geometry_bounds_survive_deserialization() {
        let spec = sample_catalog_spec();
        let text = ron::to_string(&spec).unwrap();
        assert_eq!(ron::from_str::<GameplayCatalogSpec>(&text).unwrap(), spec);
        assert!(ron::from_str::<SpatialUnits>("1073741825").is_err());
        assert!(ron::from_str::<FacingQ15>("(-32768,0,0)").is_err());
    }
}
