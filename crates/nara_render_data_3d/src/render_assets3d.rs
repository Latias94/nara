//! Reverse product index shared by authored requests and LOD hydration.
use nara_asset::{
    Asset, AssetEvents, AssetHandleId, AssetProductRef, AssetResolver, AssetServer, AssetSlot,
    AssetSlotRevision, Assets, TextureRef,
    image::ImageAsset,
    model::{Material3dAsset, MeshAsset},
};
use nara_ecs::{Entity, World};
use std::collections::{HashMap, HashSet};

pub fn image_slot(texture: &TextureRef) -> Option<AssetSlot<ImageAsset>> {
    match texture {
        TextureRef::Image(slot) => Some(slot.clone()),
        TextureRef::RenderTarget(_) => None,
    }
}

/// Authored shader fallback. An explicit ECS shader has priority.
pub fn material_custom_shader(
    world: &World,
    slot: &AssetSlot<Material3dAsset>,
) -> Option<AssetProductRef> {
    AssetResolver::resolve(world, Some(slot))
        .value?
        .custom_shader()
}

/// Reads the resident descriptor for inline, handle and product bindings.
pub fn material_descriptor<'a>(
    world: &'a World,
    slot: &'a AssetSlot<Material3dAsset>,
) -> Option<&'a nara_asset::model::Material3dDescriptor> {
    Some(
        AssetResolver::resolve(world, Some(slot))
            .value?
            .descriptor(),
    )
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
enum Key {
    Product(AssetProductRef),
    Handle(AssetHandleId),
    Inline(usize),
}

fn key<T: Asset>(slot: &AssetSlot<T>) -> Key {
    match slot {
        AssetSlot::Product(id) => Key::Product(*id),
        AssetSlot::Handle(h) => Key::Handle(h.id()),
        AssetSlot::Inline(arc) => Key::Inline(std::sync::Arc::as_ptr(arc) as usize),
    }
}

#[derive(PartialEq)]
struct Revision(Option<AssetHandleId>, Option<AssetSlotRevision>);

fn revision<T: Asset>(world: &World, slot: &AssetSlot<T>) -> Revision {
    let resolved = AssetResolver::resolve(world, Some(slot));
    let value = resolved.handle.and_then(|h| {
        resolved.value?;
        Some(world.get_resource::<Assets<T>>()?.slot_revision(h))
    });
    Revision(resolved.handle.map(|h| h.id()), value)
}

struct Binding<T: Asset> {
    slot: AssetSlot<T>,
    revision: Revision,
    users: HashSet<Entity>,
}

struct Links<T: Asset> {
    slots: HashMap<Key, Binding<T>>,
    owners: HashMap<Entity, Vec<Key>>,
    pending: HashSet<Key>,
    store: Option<AssetSlotRevision>,
}

impl<T: Asset> Default for Links<T> {
    fn default() -> Self {
        Self {
            slots: Default::default(),
            owners: Default::default(),
            pending: Default::default(),
            store: None,
        }
    }
}

impl<T: Asset> Links<T> {
    fn remove(&mut self, entity: Entity) {
        if let Some(keys) = self.owners.remove(&entity) {
            for key in keys {
                let Some(binding) = self.slots.get_mut(&key) else {
                    self.pending.remove(&key);
                    continue;
                };
                binding.users.remove(&entity);
                if binding.users.is_empty() {
                    self.slots.remove(&key);
                    self.pending.remove(&key);
                }
            }
        }
    }

    fn changed(
        &mut self,
        world: &mut World,
        remount: bool,
        published: bool,
        dirty: &mut HashSet<Entity>,
        requests: &mut HashSet<AssetProductRef>,
    ) {
        let store = world
            .get_resource::<Assets<T>>()
            .map(Assets::store_revision);
        if remount || published || store != self.store {
            self.store = store;
            for binding in self.slots.values() {
                if remount || binding.revision != revision(world, &binding.slot) {
                    dirty.extend(&binding.users);
                }
            }
        }
        for key in &self.pending {
            // A cold shared tier may wake without a mount or publication event. Retry once
            // per product, without cloning any user's group until residency actually changes.
            let binding = &self.slots[key];
            if let Some(product) = world
                .get_resource::<AssetServer>()
                .and_then(|s| AssetResolver::product_reference(&binding.slot, s))
                && requests.insert(product)
            {
                let _ = AssetResolver::request(world, &binding.slot);
            }
            if binding.revision != revision(world, &binding.slot) {
                dirty.extend(&binding.users);
            }
        }
    }

    fn bind(
        &mut self,
        world: &mut World,
        entity: Entity,
        slot: &AssetSlot<T>,
        requests: &mut HashSet<AssetProductRef>,
    ) {
        if slot.is_inline() {
            return;
        }
        let k = key(slot);
        if let Some(product) = world
            .get_resource::<AssetServer>()
            .and_then(|s| AssetResolver::product_reference(slot, s))
            && requests.insert(product)
        {
            let _ = AssetResolver::request(world, slot);
        }
        let current = revision(world, slot);
        if current.1.is_none() {
            self.pending.insert(k);
        } else {
            self.pending.remove(&k);
        }
        let entry = self.slots.entry(k).or_insert_with(|| Binding {
            slot: slot.clone(),
            revision: Revision(None, None),
            users: HashSet::new(),
        });
        entry.revision = current;
        if entry.users.insert(entity) {
            self.owners.entry(entity).or_default().push(k);
        }
    }
}

