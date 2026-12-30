//! Authored pose constraints. Stable references are resolved within their scene instance.
use nara_core::EntityUuid;
use nara_ecs::Entity;
use nara_reflect::{
    __macro_support::PreparedValueWrite, ComponentCodecError, ComponentFieldPathSegment,
    ComponentValue, ComponentValueRef, ComponentValueShape, SchemaValue,
};
#[cfg(feature = "runtime")]
use {
    nara_ecs::World,
    nara_scene::{LiveEntityAddress, SceneManager},
};

/// A scene-local UUID or an explicitly bound live ECS entity.
/// Bound references require a stable scene UUID for persistence. The default is unbound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoseEntity {
    pub scene: Option<EntityUuid>,
    live: Option<Entity>,
}

#[derive(SchemaValue)]
struct PoseEntityValue {
    scene: Option<EntityUuid>,
}

impl From<Entity> for PoseEntity {
    fn from(entity: Entity) -> Self {
        Self {
            scene: None,
            live: Some(entity),
        }
    }
}

impl From<EntityUuid> for PoseEntity {
    fn from(uuid: EntityUuid) -> Self {
        Self {
            scene: Some(uuid),
            live: None,
        }
    }
}

impl PoseEntity {
    /// Returns a directly bound entity when the reference has no scene UUID.
    #[must_use]
    pub fn live_entity(self) -> Option<Entity> {
        self.live.filter(|_| self.scene.is_none())
    }

    fn missing_scene_uuid() -> ComponentCodecError {
        ComponentCodecError::invalid_field("scene", "a stable scene UUID for a live pose entity")
    }

    fn persistent_value(&self) -> Result<PoseEntityValue, ComponentCodecError> {
        if self.scene.is_none() && self.live.is_some() {
            return Err(Self::missing_scene_uuid());
        }
        Ok(PoseEntityValue { scene: self.scene })
    }

    /// Converts a live reference to its UUID within the owner's scene before encoding.
    #[cfg(feature = "runtime")]
    pub fn for_persistence(
        self,
        world: &World,
        owner: Entity,
    ) -> Result<Self, ComponentCodecError> {
        let Some(live) = self.live.filter(|_| self.scene.is_none()) else {
            return Ok(self);
        };
        let manager = world
            .get_resource::<SceneManager>()
            .ok_or_else(Self::missing_scene_uuid)?;
        let owner = manager
            .address_of(world, owner)
            .ok_or_else(Self::missing_scene_uuid)?;
        let target = manager
            .address_of(world, live)
            .filter(|target| target.instance == owner.instance)
            .ok_or_else(Self::missing_scene_uuid)?;
        Ok(target.entity.into())
    }

    #[cfg(feature = "runtime")]
    pub fn resolve(self, world: &World, owner: Entity) -> Option<Entity> {
        if let Some(uuid) = self.scene {
            let manager = world.get_resource::<SceneManager>()?;
            let instance = manager.address_of(world, owner)?.instance;
            manager.resolve_live_entity(
                world,
                LiveEntityAddress {
                    instance,
                    entity: uuid,
                },
            )
        } else {
            self.live.filter(|entity| world.get_entity(*entity).is_ok())
        }
    }
}

impl From<PoseEntityValue> for PoseEntity {
    fn from(value: PoseEntityValue) -> Self {
        Self {
            scene: value.scene,
            live: None,
        }
    }
}

impl SchemaValue for PoseEntity {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        PoseEntityValue::value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        PoseEntityValue::decode(value, field).map(Into::into)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.persistent_value()?.encode()
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        // Preserve the explicit live binding when editing the scene field alone.
        if let [ComponentFieldPathSegment::Field(name), ..] = path
            && name == "scene"
        {
            let update = PoseEntityValue::prepare_update_path(value, path, field)?;
            return Ok(Box::new(move |target| {
                let mut value = PoseEntityValue {
                    scene: target.scene,
                };
                update(&mut value);
                target.scene = value.scene;
            }));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }
}

nara_reflect::__schema_postcard_methods! {
    use nara_reflect::{
        PostcardElementBudget, PostcardField, PostcardReference,
        __macro_support::postcard_serde::{Deserializer, Serializer, ser::Error as _},
    };

    impl PostcardField for PoseEntity {
        const HAS_REFERENCES: bool = PoseEntityValue::HAS_REFERENCES;

        fn write<S: Serializer>(
            &self,
            serializer: S,
            depth: usize,
            budget: &mut PostcardElementBudget,
        ) -> Result<S::Ok, S::Error> {
            let value = self.persistent_value().map_err(S::Error::custom)?;
            value.write(serializer, depth, budget)
        }

        fn read<'de, D: Deserializer<'de>>(
            deserializer: D,
            depth: usize,
            budget: &mut PostcardElementBudget,
        ) -> Result<Self, D::Error> {
            PoseEntityValue::read(deserializer, depth, budget).map(Into::into)
        }

        fn visit_references(
            &self,
            visit: &mut dyn FnMut(PostcardReference),
        ) -> Result<(), ComponentCodecError> {
            self.persistent_value()?.visit_references(visit)
        }
    }
}
