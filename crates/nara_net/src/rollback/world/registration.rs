use super::{
    CanonicalDigest, RollbackWorldRunner, SavedWorld, check_unique_keys,
    checkpoint::{restore_resource, save_components},
};
use crate::{
    NetError,
    participant::{
        CheckpointParticipant, PortableParticipant, RollbackCoverageAudit, SettlementHook,
    },
    rollback::{
        RollbackLocal,
        digest::{encode_value, entity_order},
        scope::EntityScope,
        spatial,
    },
};
use nara_app::{App, PluginId, States};
use nara_ecs::{Component, Resource, World};
use nara_reflect::Schema;
use std::{any::TypeId, collections::HashSet};
impl RollbackWorldRunner {
    pub(in crate::rollback) fn ensure_mutable_registration(&self) -> Result<(), NetError> {
        if std::sync::Arc::strong_count(&self.owner) != 1 {
            return Err(NetError::InvalidConfig(
                "registration while checkpoints are retained",
            ));
        }
        Ok(())
    }

    fn claim_resource_owner(&self, id: TypeId) -> Result<(), NetError> {
        if self.plan.captures.contains(&id)
            || self
                .participants
                .values()
                .any(|p| p.covers_resource() == Some(id))
        {
            return Err(NetError::InvalidConfig("duplicate resource owner"));
        }
        Ok(())
    }

    /// Captures native component values (including skipped fields) and compares their canonical
    /// Schema values. Register any additional digest fields with [`Self::register_digest`].
    /// `PartialEq` must cover all state that matters to simulation, including skipped fields.
    pub fn register_component<T: Component + Schema + Clone + PartialEq>(
        &mut self,
    ) -> Result<&mut Self, NetError> {
        self.ensure_mutable_registration()?;
        let schema = T::type_schema()?;
        if !schema.supports_postcard() || schema.id().as_str() != T::COMPONENT_ID {
            return Err(NetError::InvalidConfig(
                "rollback components require a matching native Postcard Schema",
            ));
        }
        if self.digests.contains_key(&("component", T::COMPONENT_ID)) {
            return Err(NetError::ComponentIdConflict(T::COMPONENT_ID));
        }
        self.portable_keys.insert(T::COMPONENT_ID);
        self.register_component_capture::<T>(PartialEq::eq);
        self.digests.insert(
            ("component", T::COMPONENT_ID),
            Box::new(move |app, scope, digest| {
                let world = app.world();
                let rows: Vec<_> = scope
                    .rows::<T>(world)
                    .map(|(entity, value)| (entity_order(world, entity), value))
                    .collect();
                check_unique_keys(rows.iter().map(|row| row.0))?;
                digest.push_bytes(schema.postcard_schema_hash().as_bytes());
                digest.push_u64(rows.len() as u64);
                for (key, value) in rows {
                    scope.push_entity(digest, key);
                    digest.push_bytes(&encode_value(&schema, value)?);
                }
                Ok(())
            }),
        );
        Ok(self)
    }

