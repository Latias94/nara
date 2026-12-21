use super::*;
use crate::{EntityIdentity, Name, SceneMember, cooked::PreparedScene, spatial::GlobalTransform};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{ChildOf, Children};
use std::any::TypeId;

type Insert = Box<dyn FnOnce(&mut World, Entity) + Send + Sync>;
type Edit = Box<dyn FnOnce(&mut PreparedScene<'_>, usize) -> Option<Insert> + Send + Sync>;

/// Overrides are applied in call order to the prepared root, before publication.
/// Transform setters replace authored values. The options' offsets compose first.
#[must_use]
pub struct PrefabSpawnBuilder<'a> {
    id: AssetId,
    asset: Option<&'a PrefabAsset>,
    options: PrefabInstantiateOptions,
    pub(super) overrides: Overrides,
}

#[derive(Default)]
pub(super) struct Overrides {
    edits: Vec<Edit>,
    pub(super) components: Vec<TypeId>,
    pub(super) register: Vec<fn(&mut World) -> nara_ecs::bevy_ecs::component::ComponentId>,
    pub(super) transform: bool,
}
impl Overrides {
    pub(super) fn prepare(
        &mut self,
        scene: &mut PreparedScene<'_>,
        slot: usize,
    ) -> Result<Vec<Insert>, SceneError> {
        if self.components.iter().any(|ty| {
            [
                TypeId::of::<EntityIdentity>(),
                TypeId::of::<SceneMember>(),
                TypeId::of::<PrefabOrigin>(),
                TypeId::of::<PrefabMember>(),
                TypeId::of::<PrefabParentUnloadPolicy>(),
                TypeId::of::<ChildOf>(),
                TypeId::of::<Children>(),
                TypeId::of::<GlobalTransform>(),
                TypeId::of::<crate::spatial::GlobalRenderOrder2d>(),
                TypeId::of::<crate::spatial::SpatialAffineOverride>(),
            ]
            .contains(ty)
        }) {
            return Err(SceneError::InvalidPrefabOverride(
                "hierarchy, global transforms and membership are managed by the scene",
            ));
        }
        Ok(self
            .edits
            .drain(..)
            .filter_map(|edit| edit(scene, slot))
            .collect())
    }
}

impl<'a> PrefabSpawnBuilder<'a> {
    pub fn new(id: AssetId) -> Self {
        Self {
            id,
            asset: None,
            options: Default::default(),
            overrides: Default::default(),
        }
    }
    pub fn from_asset(id: AssetId, asset: &'a PrefabAsset) -> Self {
        Self {
            asset: Some(asset),
            ..Self::new(id)
        }
    }
    pub fn with_options(mut self, options: PrefabInstantiateOptions) -> Self {
        self.options = options;
        self
    }
    pub fn with_parent(mut self, parent: Entity) -> Self {
        self.options.parent = Some(parent);
        self
    }
    pub fn with_name(self, name: impl Into<String>) -> Self {
        self.with_component(Name::new(name))
    }
    pub fn with_transform(self, value: Transform) -> Self {
        self.edit_transform(move |t| *t = value)
    }
    pub fn with_translation(self, value: Vec3) -> Self {
        self.edit_transform(move |t| t.translation = value)
    }
    pub fn with_rotation(self, value: Quat) -> Self {
        self.edit_transform(move |t| t.rotation = value)
    }
    pub fn with_scale(self, value: Vec3) -> Self {
        self.edit_transform(move |t| t.scale = value)
    }
    pub fn with_xy(self, value: Vec2) -> Self {
        self.edit_transform(move |t| t.set_xy(value))
    }
    pub fn with_rotation_z(self, value: f32) -> Self {
        self.edit_transform(move |t| t.rotation = Quat::from_rotation_z(value))
    }
    fn edit_transform(mut self, edit: impl Fn(&mut Transform) + Send + Sync + 'static) -> Self {
        self.overrides.transform = true;
        self.overrides.edits.push(Box::new(move |scene, _| {
            scene.map_root_components::<Transform>(|value| {
                let mut t = value.unwrap_or_default();
                edit(&mut t);
                t
            });
            None
        }));
        self
    }
    /// Replace a prepared component or add a runtime-only component during staging.
    pub fn with_component<T: Component>(mut self, component: T) -> Self {
        let ty = TypeId::of::<T>();
        let any = &component as &dyn std::any::Any;
        if let Some(t) = any.downcast_ref::<Transform>() {
            return self.with_transform(*t);
        }
        if let Some(&marker) = any.downcast_ref::<crate::spatial::OriginExempt>() {
            self.overrides.edits.push(Box::new(move |scene, _| {
                scene.map_root_components(|_| marker);
                None
            }));
            return self;
        }
        self.overrides.components.push(ty);
        self.overrides.register.push(World::register_component::<T>);
        self.overrides.edits.push(Box::new(move |scene, slot| {
            let component = scene.override_component(slot, component).err()?;
            Some(Box::new(move |world, entity| {
                world.insert_batch([(entity, component)]);
            }))
        }));
        self
    }
    pub fn spawn(self, world: &mut World) -> Result<PrefabSpawnOutcome, SceneError> {
        require_plugin(world)?;
        let loaded;
        let (asset, pin) = match self.asset {
            Some(asset) => (
                asset,
                world
                    .resource::<AssetServer>()
                    .acquire_lease(AssetProductRef::primary(self.id)),
            ),
            None => {
                let (asset, pin) = load_prefab(world, self.id, self.options.parent)?;
                loaded = asset;
                (&loaded, pin)
            }
        };
        instantiate_prefab_asset(
            world,
            self.id,
            asset,
            self.options,
            DependencyInput::Sync(pin),
            &mut None,
            self.overrides,
        )
    }
}
