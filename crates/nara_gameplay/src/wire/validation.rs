//! Shared by the desktop authoring-only build and the portable NGLY codec.
use crate::*;
use std::collections::{BTreeMap, BTreeSet};

const MAX: GameplayLimits = GameplayLimits::MAX;
type Result<T> = std::result::Result<T, GameplayError>;

fn invalid(path: &str, reason: &str) -> GameplayError {
    GameplayError::InvalidCatalog {
        path: path.into(),
        reason: reason.into(),
    }
}
fn limit(budget: &'static str, actual: usize, limit: usize) -> Result<()> {
    if actual > limit {
        return Err(GameplayError::LimitExceeded {
            budget,
            limit,
            actual,
        });
    }
    Ok(())
}
fn id(domain: &'static str, value: &str) -> Result<()> {
    limit("identifier bytes", value.len(), MAX.max_id_bytes)?;
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(GameplayError::InvalidId {
            domain,
            id: value.into(),
        });
    }
    Ok(())
}
fn ordered<'a>(domain: &'static str, ids: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut prev = None;
    for value in ids {
        id(domain, value)?;
        if prev == Some(value) {
            return Err(GameplayError::DuplicateId {
                domain,
                id: value.into(),
            });
        }
        if prev.is_some_and(|last| last > value) {
            return Err(invalid(domain, "noncanonical order"));
        }
        prev = Some(value);
    }
    Ok(())
}
fn reference<T>(domain: &'static str, name: &str, found: Option<T>) -> Result<T> {
    found.ok_or_else(|| GameplayError::UnknownReference {
        domain,
        id: name.into(),
    })
}

// Charge every list element, including nested operations and every query node.
// Run before cloning authored trees or traversing references.
pub(crate) fn check_budget(c: &GameplayCatalogSpec) -> Result<()> {
    let mut used = 0usize;
    let mut add = |n| {
        used = used.saturating_add(n);
        limit("catalog records", used, MAX.max_records)
    };
    for n in [
        c.tags.len(),
        c.attributes.len(),
        c.effects.len(),
        c.abilities.len(),
        c.interactables.len(),
    ] {
        add(n)?;
    }
    for e in &c.effects {
        for n in [
            e.grants.len(),
            e.modifiers.len(),
            e.on_apply.len(),
            e.periodic.len(),
            e.on_expire.len(),
        ] {
            add(n)?;
        }
    }
    for a in &c.abilities {
        for n in [
            a.costs.len(),
            a.windows.len(),
            a.events.len(),
            a.combos.len(),
        ] {
            add(n)?;
        }
        for w in &a.windows {
            match &w.kind {
                WindowKind::Hitbox(h) => add(h.damage.effects.len())?,
                WindowKind::Cancel { abilities } => add(abilities.len())?,
                _ => {}
            }
        }
    }
    for i in &c.interactables {
        add(i.effects.len())?;
    }
    let queries = c
        .effects
        .iter()
        .filter_map(|e| e.requires.as_ref())
        .chain(c.abilities.iter().filter_map(|a| a.requires.as_ref()))
        .chain(
            c.abilities
                .iter()
                .flat_map(|a| &a.combos)
                .filter_map(|t| t.requires.as_ref()),
        )
        .chain(c.interactables.iter().filter_map(|i| i.requires.as_ref()));
    for root in queries {
        let mut pending = vec![(root, 1)];
        let mut count = 1usize;
        while let Some((node, depth)) = pending.pop() {
            limit("query depth", depth, MAX.max_tag_depth)?;
            if let TagQuery::Any(v) | TagQuery::All(v) | TagQuery::None(v) = node {
                count = count.saturating_add(v.len());
                limit("query nodes", count, MAX.max_query_nodes)?;
                pending.extend(v.iter().map(|child| (child, depth + 1)));
            }
        }
        add(count)?;
    }
    Ok(())
}