    /// App checkpoints already include all installed fixed states. This registers the stable
    /// encoding of one state's current and pending values for cross-peer comparison.
    pub fn register_fixed_state<S: States>(
        &mut self,
        key: &'static str,
        encode: fn(&S, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.ensure_mutable_registration()?;
        if self.states.contains(&TypeId::of::<S>()) {
            return Err(NetError::InvalidConfig("duplicate fixed state"));
        }
        if self.app.capture_fixed_state_snapshot::<S>().is_none() {
            return Err(NetError::InvalidConfig("register an installed fixed state"));
        }
        self.add_digest("fixed state", key, move |app, _, digest| {
            let state = app
                .capture_fixed_state_snapshot::<S>()
                .ok_or(NetError::InvalidConfig(
                    "fixed state was removed during rollback",
                ))?;
            encode(state.current(), digest)?;
            digest.push_bool(state.pending().is_some());
            if let Some(next) = state.pending() {
                encode(next, digest)?;
            }
            Ok(())
        })?;
        self.states.insert(TypeId::of::<S>());
        self.portable_keys.insert(key);
        Ok(self)
    }

    /// Captures a game resource and skips restoring it when its native value is equal.
    pub fn register_resource<R: Resource + Clone + PartialEq>(
        &mut self,
        key: &'static str,
        encode: fn(&R, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.register_resource_checkpoint::<R, R>(
            key,
            Clone::clone,
            |world, saved| restore_resource(world, Some(saved)),
            encode,
        )
    }

    /// Registers an in-memory snapshot for a resource with private or non-cloneable state.
    /// `restore` rebuilds the resource from a captured value. The runner handles absence at
    /// the checkpoint boundary and calls `encode` on the current value for peer comparison.
    pub fn register_resource_checkpoint<R: Resource, S: Send + Sync + 'static>(
        &mut self,
        key: &'static str,
        capture: fn(&R) -> S,
        restore: fn(&mut World, &S),
        encode: fn(&R, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.ensure_mutable_registration()?;
        self.claim_resource_owner(TypeId::of::<R>())?;
        self.add_digest("resource", key, move |app, _, digest| {
            let resource = app.world().get_resource::<R>();
            digest.push_bool(resource.is_some());
            if let Some(resource) = resource {
                encode(resource, digest)?;
            }
            Ok(())
        })?;
        self.portable_keys.insert(key);
        self.support_checkpoint_resource::<R>();
        self.add_capture(move |world, _| {
            let saved = world.get_resource::<R>().map(capture);
            SavedWorld::custom(Vec::new(), move |world| {
                if let Some(value) = &saved {
                    restore(world, value);
                } else {
                    world.remove_resource::<R>();
                }
                Ok(())
            })
        });
        Ok(self)
    }

    /// Adds game-specific data to the digest. Exclude [`RollbackLocal`] entities and encode
    /// identity-keyed collections in stable order.
    pub fn register_digest(
        &mut self,
        key: &'static str,
        encode: fn(&World, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.ensure_mutable_registration()?;
        self.add_digest("game", key, move |app, _, digest| {
            encode(app.world(), digest)
        })
    }

    pub(in crate::rollback) fn add_digest(
        &mut self,
        kind: &'static str,
        key: &'static str,
        encode: impl Fn(&App, &EntityScope, &mut CanonicalDigest) -> Result<(), NetError> + 'static,
    ) -> Result<&mut Self, NetError> {
        if key.is_empty() || self.digests.contains_key(&(kind, key)) {
            return Err(NetError::InvalidConfig(
                "rollback digest keys must be distinct and nonempty",
            ));
        }
        self.digests.insert((kind, key), Box::new(encode));
        Ok(self)
    }

    #[cfg(any(
        feature = "physics-2d",
        feature = "physics-3d",
        feature = "nav-2d",
        feature = "nav-3d"
    ))]
    pub(in crate::rollback) fn add_scope_source(
        &mut self,
        source: impl Fn(&World, &mut Vec<nara_ecs::Entity>) + 'static,
    ) {
        self.scope_sources.push(Box::new(source));
    }

    pub(in crate::rollback) fn add_capture(
        &mut self,
        capture: impl Fn(&World, &EntityScope) -> SavedWorld + 'static,
    ) {
        self.captures.push(Box::new(capture));
    }

