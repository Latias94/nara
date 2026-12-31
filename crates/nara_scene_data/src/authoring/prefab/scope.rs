use super::*;
pub(super) struct Scope<'a> {
    pub(super) budget: budget::Budget,
    pub(super) document: DocumentId,
    pub(super) asset: Option<AssetId>,
    pub(super) schemas: &'a ComponentSchemaCatalog,
    pub(super) ids: EntityIds,
    pub(super) parent: Option<&'a Scope<'a>>,
    pub(super) assets: &'a BTreeMap<String, SceneAssetRecord>,
    pub(super) animation_index: Cell<Option<u32>>,
}

impl Scope<'_> {
    pub(super) fn resolve(&self, id: EntityUuid) -> Option<EntityUuid> {
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some(final_id) = current.ids.get(&id) {
                return Some(*final_id);
            }
            scope = current.parent;
        }
        None
    }

    pub(super) fn asset_chain(&self) -> Vec<AssetId> {
        let mut chain = Vec::new();
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some(asset) = current.asset {
                chain.push(asset);
            }
            scope = current.parent;
        }
        chain
    }

    pub(super) fn remap(
        &self,
        value: &mut ComponentValue,
        fallback: Option<&Scope<'_>>,
        #[cfg(feature = "cook")] trace: Option<(BindingTrace<'_>, &ComponentFieldPath)>,
    ) -> Result<(), PrefabError> {
        #[cfg(feature = "cook")]
        if let Some((mut trace, prefix)) = trace {
            // Enum variants are one-key maps in ComponentValue. Use the concrete key so
            // a sparse variant edit can replace bindings recorded for that subtree.
            let mut path: Vec<_> = prefix
                .segments()
                .iter()
                .map(|segment| match segment {
                    ComponentFieldPathSegment::Variant(variant) => {
                        ComponentFieldPathSegment::field(variant)
                    }
                    segment => segment.clone(),
                })
                .collect();
            trace.remove_prefix(&path);
            return remap_with_paths(value, &mut path, &mut |id, path| {
                if let Some(target) = self.resolve(*id) {
                    *id = target;
                } else if let Some(&target) = fallback.and_then(|scope| scope.ids.get(id)) {
                    trace.record(path, TemplateEntityBinding::MountFallback(*id))?;
                    *id = target;
                } else {
                    trace.record(path, TemplateEntityBinding::Unresolved(*id))?;
                }
                Ok(())
            });
        }
        visit_entity_references_mut(value, |id| {
            if let Some(final_id) = self
                .resolve(*id)
                .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
            {
                *id = final_id;
            }
        });
        Ok(())
    }

    pub(super) fn component(
        &self,
        entity: EntityUuid,
        id: &ComponentTypeId,
        source: &SceneComponent,
        fallback: Option<&Scope<'_>>,
        #[cfg(feature = "cook")] trace: Option<BindingTrace<'_>>,
    ) -> Result<SceneComponent, PrefabError> {
        let SceneComponent::Known { version, value } = source else {
            return Ok(source.clone());
        };
        let mut value = value.clone();
        if let Some(schema) =
            find_schema(self.schemas, id).filter(|schema| schema.version() == *version)
        {
            for field in schema.fields() {
                if let Ok(present) = value.get_path(field.path()) {
                    self.budget.defaults(field.shape(), present)?;
                } else if let Some(default) = field.default_value() {
                    self.budget
                        .charge(default.retained_bytes() + field.path().to_string().len())?;
                    self.budget.defaults(field.shape(), default)?;
                }
            }
            value = schema.with_defaults(value).map_err(|source| {
                PrefabError::invalid_document(
                    self.document,
                    SceneDocumentError::InvalidComponentValue {
                        entity,
                        component: id.clone(),
                        source: source.into(),
                    },
                )
            })?;
        }
        #[cfg(feature = "cook")]
        let root = ComponentFieldPath::empty();
        self.remap(
            &mut value,
            fallback,
            #[cfg(feature = "cook")]
            trace.map(|trace| (trace, &root)),
        )?;
        Ok(SceneComponent::known(*version, value))
    }

    pub(super) fn bind_animation(
        &self,
        targets: &mut AnimationTargetBindings,
        entity: EntityUuid,
        fallback: Option<&Scope<'_>>,
    ) -> Result<(), PrefabError> {
        if self.parent.is_none() && fallback.is_none() {
            return Ok(());
        }
        self.budget
            .charge(64 + 4 * AnimationTargetBindings::MAX_SCOPES_PER_PLAYER)?;
        let order = std::iter::successors(Some(self), |scope| scope.parent)
            // A final scene UUID already resolves to itself. Keep the scene map when its IDs
            // must take precedence over a mounted prefab's fallback map.
            .filter(|scope| scope.parent.is_some() || fallback.is_some())
            .chain(fallback)
            .filter(|scope| !scope.ids.is_empty())
            .map(|scope| {
                if let Some(index) = scope.animation_index.get() {
                    return Ok(index);
                }
                let index = targets.scopes.len() as u32;
                self.budget.charge(64 * scope.ids.len())?;
                targets.scopes.push(scope.ids.clone());
                scope.animation_index.set(Some(index));
                Ok(index)
            })
            .collect::<Result<_, PrefabError>>()?;
        targets.players.insert(entity, order);
        Ok(())
    }
}