/// The renderer supplies its shader asset type without coupling headless data to a shader crate.
pub struct RenderAssetRequests3d<S: Asset = ()> {
    mount: Option<u64>,
    events: Option<u64>,
    meshes: Links<MeshAsset>,
    materials: Links<Material3dAsset>,
    images: Links<ImageAsset>,
    shader_products: Links<S>,
    pub dirty: HashSet<Entity>,
    mesh_requests: HashSet<AssetProductRef>,
    requests: HashSet<AssetProductRef>,
    textures: HashMap<Key, Vec<AssetSlot<ImageAsset>>>,
}

impl<S: Asset> Default for RenderAssetRequests3d<S> {
    fn default() -> Self {
        Self {
            mount: None,
            events: None,
            meshes: Links::default(),
            materials: Links::default(),
            images: Links::default(),
            shader_products: Links::default(),
            dirty: HashSet::new(),
            mesh_requests: HashSet::new(),
            requests: HashSet::new(),
            textures: HashMap::new(),
        }
    }
}

impl<S: Asset> RenderAssetRequests3d<S> {
    pub fn begin(&mut self, world: &mut World) {
        let mount = world
            .get_resource::<AssetServer>()
            .map(AssetServer::runtime_source_generation);
        let events = world
            .get_resource::<AssetEvents>()
            .map(AssetEvents::sequence);
        let remount = mount != self.mount;
        let published = events != self.events;
        self.mount = mount;
        self.events = events;
        self.meshes.changed(
            world,
            remount,
            published,
            &mut self.dirty,
            &mut self.mesh_requests,
        );
        self.materials.changed(
            world,
            remount,
            published,
            &mut self.dirty,
            &mut self.requests,
        );
        self.shader_products.changed(
            world,
            remount,
            published,
            &mut self.dirty,
            &mut self.requests,
        );
        self.images.changed(
            world,
            remount,
            published,
            &mut self.dirty,
            &mut self.requests,
        );
    }

    pub fn remove(&mut self, entity: Entity) {
        self.meshes.remove(entity);
        self.materials.remove(entity);
        self.images.remove(entity);
        self.shader_products.remove(entity);
    }

    /// Retains a descriptor shader across frames, retrying cold products until publication.
    pub fn shader_product(&mut self, world: &mut World, entity: Entity, product: AssetProductRef) {
        self.shader_products.bind(
            world,
            entity,
            &AssetSlot::product(product),
            &mut self.requests,
        );
    }

    pub fn mesh(&mut self, world: &mut World, entity: Entity, slot: &AssetSlot<MeshAsset>) {
        self.meshes
            .bind(world, entity, slot, &mut self.mesh_requests);
    }

    pub fn image(&mut self, world: &mut World, entity: Entity, slot: &AssetSlot<ImageAsset>) {
        self.images.bind(world, entity, slot, &mut self.requests);
    }

    pub fn material(
        &mut self,
        world: &mut World,
        entity: Entity,
        slot: &AssetSlot<Material3dAsset>,
    ) {
        self.materials.bind(world, entity, slot, &mut self.requests);
        let images = self.textures.entry(key(slot)).or_insert_with(|| {
            let Some(material) = AssetResolver::resolve(world, Some(slot)).value else {
                return Vec::new();
            };
            let products = material.image_dependencies().map(AssetSlot::product);
            let local = material
                .textures()
                .filter(|texture| texture.product_ref().is_none())
                .filter_map(image_slot);
            products.chain(local).collect()
        });
        for image in images {
            self.images.bind(world, entity, image, &mut self.requests);
        }
    }

    pub fn mesh_requests(&self) -> usize {
        self.mesh_requests.len()
    }

    pub fn finish(&mut self) -> usize {
        let count = self.requests.len() + self.mesh_requests.len();
        self.mesh_requests.clear();
        self.requests.clear();
        self.textures.clear();
        count
    }
}

#[cfg(test)]
#[test]
fn shader_requests_retry_once_per_product_and_track_live_users() {
    struct Shader;
    let product = AssetProductRef::from_bytes([23; 32]).unwrap();
    let mut server = AssetServer::new();
    let handle = server.reserve_product::<Shader>(product).unwrap();
    let mut world = World::new();
    world.insert_resource(server);
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let mut requests = RenderAssetRequests3d::<Shader>::default();
    requests.begin(&mut world);
    for entity in [first, second] {
        requests.shader_product(&mut world, entity, product);
    }
    assert_eq!(requests.finish(), 1);
    requests.begin(&mut world);
    assert_eq!(requests.finish(), 1);
    assert!(requests.dirty.is_empty());
    requests.remove(first);
    let mut assets = Assets::default();
    assets.insert(handle, Shader);
    world.insert_resource(assets);
    requests.begin(&mut world);
    assert_eq!(requests.dirty, HashSet::from([second]));
    requests.dirty.clear();
    requests.remove(second);
    requests.shader_product(&mut world, second, product);
    requests.finish();
    requests.begin(&mut world);
    assert_eq!(requests.finish(), 0);
    world
        .resource_mut::<Assets<Shader>>()
        .insert(handle, Shader);
    requests.begin(&mut world);
    assert_eq!(requests.dirty, HashSet::from([second]));
    requests.dirty.clear();
    requests.remove(second);
    world
        .resource_mut::<Assets<Shader>>()
        .insert(handle, Shader);
    requests.begin(&mut world);
    assert!(requests.dirty.is_empty());
    assert_eq!(requests.finish(), 0);
}
