//! Resolve all fields against one resident topology, including neighbors with no grass.
use super::*;
use nara_ecs::bevy_ecs::change_detection::Tick;

type TerrainQuery = (
    Entity,
    nara_ecs::Ref<'static, Terrain3d>,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct TerrainInputs {
    query: Option<(WorldId, QueryState<TerrainQuery>)>,
    requested: HashSet<Entity>,
    tiles: Vec<Surface<Arc<Terrain3d>>>,
    geometry: HashMap<Entity, TerrainTileGeometry>,
    links: HashMap<Entity, Link>,
}

struct Link {
    tile: usize,
    revision: Option<Tick>,
    material: Arc<TerrainMaterialInfo>,
}

impl TerrainInputs {
    pub(super) fn link(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        fields: &mut [ExtractedField],
    ) {
        self.requested.clear();
        self.requested.extend(fields.iter().filter_map(|field| {
            let id = field
                .surface
                .component
                .terrain
                .unwrap_or(field.surface.entity);
            world.get::<Terrain3d>(id).map(|_| id)
        }));
        if self.requested.is_empty() {
            self.tiles.clear();
            self.links.clear();
            self.geometry.clear();
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => {
                self.links.clear();
                self.geometry.clear();
                *slot = QueryState::try_new(world).map(|query| (world.id(), query));
            }
        }
        let Some((_, query)) = &self.query else {
            return;
        };
        let poses = world.get_resource::<nara_render_data::CameraPresentationPoses>();
        let mut count = 0;
        for (entity, terrain, pose, visibility) in query.iter_manual(world) {
            if !visibility.get() {
                continue;
            }
            let pose = poses.map_or_else(|| pose.affine(), |p| p.resolve(entity, pose));
            // Reuse a topology-only snapshot. Never copy indexed splats or material
            // palettes into every adjacent tile. Hole masks retain their allocation.
            let Some(surface) = Surface::new(entity, (), pose) else {
                continue;
            };
            if count == self.tiles.len() {
                self.tiles.push(Surface {
                    entity,
                    component: Arc::new(Terrain3d::new(terrain.heightfield.clone())),
                    world_from_local: pose,
                    local_from_world: surface.local_from_world,
                    origin_exempt: false,
                });
            }
            let tile = &mut self.tiles[count];
            tile.entity = entity;
            tile.world_from_local = pose;
            tile.local_from_world = surface.local_from_world;
            tile.origin_exempt = nara_scene::spatial::is_origin_exempt(world, entity);
            let data = Arc::make_mut(&mut tile.component);
            data.heightfield.clone_from(&terrain.heightfield);
            let settings = &mut data.settings;
            settings.ring_grid_resolution = terrain.settings.ring_grid_resolution;
            settings.lod_rings = terrain.settings.lod_rings;
            settings.is_vista = terrain.settings.is_vista;
            settings.render_layers = terrain.settings.render_layers;
            if self.requested.contains(&entity) {
                settings.holes.clone_from(&terrain.settings.holes);
                let changed = terrain.last_changed();
                let revision = (world.read_change_tick() != changed).then_some(changed);
                if let Some(link) = self.links.get_mut(&entity)
                    && link.revision == Some(changed)
                    && link.material.matches_albedo_assets(world, &terrain)
                {
                    link.tile = count;
                } else {
                    self.links.insert(
                        entity,
                        Link {
                            tile: count,
                            revision,
                            material: Arc::new(TerrainMaterialInfo::from_terrain(
                                world, entity, &terrain,
                            )),
                        },
                    );
                }
            } else {
                settings.holes.clear();
            }
            count += 1;
        }
        self.tiles.truncate(count);
        self.links.retain(|id, link| {
            self.requested.contains(id)
                && self.tiles.get(link.tile).is_some_and(|t| t.entity == *id)
        });
        TerrainTileGeometry::refresh_foliage(
            world,
            &mut self.geometry,
            &self.tiles,
            frames.first().map_or([0.; 3], |f| f.world_origin_offset()),
            &self.requested,
        );
        for field in fields {
            let source = &field.surface;
            let id = source.component.terrain.unwrap_or(source.entity);
            let Some(link) = self.links.get(&id) else {
                continue;
            };
            let tile = &self.tiles[link.tile];
            let surface = Surface {
                entity: source.entity,
                component: source.component.clone(),
                world_from_local: tile.world_from_local,
                local_from_world: tile.local_from_world,
                origin_exempt: tile.origin_exempt,
            };
            field.terrain = Some(TerrainClipmap::from_terrain(
                surface,
                &tile.component,
                link.material.clone(),
                &self.geometry[&id],
            ));
        }
    }
}