pub(crate) fn materialize(tags: &[GameplayTagSpec]) -> Result<Vec<GameplayTagSpec>> {
    limit("tags", tags.len(), MAX.max_tags)?;
    let mut paths = BTreeSet::new();
    let mut declared = BTreeSet::new();
    for tag in tags {
        let path = tag.path.as_str();
        id("tag", path)?;
        limit("tag depth", path.split('.').count(), MAX.max_tag_depth)?;
        if path.split('.').any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        }) {
            return Err(invalid(path, "invalid tag path"));
        }
        if !declared.insert(path) {
            return Err(GameplayError::DuplicateId {
                domain: "tag path",
                id: path.into(),
            });
        }
        for (end, _) in path.match_indices('.') {
            paths.insert(&path[..end]);
        }
        paths.insert(path);
        limit("tags", paths.len(), MAX.max_tags)?;
    }
    // '.' sorts before every legal segment byte. Ancestors are contiguous in this order.
    let mut result: Vec<GameplayTagSpec> = Vec::with_capacity(paths.len());
    let mut ancestors: Vec<usize> = Vec::new();
    for path in paths {
        let depth = path.matches('.').count();
        ancestors.truncate(depth);
        let index = result.len();
        let id = TagId(u16::try_from(index + 1).map_err(|_| GameplayError::Overflow)?);
        let end = u32::from(id.0) + 1;
        for &i in &ancestors {
            result[i].subtree_end_exclusive = end;
        }
        result.push(GameplayTagSpec {
            id,
            path: path.into(),
            parent: ancestors.last().map(|&i| result[i].id),
            subtree_end_exclusive: end,
        });
        ancestors.push(index);
    }
    Ok(result)
}

fn query(c: &GameplayCatalogSpec, root: &Option<TagQuery>) -> Result<()> {
    let mut pending: Vec<_> = root.iter().collect();
    while let Some(node) = pending.pop() {
        match node {
            TagQuery::Has(t) | TagQuery::Exact(t) => {
                reference("tag", &t.0.to_string(), c.tag(*t))?;
            }
            TagQuery::All(v) | TagQuery::Any(v) | TagQuery::None(v) => pending.extend(v),
        }
    }
    Ok(())
}
fn shape(s: HitShape) -> Result<()> {
    match s {
        HitShape::TwoD(v) => v.validate(),
        HitShape::ThreeD(v) => v.validate(),
    }
}
fn attribute(c: &GameplayCatalogSpec, key: &AttributeId) -> Result<()> {
    reference("attribute", key.as_str(), c.attribute(key)).map(|_| ())
}
fn effects(c: &GameplayCatalogSpec, keys: &[EffectId]) -> Result<()> {
    for key in keys {
        reference("effect", key.as_str(), c.effect(key))?;
    }
    Ok(())
}

// Kahn's algorithm avoids recursion even for a chain spanning the entire catalog.
fn acyclic<T: Ord>(domain: &str, edges: BTreeMap<&T, Vec<&T>>) -> Result<()> {
    let mut incoming: BTreeMap<_, usize> = edges.keys().map(|&k| (k, 0)).collect();
    for target in edges.values().flatten() {
        *incoming
            .get_mut(target)
            .ok_or_else(|| invalid(domain, "missing target"))? += 1;
    }
    let mut ready: Vec<_> = incoming
        .iter()
        .filter_map(|(&k, &n)| (n == 0).then_some(k))
        .collect();
    let mut visited = 0;
    while let Some(k) = ready.pop() {
        visited += 1;
        for &next in &edges[k] {
            let n = incoming
                .get_mut(next)
                .ok_or_else(|| invalid(domain, "missing target"))?;
            *n -= 1;
            if *n == 0 {
                ready.push(next);
            }
        }
    }
    if visited != edges.len() {
        return Err(invalid(domain, "cyclic dependency"));
    }
    Ok(())
}

