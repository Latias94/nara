//! One-based tag preorder with source counts and a dense ancestor index.
use crate::*;
use std::collections::BTreeSet;

pub fn materialize_tags(paths: &[String]) -> Result<Vec<GameplayTagSpec>, GameplayError> {
    let limits = GameplayLimits::MAX;
    // '.' sorts before every allowed segment byte, so lexical order is preorder.
    let mut expanded = BTreeSet::new();
    for path in paths {
        sim::limit("tag bytes", limits.max_id_bytes, path.len())?;
        sim::limit("tag depth", limits.max_tag_depth, path.split('.').count())?;
        if path.split('.').any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        }) {
            return Err(GameplayError::InvalidId {
                domain: "tag",
                id: path.clone(),
            });
        }
        let mut prefix = path.as_str();
        while expanded.insert(prefix) {
            sim::limit("tags", limits.max_tags, expanded.len())?;
            let Some((parent, _)) = prefix.rsplit_once('.') else {
                break;
            };
            prefix = parent;
        }
    }
    let mut tags: Vec<GameplayTagSpec> = Vec::with_capacity(expanded.len());
    let mut ancestors: Vec<usize> = Vec::new();
    let end = expanded.len() as u32 + 1;
    for path in expanded {
        let id = TagId((tags.len() + 1) as u16);
        while let Some(&i) = ancestors.last() {
            if path
                .strip_prefix(&tags[i].path)
                .is_some_and(|rest| rest.starts_with('.'))
            {
                break;
            }
            tags[i].subtree_end_exclusive = u32::from(id.0);
            ancestors.pop();
        }
        let parent = ancestors.last().map(|&i| tags[i].id);
        ancestors.push(tags.len());
        tags.push(GameplayTagSpec {
            id,
            path: path.into(),
            parent,
            subtree_end_exclusive: end,
        });
    }
    Ok(tags)
}

fn unknown(tag: TagId) -> GameplayError {
    GameplayError::UnknownReference {
        domain: "tag",
        id: tag.0.to_string(),
    }
}

pub fn matches_query(tags: &GameplayTagContainer, query: &TagQuery) -> Result<bool, GameplayError> {
    fn visit(
        tags: &GameplayTagContainer,
        query: &TagQuery,
        depth: usize,
        nodes: &mut usize,
    ) -> Result<bool, GameplayError> {
        *nodes += 1;
        sim::limit("query nodes", GameplayLimits::MAX.max_query_nodes, *nodes)?;
        sim::limit("query depth", GameplayLimits::MAX.max_tag_depth, depth)?;
        match query {
            TagQuery::Has(id) | TagQuery::Exact(id) => {
                let count = tags
                    .inherited_counts
                    .get(usize::from(id.0))
                    .filter(|_| id.0 != 0)
                    .ok_or_else(|| unknown(*id))?;
                Ok(if matches!(query, TagQuery::Has(_)) {
                    *count > 0
                } else {
                    // External is the final TagSource variant in the frozen order.
                    tags.grants
                        .range(..=(*id, TagSource::External(u64::MAX)))
                        .next_back()
                        .is_some_and(|((tag, _), n)| tag == id && *n > 0)
                })
            }
            TagQuery::All(children) | TagQuery::Any(children) | TagQuery::None(children) => {
                // Even a dead branch must satisfy the bounds.
                let mut all = true;
                let mut any = false;
                for child in children {
                    let result = visit(tags, child, depth + 1, nodes)?;
                    all &= result;
                    any |= result;
                }
                Ok(match query {
                    TagQuery::All(_) => all,
                    TagQuery::Any(_) => any,
                    _ => !any,
                })
            }
        }
    }
    visit(tags, query, 1, &mut 0)
}

pub(crate) fn satisfies(
    tags: &GameplayTagContainer,
    query: &Option<TagQuery>,
) -> Result<bool, GameplayError> {
    query.as_ref().map_or(Ok(true), |q| matches_query(tags, q))
}

pub fn grant(
    catalog: &GameplayCatalogAsset,
    tags: &mut GameplayTagContainer,
    tag: TagId,
    source: TagSource,
) -> Result<(), GameplayError> {
    change(catalog, tags, tag, source, true)
}

pub fn revoke(
    catalog: &GameplayCatalogAsset,
    tags: &mut GameplayTagContainer,
    tag: TagId,
    source: TagSource,
) -> Result<(), GameplayError> {
    change(catalog, tags, tag, source, false)
}

fn change(
    catalog: &GameplayCatalogAsset,
    tags: &mut GameplayTagContainer,
    tag: TagId,
    source: TagSource,
    add: bool,
) -> Result<(), GameplayError> {
    let adjust = |n: u32| {
        if add {
            n.checked_add(1).ok_or(GameplayError::Overflow)
        } else {
            n.checked_sub(1).ok_or(GameplayError::InvalidState)
        }
    };
    let key = (tag, source);
    let mut cursor = Some(tag);
    let mut changes = Vec::new();
    while let Some(id) = cursor {
        let record = catalog.tag(id).ok_or_else(|| unknown(id))?;
        let i = usize::from(id.0);
        let count = tags
            .inherited_counts
            .get(i)
            .ok_or(GameplayError::InvalidState)?;
        changes.push((i, adjust(*count)?));
        cursor = record.parent;
    }
    let count = adjust(tags.grants.get(&key).copied().unwrap_or_default())?;
    if count == 0 {
        tags.grants.remove(&key);
    } else {
        tags.grants.insert(key, count);
    }
    for (i, n) in changes {
        tags.inherited_counts[i] = n;
    }
    Ok(())
}
