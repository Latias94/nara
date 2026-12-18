use super::*;

impl EditorCommand {
    pub fn duplicate(
        scene: &SceneDocument,
        entities: &[(EntityUuid, EntityUuid)],
    ) -> Result<Self, EditorError> {
        let remap: BTreeMap<_, _> = entities.iter().copied().collect();
        let mut names: BTreeSet<_> = scene.entities.iter().map(|row| row.name.clone()).collect();
        let mut ids: BTreeSet<_> = scene.entities.iter().map(|row| row.id).collect();
        let mut commands = Vec::new();
        for (&source, &id) in &remap {
            if !ids.insert(id) {
                return Err(EditorError::DuplicateEntity(id));
            }
            let mut copy = scene
                .entities
                .iter()
                .find(|row| row.id == source)
                .ok_or(EditorError::MissingEntity(source))?
                .clone();
            let base = copy.name.clone();
            copy.name = format!("{base} Copy");
            let mut suffix = 2;
            while !names.insert(copy.name.clone()) {
                copy.name = format!("{base} ({suffix})");
                suffix += 1;
            }
            copy.id = id;
            if let Some(parent) = copy.parent.and_then(|parent| remap.get(&parent)) {
                copy.parent = Some(*parent);
            }
            remap_component_references(&mut copy, &remap)?;
            commands.push(Self::Create(copy));
        }
        Ok(Self::Batch(commands))
    }
}

pub(super) fn remap_component_references(
    row: &mut SceneEntity,
    remap: &BTreeMap<EntityUuid, EntityUuid>,
) -> Result<(), EditorError> {
    for record in row.components.values_mut().chain(
        row.prefab
            .iter_mut()
            .flat_map(|mount| mount.added_components.values_mut()),
    ) {
        if let Some(value) = record.value_mut() {
            prefabs::remap_references(value, &mut |reference| {
                Ok(remap.get(&reference).copied().unwrap_or(reference))
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_preserves_parent_components_and_remaps_selected_references() {
        let entity = |number| {
            format!("00000000-0000-4000-8000-{number:012}")
                .parse()
                .unwrap()
        };
        let mut scene = SceneDocument::new("00000000-0000-4000-8000-000000000099".parse().unwrap());
        let parent = entity(1);
        let child = entity(2);
        let mut row = SceneEntity::new(child, "Beacon");
        row.parent = Some(parent);
        let component = ComponentTypeId::new("test.Link");
        row.components.insert(
            component.clone(),
            SceneComponent::known(
                nara_reflect::ComponentSchemaVersion::ONE,
                ComponentValue::map([("target", ComponentValue::EntityReference(parent))]),
            ),
        );
        scene.entities = vec![SceneEntity::new(parent, "Root"), row.clone()];
        let EditorCommand::Batch(commands) =
            EditorCommand::duplicate(&scene, &[(child, entity(4)), (parent, entity(3))]).unwrap()
        else {
            panic!("expected one batch")
        };
        let copy = commands
            .iter()
            .find_map(|command| match command {
                EditorCommand::Create(row) if row.id == entity(4) => Some(row),
                _ => None,
            })
            .unwrap();
        assert_eq!(copy.name, "Beacon Copy");
        assert_eq!(copy.parent, Some(entity(3)));
        assert_eq!(
            copy.components[&component].value().unwrap().get("target"),
            Some(&ComponentValue::EntityReference(entity(3)))
        );
        let EditorCommand::Batch(single) =
            EditorCommand::duplicate(&scene, &[(child, entity(5))]).unwrap()
        else {
            panic!("expected one batch")
        };
        let EditorCommand::Create(copy) = &single[0] else {
            panic!("expected create")
        };
        assert_eq!(copy.parent, row.parent);
        assert_eq!(copy.components, row.components);
        assert!(matches!(
            EditorCommand::duplicate(&scene, &[(child, parent)]),
            Err(EditorError::DuplicateEntity(_))
        ));
    }
}
