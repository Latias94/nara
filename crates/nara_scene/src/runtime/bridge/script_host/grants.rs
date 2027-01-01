use super::*;
use crate::spatial::Transform;
use nara_reflect::{RuntimeComponentPermissions, Schema};
use transforms::PackedTransform;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptGrantRequirements {
    pub components: BTreeMap<ComponentTypeId, RuntimeComponentPermissions>,
    pub actions: BTreeSet<RuntimeActionId>,
}

fn covers(granted: &FieldScope, requested: &FieldScope) -> bool {
    match (granted, requested) {
        (_, FieldScope::None) | (FieldScope::All, _) => true,
        (FieldScope::AllowList(have), FieldScope::AllowList(need)) => need.is_subset(have),
        _ => false,
    }
}

fn permits(scope: &FieldScope, field: &ComponentFieldPath) -> bool {
    match scope {
        FieldScope::All => true,
        FieldScope::AllowList(paths) => paths.contains(field),
        FieldScope::None => false,
    }
}

impl ScriptGrantRequirements {
    pub(super) fn verify(&self, world: &World) -> Result<(), ScriptHostError> {
        let components = world
            .get_resource::<RuntimeCapabilities>()
            .filter(|_| !self.components.is_empty())
            .map(RuntimeCapabilities::describe_components)
            .unwrap_or_default();
        for (id, need) in &self.components {
            if !components.iter().any(|cap| {
                let have = &cap.permissions;
                cap.component == *id
                    && covers(&have.read, &need.read)
                    && covers(&have.write, &need.write)
                    && (!need.insert || have.insert)
                    && (!need.remove || have.remove)
            }) {
                return Err(ScriptHostError::UnauthorizedCapability(id.to_string()));
            }
        }
        let actions = world
            .get_resource::<RuntimeActionRegistry>()
            .filter(|_| !self.actions.is_empty())
            .map(RuntimeActionRegistry::describe_actions)
            .unwrap_or_default();
        if let Some(id) = self
            .actions
            .iter()
            .find(|id| !actions.iter().any(|a| &a.id == *id))
        {
            return Err(ScriptHostError::UnauthorizedCapability(id.to_string()));
        }
        Ok(())
    }

    fn packed(&self, layout: PackedTransform, write: bool) -> bool {
        self.components
            .get(&ComponentTypeId::new(Transform::COMPONENT_ID))
            .is_some_and(|grant| {
                let scope = if write { &grant.write } else { &grant.read };
                layout.fields().iter().all(|field| permits(scope, field))
            })
    }

    pub(super) fn allows(&self, op: &RuntimeOp) -> bool {
        let readable = |component: &ComponentTypeId| {
            self.components
                .get(component)
                .is_some_and(|p| match &p.read {
                    FieldScope::None => false,
                    FieldScope::All => true,
                    FieldScope::AllowList(fields) => !fields.is_empty(),
                })
        };
        match op {
            RuntimeOp::DescribeCapabilities => false,
            RuntimeOp::ListEntities {
                required_components,
                ..
            } => required_components.iter().all(readable),
            RuntimeOp::ReadComponent { component, .. } => readable(component),
            RuntimeOp::ReadField {
                component, path, ..
            } => self
                .components
                .get(component)
                .is_some_and(|p| permits(&p.read, path)),
            RuntimeOp::WriteField {
                component, path, ..
            } => self
                .components
                .get(component)
                .is_some_and(|p| permits(&p.write, path)),
            RuntimeOp::InsertComponent { component, .. } => {
                self.components.get(component).is_some_and(|p| p.insert)
            }
            RuntimeOp::RemoveComponent { component, .. } => {
                self.components.get(component).is_some_and(|p| p.remove)
            }
            RuntimeOp::InvokeAction { action, .. } => self.actions.contains(action),
            RuntimeOp::ReadTransformsXy { .. } => self.packed(PackedTransform::Xy, false),
            RuntimeOp::WriteTransformsXy { .. } => self.packed(PackedTransform::Xy, true),
            RuntimeOp::ReadTransforms { .. } => self.packed(PackedTransform::Trs, false),
            RuntimeOp::WriteTransforms { .. } => self.packed(PackedTransform::Trs, true),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GrantRevision(Option<u32>, Option<u32>);

impl GrantRevision {
    pub(super) fn stable(world: &World) -> Option<Self> {
        use nara_ecs::bevy_ecs::change_detection::DetectChanges;
        let revision = Self(
            world
                .get_resource_ref::<RuntimeCapabilities>()
                .map(|r| r.last_changed().get()),
            world
                .get_resource_ref::<RuntimeActionRegistry>()
                .map(|r| r.last_changed().get()),
        );
        // A resource can be replaced twice in one exclusive tick.
        let current = Some(world.read_change_tick().get());
        (revision.0 != current && revision.1 != current).then_some(revision)
    }
}
