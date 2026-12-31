use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_reflect::{ComponentFieldPath, ComponentTypeId, ComponentValue};

use super::MigrationError;

/// One step in a version chain. Both callbacks receive the same step coordinates.
#[derive(Debug, Clone, Copy)]
pub struct MigrationContext<'a> {
    pub type_id: &'a ComponentTypeId,
    pub from_version: u32,
    pub to_version: u32,
}

pub type ComponentMigrationFn = Arc<
    dyn Fn(&MigrationContext<'_>, &ComponentValue) -> Result<ComponentValue, MigrationError>
        + Send
        + Sync,
>;

/// The owning step supplies the component ID and version pair.
#[derive(Clone)]
pub struct FieldPathRemap {
    pub old_path: ComponentFieldPath,
    pub new_path: ComponentFieldPath,
    pub transform: Option<ComponentMigrationFn>,
}

#[derive(Clone)]
pub struct ComponentMigration {
    pub from_version: u32,
    pub to_version: u32,
    pub(super) migrate: ComponentMigrationFn,
    remaps: Vec<FieldPathRemap>,
}

impl ComponentMigration {
    pub fn with_field_remap(
        &mut self,
        old_path: ComponentFieldPath,
        new_path: ComponentFieldPath,
    ) -> &mut Self {
        self.remaps.push(FieldPathRemap {
            old_path,
            new_path,
            transform: None,
        });
        self
    }

    /// Transform the exact override value. Descendant overrides require their own
    /// transform if an ancestor replacement changes the structure of the payload.
    pub fn with_field_transform(
        &mut self,
        old_path: ComponentFieldPath,
        new_path: ComponentFieldPath,
        transform: impl Fn(
            &MigrationContext<'_>,
            &ComponentValue,
        ) -> Result<ComponentValue, MigrationError>
        + Send
        + Sync
        + 'static,
    ) -> &mut Self {
        self.remaps.push(FieldPathRemap {
            old_path,
            new_path,
            transform: Some(Arc::new(transform)),
        });
        self
    }

    pub(super) fn context<'a>(&self, type_id: &'a ComponentTypeId) -> MigrationContext<'a> {
        MigrationContext {
            type_id,
            from_version: self.from_version,
            to_version: self.to_version,
        }
    }

    pub(super) fn remap_sparse(
        &self,
        id: &ComponentTypeId,
        path: &mut ComponentFieldPath,
    ) -> Result<(), MigrationError> {
        if self.remaps.iter().any(|rule| {
            (rule.transform.is_some() && path.segments().starts_with(rule.old_path.segments()))
                || (rule.old_path != *path && rule.old_path.segments().starts_with(path.segments()))
        }) {
            return Err(MigrationError::UnmappedField {
                type_id: id.clone(),
                path: path.clone(),
            });
        }
        self.remap(id, path, None)
    }

    pub(super) fn remap(
        &self,
        id: &ComponentTypeId,
        path: &mut ComponentFieldPath,
        value: Option<&mut ComponentValue>,
    ) -> Result<(), MigrationError> {
        let matches = || {
            self.remaps
                .iter()
                .filter(|rule| path.segments().starts_with(rule.old_path.segments()))
        };
        let Some(rule) = matches().max_by_key(|rule| rule.old_path.segments().len()) else {
            return Ok(());
        };
        if matches()
            .filter(|other| other.old_path == rule.old_path)
            .count()
            > 1
        {
            return Err(MigrationError::AmbiguousField(path.clone()));
        }
        let tail = &path.segments()[rule.old_path.segments().len()..];
        if let (Some(transform), Some(value)) = (&rule.transform, value) {
            if !tail.is_empty() {
                return Err(MigrationError::UnmappedField {
                    type_id: id.clone(),
                    path: path.clone(),
                });
            }
            *value = transform(&self.context(id), value)?;
        }
        *path = ComponentFieldPath::new(rule.new_path.segments().iter().chain(tail).cloned());
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct MigrationRegistry {
    steps: BTreeMap<ComponentTypeId, BTreeMap<u32, Vec<ComponentMigration>>>,
}

impl MigrationRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a directed edge. Duplicate edges are ambiguous, even for one hop.
    pub fn register(
        &mut self,
        type_id: ComponentTypeId,
        from_version: u32,
        to_version: u32,
        migrate: impl Fn(
            &MigrationContext<'_>,
            &ComponentValue,
        ) -> Result<ComponentValue, MigrationError>
        + Send
        + Sync
        + 'static,
    ) -> &mut ComponentMigration {
        let edges = self
            .steps
            .entry(type_id)
            .or_default()
            .entry(from_version)
            .or_default();
        edges.push(ComponentMigration {
            from_version,
            to_version,
            migrate: Arc::new(migrate),
            remaps: Vec::new(),
        });
        edges.last_mut().expect("just inserted a migration")
    }

    /// Count paths in topological order, saturating at two. A reachable cycle
    /// invalidates the graph even if a shorter route reaches the destination.
    pub fn resolve(
        &self,
        type_id: &ComponentTypeId,
        from: u32,
        to: u32,
    ) -> Result<Vec<&ComponentMigration>, MigrationError> {
        if from == to {
            return Ok(Vec::new());
        }
        let missing = || MigrationError::MissingMigration {
            type_id: type_id.clone(),
            from,
            to,
        };
        let graph = self.steps.get(type_id).ok_or_else(missing)?;
        let mut pending = vec![from];
        let mut visited = BTreeSet::new();
        let mut incoming = BTreeMap::<u32, usize>::new();
        while let Some(version) = pending.pop() {
            if visited.insert(version) {
                for edge in graph.get(&version).into_iter().flatten() {
                    *incoming.entry(edge.to_version).or_default() += 1;
                    pending.push(edge.to_version);
                }
            }
        }

        let mut counts = BTreeMap::from([(from, 1_u8)]);
        let mut previous = BTreeMap::new();
        if !incoming.contains_key(&from) {
            pending.push(from);
        }
        while let Some(version) = pending.pop() {
            visited.remove(&version);
            let count = counts[&version];
            for edge in graph.get(&version).into_iter().flatten() {
                let next = edge.to_version;
                let paths = counts.entry(next).or_default();
                *paths = (*paths + count).min(2);
                previous.insert(next, edge);
                let remaining = incoming.get_mut(&next).expect("reachable edge");
                *remaining -= 1;
                if *remaining == 0 {
                    pending.push(next);
                }
            }
        }
        if !visited.is_empty() {
            return Err(MigrationError::CycleDetected {
                type_id: type_id.clone(),
            });
        }
        match counts.get(&to) {
            None => return Err(missing()),
            Some(1) => {}
            Some(_) => {
                return Err(MigrationError::AmbiguousPath {
                    type_id: type_id.clone(),
                    from,
                    to,
                });
            }
        }
        let mut chain = Vec::new();
        let mut version = to;
        while version != from {
            let edge = previous[&version];
            chain.push(edge);
            version = edge.from_version;
        }
        chain.reverse();
        Ok(chain)
    }
}