pub(crate) fn validate(c: &GameplayCatalogSpec) -> Result<()> {
    check_budget(c)?;
    id("catalog", c.catalog_id.as_str())?;
    if materialize(&c.tags)? != c.tags {
        return Err(invalid("tags", "noncanonical tag tree"));
    }
    ordered("attribute", c.attributes.iter().map(|a| a.id.as_str()))?;
    ordered("effect", c.effects.iter().map(|e| e.id.as_str()))?;
    ordered("ability", c.abilities.iter().map(|a| a.id.as_str()))?;
    ordered(
        "interactable",
        c.interactables.iter().map(|i| i.id.as_str()),
    )?;
    for a in &c.attributes {
        if !(a.min..=a.max).contains(&a.default_base) {
            return Err(GameplayError::InvalidRange);
        }
    }
    let mut expiry = BTreeMap::new();
    for e in &c.effects {
        if e.duration == EffectDuration::Instant
            && (e.period.is_some()
                || e.stacking.is_some()
                || !e.grants.is_empty()
                || !e.modifiers.is_empty()
                || !e.periodic.is_empty())
        {
            return Err(invalid(
                e.id.as_str(),
                "instant effects cannot stack, grant tags, modify or tick",
            ));
        }
        if !e.periodic.is_empty() && e.period.is_none() {
            return Err(invalid(e.id.as_str(), "missing period"));
        }
        query(c, &e.requires)?;
        for &t in &e.grants {
            reference("tag", &t.0.to_string(), c.tag(t))?;
        }
        for m in &e.modifiers {
            attribute(c, &m.attribute_id)?;
        }
        for d in e.on_apply.iter().chain(&e.periodic) {
            attribute(c, &d.attribute_id)?;
        }
        effects(c, &e.on_expire)?;
        expiry.insert(&e.id, e.on_expire.iter().collect());
    }
    acyclic("effect expiration", expiry)?;
    let mut immediate = BTreeMap::new();
    for a in &c.abilities {
        validate_ability(c, a)?;
        // A cycle is safe if at least one transition must advance the action cursor.
        immediate.insert(
            &a.id,
            a.combos
                .iter()
                .filter(|t| t.start.0 == 0)
                .map(|t| &t.target)
                .collect(),
        );
    }
    acyclic("zero-tick combo", immediate)?;
    for i in &c.interactables {
        shape(i.volume)?;
        id("action", i.action_id.as_str())?;
        id("prompt", i.prompt_key.as_str())?;
        query(c, &i.requires)?;
        effects(c, &i.effects)?;
    }
    Ok(())
}

fn validate_ability(c: &GameplayCatalogSpec, a: &AbilitySpec) -> Result<()> {
    id("action", a.action_id.as_str())?;
    if a.duration.0 == 0 {
        return Err(GameplayError::InvalidRange);
    }
    query(c, &a.requires)?;
    for d in &a.costs {
        if d.amount < GameplayValue::ZERO {
            return Err(GameplayError::InvalidRange);
        }
        attribute(c, &d.attribute_id)?;
    }
    let mut windows = BTreeSet::new();
    let mut ordinals = BTreeSet::new();
    for w in &a.windows {
        id("window", w.id.as_str())?;
        if !windows.insert(&w.id) {
            return Err(GameplayError::DuplicateId {
                domain: "window",
                id: w.id.0.clone(),
            });
        }
        if w.start >= w.end || w.end > a.duration || !ordinals.insert(w.ordinal) {
            return Err(invalid(
                a.id.as_str(),
                "invalid window range or duplicate ordinal",
            ));
        }
        match &w.kind {
            WindowKind::Hitbox(h) => {
                if h.damage.amount < GameplayValue::ZERO {
                    return Err(GameplayError::InvalidRange);
                }
                shape(h.shape)?;
                attribute(c, &h.damage.attribute_id)?;
                effects(c, &h.damage.effects)?;
            }
            WindowKind::Hurtbox(h) => shape(h.shape)?,
            WindowKind::Cancel { abilities } => {
                for key in abilities {
                    reference("ability", key.as_str(), c.ability(key))?;
                }
            }
            WindowKind::Invuln | WindowKind::SuperArmor => {}
        }
    }
    for event in &a.events {
        if event.tick >= a.duration || !ordinals.insert(event.ordinal) {
            return Err(invalid(
                a.id.as_str(),
                "invalid event tick or duplicate ordinal",
            ));
        }
        match &event.kind {
            PointEventKind::ApplyEffect(key) => {
                reference("effect", key.as_str(), c.effect(key))?;
            }
            PointEventKind::Present(key) => id("cue", key.as_str())?,
            PointEventKind::Settle(key) => id("settled effect", key.as_str())?,
        }
    }
    for t in &a.combos {
        if t.start >= t.end || t.end > a.duration {
            return Err(GameplayError::InvalidRange);
        }
        id("action", t.action_id.as_str())?;
        reference("ability", t.target.as_str(), c.ability(&t.target))?;
        query(c, &t.requires)?;
    }
    Ok(())
}