    pub(in crate::rollback) fn register_component_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
    ) {
        self.track_component::<T>();
        if self.components.insert(TypeId::of::<T>()) {
            self.add_capture(move |world, scope| save_components::<T>(world, scope, equal, None));
        }
    }

    #[cfg(feature = "physics-3d")]
    pub(in crate::rollback) fn register_conditional_component_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
        tracks: fn(&T) -> bool,
    ) {
        if self.components.insert(TypeId::of::<T>()) {
            self.add_scope_source(move |world, entities| {
                entities.extend(
                    crate::rollback::scope::entities_with::<T>(world)
                        .filter(|&entity| world.get::<T>(entity).is_some_and(tracks)),
                );
            });
            self.add_capture(move |world, scope| {
                save_components::<T>(world, scope, equal, Some(tracks))
            });
        }
    }

    /// Includes the owner of a component already captured by a subsystem's checkpoint.
    pub(in crate::rollback) fn track_component<T: Component>(&mut self) {
        self.tracked_components
            .insert(TypeId::of::<T>(), World::component_id::<T>);
    }

    /// Captures spatial state only for entities already in scope. Restores its values after
    /// subsystem checkpoints, which can reattach retained children or change their flags.
    pub(in crate::rollback) fn register_scoped_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
    ) {
        if self.components.insert(TypeId::of::<T>()) {
            self.spatial_captures.push(Box::new(move |world, scope| {
                save_components::<T>(world, scope, equal, None)
            }));
        }
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(in crate::rollback) fn register_physics_component<
        T: Component + Clone + PartialEq + crate::rollback::physics::fields::Field,
    >(
        &mut self,
    ) {
        crate::rollback::physics::fields::register::<T>(self);
        self.register_component_capture::<T>(PartialEq::eq);
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(in crate::rollback) fn register_marker<
        T: Component + Clone + crate::rollback::physics::fields::Field,
    >(
        &mut self,
    ) {
        crate::rollback::physics::fields::register::<T>(self);
        self.register_component_capture::<T>(|_, _| true);
    }

    pub(in crate::rollback) fn register_resource_capture<R: Resource + Clone + PartialEq>(
        &mut self,
    ) {
        if self.plan.captures.insert(TypeId::of::<R>()) {
            self.add_capture(|world, _| {
                let value = world.get_resource::<R>().cloned();
                SavedWorld::custom(Vec::new(), move |world| {
                    restore_resource(world, value.as_ref());
                    Ok(())
                })
            });
        }
    }

    pub(in crate::rollback) fn support_checkpoint_resource<R: Resource>(&mut self) {
        self.support_checkpoint_resource_id(TypeId::of::<R>());
    }

    pub(in crate::rollback) fn support_checkpoint_resource_id(&mut self, resource: TypeId) {
        self.plan.captures.insert(resource);
        self.plan.digests.insert(resource);
    }

    pub(super) fn validate_checkpoint_resources(&self) -> Result<(), NetError> {
        let world = self.app.world();
        if self.is_tainted() {
            return Err(nara_app::FixedCheckpointError::TaintedWorld.into());
        }
        for (id, name) in &self.required {
            if !resource_present(world, *id) {
                return Err(NetError::UnsupportedRollbackResource(name));
            }
        }
        for (resource, name) in crate::rollback::plan::requirements(world) {
            if !resource.is_some_and(|id| {
                self.plan.captures.contains(&id) && self.plan.digests.contains(&id)
            }) {
                return Err(NetError::UnsupportedRollbackResource(name));
            }
        }
        #[cfg(feature = "nav-3d")]
        crate::rollback::navigation::validate(world)?;
        #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
        crate::rollback::navigation::validate_local(world)?;
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        crate::rollback::physics::validate_local(world)?;
        if world.component_id::<RollbackLocal>().is_some() {
            let mut fixed = Vec::new();
            self.app.fixed_checkpoint_entities(&mut fixed);
            if fixed
                .into_iter()
                .any(|e| world.get::<RollbackLocal>(e).is_some())
            {
                return Err(NetError::InvalidConfig(
                    "a fixed checkpoint participant cannot be RollbackLocal",
                ));
            }
        }
        spatial::validate_local(world)?;
        Ok(())
    }
}

fn resource_present(world: &World, id: TypeId) -> bool {
    world
        .components()
        .get_id(id)
        .is_some_and(|id| world.contains_resource_by_id(id))
}

impl RollbackWorldRunner {
    pub fn register_participant(
        &mut self,
        p: impl CheckpointParticipant,
    ) -> Result<&mut Self, NetError> {
        self.ensure_mutable_registration()?;
        let key = p.id();
        if key.is_empty() || self.participants.contains_key(key) {
            return Err(NetError::InvalidConfig(
                "duplicate or empty checkpoint participant",
            ));
        }
        if let Some(id) = p.covers_resource() {
            self.claim_resource_owner(id)?;
            self.support_checkpoint_resource_id(id);
        }
        if let Some(id) = p.covers_plugin() {
            self.cover_plugin(id)
        }
        self.portable_keys.insert(key);
        self.participants.insert(key, Box::new(p));
        Ok(self)
    }
    pub fn register_portable(
        &mut self,
        p: impl PortableParticipant,
    ) -> Result<&mut Self, NetError> {
        self.validate_portable_section(&p)?;
        self.portable_covered_keys
            .extend(p.covered_checkpoint_keys().iter().copied());
        self.portable.insert(p.section_id(), Box::new(p));
        Ok(self)
    }

    pub(in crate::rollback) fn validate_portable_section(
        &self,
        p: &impl PortableParticipant,
    ) -> Result<(), NetError> {
        self.ensure_mutable_registration()?;
        let id = p.section_id();
        let extra = p.covered_checkpoint_keys();
        let mut declared = HashSet::new();
        if id.is_empty()
            || id.len() > 255
            || id == super::super::transfer::BUILTIN_PORTABLE_SECTION
            || self.portable.contains_key(id)
            || self.portable_covered_keys.contains(id)
            || extra.iter().any(|key| {
                key.is_empty()
                    || *key == id
                    || *key == super::super::transfer::BUILTIN_PORTABLE_SECTION
                    || !declared.insert(*key)
                    || self.portable.contains_key(key)
                    || self.portable_covered_keys.contains(key)
                    || !self.app.fixed_checkpoint_keys().any(|k| k == *key)
            })
        {
            return Err(NetError::InvalidConfig(
                "duplicate or invalid portable section",
            ));
        }
        Ok(())
    }
    pub fn register_settlement(&mut self, h: impl SettlementHook) -> Result<&mut Self, NetError> {
        self.ensure_mutable_registration()?;
        if h.id().is_empty()
            || self.hooks.contains_key(h.id())
            || h.source().is_empty()
            || crate::participant::is_reserved_effect_source(h.source())
            || self
                .hooks
                .values()
                .any(|other| other.source() == h.source())
        {
            return Err(NetError::InvalidConfig("duplicate settlement hook"));
        }
        self.hooks.insert(h.id(), Box::new(h));
        Ok(self)
    }
    pub(in crate::rollback) fn cover_plugin(&mut self, id: PluginId) {
        self.covered.insert(id);
    }
    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(in crate::rollback) fn cover_message<M: nara_ecs::Message>(&mut self) {
        self.messages.insert(TypeId::of::<M>());
    }
    pub fn coverage_audit(&self) -> RollbackCoverageAudit {
        let a = self.audit_rollback_plan();
        let mut result = RollbackCoverageAudit {
            world_tainted: self.is_tainted(),
            unknown_plugins: a.unknown_plugins,
            incompatible_plugins: a.incompatible_plugins,
            uncovered_checkpointable_plugins: a
                .uncovered_checkpointable_plugins
                .into_iter()
                .filter(|id| !self.covered.contains(id))
                .collect(),
            missing_capture: a.missing_capture,
            missing_digest: a.missing_digest,
            missing_portable_participants: self
                .portable_keys
                .iter()
                .copied()
                .chain(self.app.fixed_checkpoint_keys())
                .filter(|id| {
                    !self.portable.contains_key(id) && !self.portable_covered_keys.contains(id)
                })
                .collect(),
        };
        for (id, name) in &self.required {
            if !resource_present(self.app.world(), *id) {
                result.missing_capture.push(name);
                result.missing_digest.push(name)
            }
        }
        for (id, name) in self.app.rollback_message_types() {
            if !self.messages.contains(&id) {
                result.missing_digest.push(name)
            }
        }
        if self
            .app
            .fixed_state_types()
            .any(|id| !self.states.contains(&id))
        {
            result.missing_digest.push("fixed state")
        }
        #[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
        crate::rollback::physics::portable::audit(self, &mut result.missing_portable_participants);
        result.missing_portable_participants.sort_unstable();
        result.missing_portable_participants.dedup();
        result.missing_capture.sort_unstable();
        result.missing_digest.sort_unstable();
        result
    }
    pub fn require_coverage(&self, portable: bool) -> Result<(), NetError> {
        let audit = self.coverage_audit();
        if !audit.is_same_world_ready() || portable && !audit.is_portable_ready() {
            return Err(NetError::CoverageIncomplete(format!("{audit:?}")));
        }
        self.validate_checkpoint_resources()
    }
}