#[test]
fn reused_neighbor_slots_drop_holes_when_grass_moves_to_another_tile() {
    let mut world = World::new();
    let field = Arc::new(Heightfield3dAsset::flat(2, 2, nara_core::Vec2::ONE, 0.).unwrap());
    let tiles = [0., 1.].map(|x| {
        let mut terrain = Terrain3d::new(field.clone());
        terrain.settings.holes = vec![1];
        world
            .spawn((
                terrain,
                GlobalTransform::from(nara_scene::spatial::Transform::from_xyz(x, 0., 0.)),
                InheritedVisibility::VISIBLE,
            ))
            .id()
    });
    let mut inputs = TerrainInputs::default();
    for id in tiles {
        let mut grass = ExtractedField {
            surface: Surface::new(
                id,
                FoliageField3d::new(field.clone()),
                nara_core::Affine3A::IDENTITY,
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            accumulation_overrides: Default::default(),
            terrain: None,
        };
        inputs.link(&world, &[], std::slice::from_mut(&mut grass));
        assert_eq!(inputs.tiles.len(), 2);
        for tile in &inputs.tiles {
            assert_eq!(tile.component.settings.holes.is_empty(), tile.entity != id);
        }
    }
}

#[test]
fn terrain_material_cache_invalidates_on_same_handle_hot_reload_and_unload() {
    use nara_asset::{
        AssetSlot, Assets,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_core::{Color, Vec2};

    let solid = |rgba: [u8; 4]| {
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            rgba.repeat(4),
        )
        .unwrap()
    };

    let mut world = World::new();
    let mut server = nara_asset::AssetServer::default();
    let mut assets = Assets::<ImageAsset>::default();
    let handle = assets
        .add(&mut server, solid([255, 255, 255, 255]))
        .unwrap();
    world.insert_resource(server);
    world.insert_resource(assets);

    let hf = Arc::new(Heightfield3dAsset::flat(3, 3, Vec2::ONE, 0.0).unwrap());
    let mut terrain = Terrain3d::new(hf.clone());
    terrain.settings.layers[0] = crate::TerrainLayer3d {
        base_color: Color::WHITE,
        albedo_texture: Some(AssetSlot::handle(handle)),
        ..Default::default()
    };
    let terrain_id = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    world.increment_change_tick();

    let mut inputs = TerrainInputs::default();
    let mut sample_layer0 = |w: &World| {
        let mut grass = ExtractedField {
            surface: Surface::new(
                terrain_id,
                FoliageField3d::new(hf.clone()).with_terrain(terrain_id),
                nara_core::Affine3A::IDENTITY,
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            accumulation_overrides: Default::default(),
            terrain: None,
        };
        inputs.link(w, &[], std::slice::from_mut(&mut grass));
        let mat = Arc::clone(&grass.terrain.as_ref().unwrap().material);
        (mat.layer_colors[0], mat)
    };

    // Initial white placeholder resolves and caches stably when untouched.
    let (c0, mat0) = sample_layer0(&world);
    assert!((c0[0] - 1.0).abs() < 1.0e-5 && (c0[1] - 1.0).abs() < 1.0e-5);
    let (_, mat0_again) = sample_layer0(&world);
    assert!(Arc::ptr_eq(&mat0, &mat0_again));

    // Hot-reload under the SAME Handle without touching the Terrain3d component!
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, solid([64, 192, 48, 255]));
    let (c1, mat1) = sample_layer0(&world);
    assert!(!Arc::ptr_eq(&mat0, &mat1));
    assert!(
        c1[0] < 0.08 && c1[1] > 0.50 && c1[2] < 0.05,
        "hot-reloaded green albedo must replace cached white placeholder: {c1:?}"
    );
    let (_, mat1_again) = sample_layer0(&world);
    assert!(Arc::ptr_eq(&mat1, &mat1_again));

    // Unload the asset -> falls back to base_color (WHITE), then reload -> picks up new color!
    world.resource_mut::<Assets<ImageAsset>>().remove(handle);
    let (c_unloaded, mat_unloaded) = sample_layer0(&world);
    assert!(!Arc::ptr_eq(&mat1, &mat_unloaded));
    assert!((c_unloaded[0] - 1.0).abs() < 1.0e-5);

    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, solid([200, 60, 40, 255]));
    let (c_reloaded, mat_reloaded) = sample_layer0(&world);
    assert!(!Arc::ptr_eq(&mat_unloaded, &mat_reloaded));
    assert!(
        c_reloaded[0] > 0.55 && c_reloaded[1] < 0.08,
        "reloaded red albedo must invalidate unloaded cache: {c_reloaded:?}"
    );
}
