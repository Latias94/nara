#[cfg(feature = "shader-reflect")]
use crate::Material3dOptions;
use nara_asset::{
    Assets, allocate_anonymous_handle,
    model::{
        AlphaMode, Material3dDescriptor, MeshAsset, MeshAttributes, MeshMorphTarget, MorphDelta3d,
        SkeletonAsset, SkeletonJoint, VertexSkin,
    },
};
use nara_ecs::Schedule;
use nara_ecs::bevy_ecs::change_detection::{DetectChangesMut, MAX_CHANGE_AGE};
use nara_render_data_3d::{Lightmap3d, LightmapAtlas3d, MultiMesh3d, MultiMesh3dInstances};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use super::*;

#[path = "caster_summary.rs"]
mod caster_summary;

#[path = "rigid.rs"]
mod rigid;

#[path = "presentation.rs"]
mod presentation;

#[cfg(feature = "shader-reflect")]
#[path = "material_animation.rs"]
mod material_animation;

impl InstanceTable {
    fn authored_slot(&self, entity: Entity) -> Option<usize> {
        self.slots
            .get(&InstanceKey(entity, Variant::Authored, None))
            .copied()
    }
}

fn triangle(attributes: MeshAttributes) -> MeshAsset {
    MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        attributes,
    )
    .unwrap()
}

fn propagate(world: &mut World) {
    register_spatial(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(world);
}

struct Dirty {
    geometry: Vec<usize>,
    appearance: Vec<usize>,
}

impl Dirty {
    fn is_empty(&self) -> bool {
        self.geometry.is_empty() && self.appearance.is_empty()
    }

    #[track_caller]
    fn assert_slots(&self, geometry: &[usize], appearance: &[usize]) {
        assert_eq!(self.geometry, geometry, "geometry");
        assert_eq!(self.appearance, appearance, "appearance");
    }
}

fn refresh(table: &mut InstanceTable, world: &World) -> Dirty {
    table.begin_extraction();
    assert!(table.sync(world, &LodViews::default()));
    Dirty {
        geometry: std::mem::take(&mut table.dirty).into_iter().collect(),
        appearance: std::mem::take(&mut table.dirty_appearances),
    }
}

#[test]
fn removing_draws_repairs_dense_slots_and_preserves_extraction_order() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(Arc::new(triangle(MeshAttributes::default())));
    let [first, middle, last] = std::array::from_fn(|index| {
        world
            .spawn((
                mesh.clone(),
                Transform::from_translation(Vec3::X * index as f32),
            ))
            .id()
    });
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world).assert_slots(&[0, 1, 2], &[0, 1, 2]);
    assert!(!table.sync(&world, &LodViews::default()));
    assert!(refresh(&mut table, &world).is_empty());

    world.despawn(first);
    refresh(&mut table, &world).assert_slots(&[0], &[]);
    assert_eq!(table.authored_slot(last).unwrap(), 0);
    assert_eq!(table.authored_slot(middle).unwrap(), 1);
    let mut query = world.query::<(Entity, &Mesh3d)>();
    let query_order: Vec<_> = query.iter(&world).map(|(entity, _)| entity).collect();
    assert_eq!(
        table
            .order
            .iter()
            .map(|&slot| table.draws[slot].entity)
            .collect::<Vec<_>>(),
        query_order
    );

    world.entity_mut(last).insert(InheritedVisibility::HIDDEN);
    refresh(&mut table, &world).assert_slots(&[0], &[]);
    assert_eq!(table.authored_slot(middle).unwrap(), 0);
    world.entity_mut(last).insert(InheritedVisibility::VISIBLE);
    refresh(&mut table, &world).assert_slots(&[1], &[1]);
    world.get_mut::<Transform>(last).unwrap().scale = Vec3::ZERO;
    propagate(&mut world);
    assert!(refresh(&mut table, &world).is_empty());
    assert!(table.authored_slot(last).is_none());

    let world_id = table.world();
    let mut other = World::new();
    other.spawn(mesh);
    refresh(&mut table, &other).assert_slots(&[0], &[0]);
    assert_ne!(table.world(), world_id);
    assert_eq!(table.data.len(), 1);
    assert!(refresh(&mut table, &other).is_empty());
}

#[test]
fn bulk_material_replacement_reuses_slots_and_compacts_remaining_holes() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(Arc::new(triangle(MeshAttributes::default())));
    let mut spawn = |color: u32| {
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: nara_core::Color::rgb(color as f32 / 512.0, 0.0, 0.0),
            ..Default::default()
        })
        .unwrap();
        (
            mesh.clone(),
            StandardMaterial::from_asset(Arc::new(material)),
        )
    };
    let first: Vec<_> = world.spawn_batch((0..256).map(&mut spawn)).collect();
    let survivor = world.spawn(spawn(256)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    assert_eq!(table.materials.surfaces.len(), 257);
    let survivor_surface = table.materials.surfaces[256];
    for entity in first {
        assert!(world.despawn(entity));
    }
    world.spawn_batch((257..321).map(spawn));
    refresh(&mut table, &world);
    assert_eq!(table.materials.surfaces.len(), 65);
    assert_eq!(table.materials.entries.len(), 65);
    assert_eq!(table.materials.keys.len(), 65);
    assert!(table.materials.free.is_empty());
    assert!(table.materials.entries.iter().all(Option::is_some));
    let moved = table.draws[table.authored_slot(survivor).unwrap()].material;
    assert_eq!(moved, 64);
    assert_eq!(
        bytemuck::bytes_of(&table.materials.surfaces[moved]),
        bytemuck::bytes_of(&survivor_surface)
    );
    for (slot, draw) in table.draws.iter().enumerate() {
        let material = table.materials.get(draw.material);
        assert_eq!(draw.material, table.materials.keys[&material.key]);
        assert_eq!(draw.material, table.data[slot].surface_index as usize);
        assert!(Arc::ptr_eq(
            material.source.as_ref().unwrap(),
            world
                .get::<StandardMaterial>(draw.entity)
                .unwrap()
                .0
                .inline_asset()
                .unwrap()
        ));
    }
    assert!(refresh(&mut table, &world).is_empty());
}

#[test]
fn mesh_and_transform_edits_survive_the_change_detection_age_limit() {
    let mut world = World::new();
    let entity = world
        .spawn(Mesh3d::from_mesh(Arc::new(triangle(
            MeshAttributes::default(),
        ))))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);

    world.get_mut::<Transform>(entity).unwrap().translation = Vec3::X;
    propagate(&mut world);
    let now = world.read_change_tick();
    let edit_tick = Tick::new(now.get().wrapping_sub(MAX_CHANGE_AGE));
    let since = Tick::new(edit_tick.get().wrapping_sub(1));
    assert!(!edit_tick.is_newer_than(since, now));
    table.stamp = Some((world.id(), since));
    let replacement = Arc::new(triangle(MeshAttributes::default()));
    let mut mesh = world.get_mut::<Mesh3d>(entity).unwrap();
    mesh.0 = replacement.clone().into();
    mesh.set_last_changed(edit_tick);
    world
        .get_mut::<GlobalTransform>(entity)
        .unwrap()
        .set_last_changed(edit_tick);

    refresh(&mut table, &world).assert_slots(&[0], &[]);
    assert!(Arc::ptr_eq(&table.draws[0].mesh.0, &replacement));
    assert_eq!(Vec3::from(table.draws[0].transform.translation), Vec3::X);
    assert!(refresh(&mut table, &world).is_empty());
}

#[cfg(feature = "shader-reflect")]
#[derive(crate::material::MaterialParameters)]
struct Tint {
    #[material(id = "surface.tint")]
    value: f32,
}

#[test]
#[cfg(feature = "shader-reflect")]
fn material_residency_tracks_asset_revisions_uniforms_and_image_overrides() {
    use nara_pbr_shader::PsoAlphaMode;
    use nara_render_core::RenderImage2d;
    let mut world = World::new();
    let material = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<Material3dAsset>>();
    world
        .resource_mut::<Assets<Material3dAsset>>()
        .insert(material, Material3dAsset::default());
    let snapshot = |world: &World| {
        let asset = world
            .resource::<Assets<Material3dAsset>>()
            .get(material)
            .unwrap();
        StandardMaterial::from_asset(Arc::new(asset.clone()))
    };
    let standard = snapshot(&world);
    let mesh = Mesh3d::from_mesh(Arc::new(triangle(MeshAttributes::default())));
    let first = world.spawn((mesh.clone(), standard.clone())).id();
    let second = world.spawn((mesh, standard)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world).assert_slots(&[0, 1], &[0, 1]);
    assert_eq!(table.draws[0].material, table.draws[1].material);

    *world
        .resource_mut::<Assets<Material3dAsset>>()
        .get_mut(material)
        .unwrap() = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        ..Default::default()
    })
    .unwrap();
    let standard = snapshot(&world);
    world.entity_mut(second).insert(standard);
    refresh(&mut table, &world).assert_slots(&[1], &[]);
    assert!(table.materials.get(table.draws[0].material).alpha == PsoAlphaMode::Opaque);
    assert!(
        table.materials.get(table.draws[1].material).alpha
            == PsoAlphaMode::Blend(nara_asset::BlendMode::Premultiplied)
    );

    let image = RenderImage2d::allocate_handle().unwrap();
    let shader = ShaderMaterial3d::from_parameters(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(material_parameters.value); }",
        &Tint { value: 0.5 },
    ).unwrap();
    let standard = world.get::<StandardMaterial>(second).unwrap().clone();
    world.entity_mut(second).insert((
        standard
            .clone()
            .base_color_texture(nara_asset::TextureRef::render_target(image)),
        shader,
    ));
    assert!(refresh(&mut table, &world).is_empty());
    let initial_uniform = table
        .materials
        .get(table.draws[1].material)
        .custom
        .as_ref()
        .unwrap()
        .uniform_data()
        .cloned();
    world
        .get_mut::<ShaderMaterial3d>(second)
        .unwrap()
        .set_parameters(&Tint { value: 0.75 })
        .unwrap();
    assert!(refresh(&mut table, &world).is_empty());
    let retained = table.materials.get(table.draws[1].material);
    assert_ne!(
        retained.custom.as_ref().unwrap().uniform_data(),
        initial_uniform.as_ref()
    );
    assert_eq!(retained.images.targets().collect::<Vec<_>>(), [image]);
    world
        .entity_mut(second)
        .remove::<ShaderMaterial3d>()
        .insert(standard);
    assert!(refresh(&mut table, &world).is_empty());
    let retained = table.materials.get(table.draws[1].material);
    assert!(retained.custom.is_none() && retained.images.targets().next().is_none());

    let replacement = Arc::new(triangle(MeshAttributes::default()));
    world.get_mut::<Mesh3d>(first).unwrap().0 = replacement.clone().into();
    assert!(refresh(&mut table, &world).is_empty());
    assert!(Arc::ptr_eq(&table.draws[0].mesh.0, &replacement));
    assert!(refresh(&mut table, &world).is_empty());
}

#[test]
fn stationary_morphed_lods_keep_packed_flags_without_uploads() {
    use crate::{LodLevel3d, LodSettings3d, ShadowLodPolicy};
    let mut world = World::new();
    let mesh = Arc::new(
        triangle(MeshAttributes::default())
            .with_morph_targets(
                vec![MeshMorphTarget {
                    positions: Some(MorphDelta3d::Dense(vec![Vec3::Y; 3])),
                    ..Default::default()
                }],
                vec![0.5],
            )
            .unwrap(),
    );
    // Fixed shadow selections exercise the same draw commits without a camera.
    for index in 1..=3 {
        world.spawn((
            LodGroup3d {
                levels: [Some(1.), Some(2.), Some(3.), None]
                    .map(|max_distance| LodLevel3d {
                        mesh: mesh.clone().into(),
                        max_distance,
                        material: None,
                    })
                    .to_vec(),
                hysteresis: 0.,
            },
            LodSettings3d {
                shadow_lod: ShadowLodPolicy::FixedLevel { index },
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    let mut table = InstanceTable::default();
    refresh(&mut table, &world).assert_slots(&[0, 1, 2], &[0, 1, 2]);
    for _ in 0..3 {
        let mut levels: Vec<_> = table
            .data
            .iter()
            .map(|data| {
                assert_eq!(data.morph[2], 1);
                data.lod_debug_bits()
            })
            .collect();
        levels.sort_unstable();
        assert_eq!(levels, [1, 2, 3]);
        assert!(refresh(&mut table, &world).is_empty());
    }
}

#[test]
fn switching_impostor_at_the_same_surface_index_dirties_only_the_changed_frame() {
    let mut world = World::new();
    let entity = world
        .spawn(Mesh3d::from_mesh(Arc::new(triangle(
            MeshAttributes::default(),
        ))))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let slot = table.authored_slot(entity).unwrap();
    let initial = table.data[slot];
    let shader = nara_pbr_shader::builtin_octahedral_impostor_material().unwrap();
    world
        .entity_mut(entity)
        .insert(ShaderMaterial3d::from_cooked(&shader));
    refresh(&mut table, &world).assert_slots(&[slot], &[]);
    assert_eq!(table.data[slot].surface_index, initial.surface_index);
    assert_eq!(
        table.data[slot].flags ^ initial.flags,
        pod::DRAW_IS_IMPOSTOR
    );
    assert!(refresh(&mut table, &world).is_empty());
    world.entity_mut(entity).remove::<ShaderMaterial3d>();
    refresh(&mut table, &world).assert_slots(&[slot], &[]);
    assert_eq!(table.data[slot].flags, initial.flags);
    assert!(refresh(&mut table, &world).is_empty());
}

#[test]
fn joint_and_morph_value_edits_update_payloads_without_dirtying_draw_data() {
    let mut world = World::new();
    world.spawn(Mesh3d::from_mesh(Arc::new(triangle(
        MeshAttributes::default(),
    ))));
    let joint = world.spawn(Transform::default()).id();
    let source = world
        .spawn(MorphWeights3d {
            weights: vec![0.25],
        })
        .id();
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Joint".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .unwrap();
    let mesh = triangle(MeshAttributes {
        skin: Some(vec![
            VertexSkin {
                joints: [0; 4],
                weights: [1.0, 0.0, 0.0, 0.0]
            };
            3
        ]),
        ..Default::default()
    })
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![Vec3::Y; 3])),
            ..Default::default()
        }],
        vec![0.0],
    )
    .unwrap();
    let mesh = Arc::new(mesh);
    let released = Arc::downgrade(&mesh);
    let entity = world
        .spawn((
            Mesh3d::from_mesh(mesh),
            MeshSkin3d::new(Arc::new(skeleton), vec![joint]).unwrap(),
            ModelMorphWeights(source),
        ))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let slot = table.authored_slot(entity).unwrap();
    let initial_bounds = table.draws[slot].bounds.unwrap();
    assert!(refresh(&mut table, &world).is_empty());

    world.get_mut::<Transform>(joint).unwrap().translation.x = 2.0;
    propagate(&mut world);
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(
        table.joints[0],
        Mat4::from_translation(Vec3::X * 2.0).to_cols_array_2d()
    );
    assert!(table.draws[slot].bounds.unwrap().max().x > initial_bounds.max().x + 1.0);

    world.get_mut::<MorphWeights3d>(source).unwrap().weights[0] = 0.75;
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(
        table.morph.words[table.morph.weight_index(table.data[slot].morph[1])],
        0.75f32.to_bits()
    );
    assert!(table.draws[slot].bounds.unwrap().max().y > initial_bounds.max().y + 0.4);
    assert!(refresh(&mut table, &world).is_empty());
    world.despawn(joint);
    refresh(&mut table, &world).assert_slots(&[slot], &[]);
    assert_eq!(table.data[slot].skin_count, 0);
    assert!(released.upgrade().is_some());
    world.despawn(entity);
    assert!(refresh(&mut table, &world).is_empty());
    assert!(table.skin_joint_ranges.is_empty());
    assert!(released.upgrade().is_none());
}

#[test]
fn multi_mesh_shares_deformation_and_encloses_authored_and_deformed_bounds() {
    let mut world = World::new();
    let mesh = triangle(MeshAttributes {
        skin: Some(vec![
            VertexSkin {
                joints: [0; 4],
                weights: [1.0, 0.0, 0.0, 0.0],
            };
            3
        ]),
        ..Default::default()
    })
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![Vec3::X; 3])),
            ..Default::default()
        }],
        vec![1.0],
    )
    .unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<MeshAsset>>()
        .insert(handle, mesh);
    let host = Transform::from_xyz(10.0, -2.0, -4.0);
    let joint_offset = 2.0 * Vec3::Y;
    let joint = world
        .spawn(host.with_translation(host.translation + joint_offset))
        .id();
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Joint".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .unwrap();
    let authored_corner = Vec3::splat(-4.0);
    let records = [
        MultiMesh3dInstance {
            bounds: Aabb3d::new(authored_corner, Vec3::splat(-2.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(3.0 * Vec3::X),
            bounds: Aabb3d::new(Vec3::ZERO, Vec3::splat(0.25)),
            ..Default::default()
        },
    ];
    let instances = MultiMesh3dInstances::new(records.to_vec()).unwrap();
    let owner = world
        .spawn((
            MultiMesh3d::new(handle, instances),
            host,
            MeshSkin3d::new(Arc::new(skeleton), vec![joint]).unwrap(),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world).assert_slots(&[0, 1], &[0, 1]);
    assert_eq!(
        table.joints,
        [Mat4::from_translation(joint_offset).to_cols_array_2d()]
    );
    for slot in 0..records.len() {
        let data = table.data[slot];
        assert_eq!((data.skin_offset, data.skin_count), (0, 1));
        assert_eq!(data.morph, table.data[0].morph);
        assert_eq!(data.morph[2], 1);
        let draw = &table.draws[slot];
        let bounds = draw.bounds.unwrap();
        assert!(
            bounds.contains(
                draw.transform
                    .transform_point3(2.0 * Vec3::X + joint_offset)
            )
        );
    }
    assert!(
        table.draws[0]
            .bounds
            .unwrap()
            .contains(host.translation + authored_corner)
    );
    assert!(
        !table.draws[1]
            .bounds
            .unwrap()
            .contains(host.translation + authored_corner)
    );

    let unpadded = table.draws[0].bounds.unwrap();
    let padding = 0.25;
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .displacement_margin = padding;
    refresh(&mut table, &world);
    let padded = table.draws[0].bounds.unwrap();
    assert!(
        padded
            .min()
            .abs_diff_eq(unpadded.min() - Vec3::splat(padding), 2e-6)
    );
    assert!(
        padded
            .max()
            .abs_diff_eq(unpadded.max() + Vec3::splat(padding), 2e-6)
    );

    let updated = MultiMesh3dInstance {
        custom: Vec4::new(-0.0, 0.0, 0.0, 0.0),
        ..records[1]
    };
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(1, &[updated])
        .unwrap();
    refresh(&mut table, &world).assert_slots(&[], &[1]);
    assert_eq!(table.appearances[1].custom, [0x8000_0000, 0, 0, 0]);
    assert_eq!(table.extracted, 0);
    assert_eq!(table.multi.work.appearance_only_slots, 1);
    assert_eq!(table.multi.work.visited_bounds, 0);
}

#[test]
fn multi_mesh_uploads_changes_to_the_sub_ulp_translation() {
    let mut world = World::new();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::Y, Vec3::Z],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    world
        .get_resource_or_init::<Assets<MeshAsset>>()
        .insert(handle, mesh);
    let record = |local| MultiMesh3dInstance {
        transform: Affine3A::from_translation(local),
        ..Default::default()
    };
    let base = Vec3::X * 67_108_864.0;
    let local = Vec3::new(0.25, 0.0, -4.0);
    let host = Transform {
        translation: base,
        scale: Vec3::new(2.0, 1.0, 1.0),
        ..Default::default()
    };
    let owner = world
        .spawn((
            MultiMesh3d::new(
                handle,
                MultiMesh3dInstances::new(vec![record(local)]).unwrap(),
            ),
            host,
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    let relative = |data: DrawData| {
        (Vec3::from_array(data.world_from_local_rows.map(|row| row[3])) - base)
            + data.translation_low()
    };
    refresh(&mut table, &world).assert_slots(&[0], &[0]);
    assert_eq!(relative(table.data[0]), Vec3::new(0.5, 0.0, -4.0));
    let bounds = table.draws[0].bounds.unwrap();
    assert!(bounds.min().x <= base.x && bounds.max().x > base.x);
    let rounded = table.draws[0].transform;
    assert!(refresh(&mut table, &world).is_empty());

    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(0, &[record(local + 0.125 * Vec3::X)])
        .unwrap();
    refresh(&mut table, &world).assert_slots(&[0], &[]);
    assert_eq!(table.draws[0].transform, rounded);
    assert_eq!(relative(table.data[0]), Vec3::new(0.75, 0.0, -4.0));
}

#[test]
#[cfg(feature = "shader-reflect")]
fn vertex_padding_expands_the_world_aabb_and_does_not_accumulate() {
    const HOOK: &str = r#"
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(vec3f(0.25), input.world_normal, input.world_tangent);
}
"#;
    let mut world = World::new();
    let translation = Vec3::new(5.0, -2.0, 4.0);
    let entity = world
        .spawn((
            Mesh3d::from_mesh(Arc::new(triangle(MeshAttributes::default()))),
            Transform::from_translation(translation),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let base = table.draws[0].bounds.unwrap();
    for amount in [0.25, 2.0, 0.0] {
        world.entity_mut(entity).insert(
            ShaderMaterial3d::from_wgsl_with_options(
                HOOK,
                Material3dOptions {
                    vertex_bounds_padding: amount,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        refresh(&mut table, &world);
        let expanded = table.draws[0].bounds.unwrap();
        assert_eq!(expanded.min(), base.min() - Vec3::splat(amount));
        assert_eq!(expanded.max(), base.max() + Vec3::splat(amount));
        assert_eq!(table.draws[0].center, base.center());
    }
}

#[test]
fn vertex_padding_is_conservative_at_fifty_million_meters() {
    let center = Vec3::new(5.0e7, -5.0e7, 5.0e7);
    let base = Aabb3d::new(center, center).unwrap();
    let padded = pad_vertex_bounds(base, 1.0).unwrap();
    assert_eq!(
        padded.min().to_array(),
        center.to_array().map(f32::next_down)
    );
    assert_eq!(padded.max().to_array(), center.to_array().map(f32::next_up));
}

fn grove(count: usize) -> MultiMesh3d {
    MultiMesh3d::from_mesh(
        triangle(MeshAttributes::default()),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); count]).unwrap(),
    )
}

#[test]
fn static_grove_reuses_order_and_extracts_only_the_changed_ordinal() {
    let mut world = World::new();
    let owner = world.spawn(grove(2048)).id();
    let mut table = InstanceTable::default();
    assert_eq!(refresh(&mut table, &world).geometry.len(), 2048);
    assert_eq!(table.extracted, 2048);
    let order = table.order.clone();
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.extracted, 0);
    let edit = MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::X),
        ..Default::default()
    };
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(1357, &[edit])
        .unwrap();
    refresh(&mut table, &world).assert_slots(&[order[1357]], &[]);
    assert_eq!(table.extracted, 1);
    assert_eq!(table.order, order);
    assert_eq!(table.draws[order[1357]].transform, edit.transform);
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.extracted, 0);
    world.get_mut::<MultiMesh3d>(owner).unwrap().visible_count = Some(100);
    refresh(&mut table, &world);
    assert_eq!(table.draws.len(), 100);
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(1023, &[edit])
        .unwrap();
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.extracted, 0);
    world.get_mut::<MultiMesh3d>(owner).unwrap().visible_count = None;
    refresh(&mut table, &world);
    assert_eq!(table.draws[table.order[1023]].transform, edit.transform);
}

#[test]
fn grove_host_changes_and_dense_slot_swaps_invalidate_cached_ranges() {
    let mut world = World::new();
    let first = world.spawn(grove(4)).id();
    let owner = world.spawn(grove(8)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    world.entity_mut(first).insert(InheritedVisibility::HIDDEN);
    refresh(&mut table, &world);
    assert_eq!(table.draws.len(), 8);
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.extracted, 0);
    for (ordinal, &slot) in table.order.iter().enumerate() {
        assert_eq!(table.draws[slot].instance_ordinal(), Some(ordinal));
    }
    world.entity_mut(first).insert(InheritedVisibility::VISIBLE);
    refresh(&mut table, &world);
    assert_eq!(table.draws.len(), 12);
    world.get_mut::<Transform>(owner).unwrap().translation = Vec3::Y;
    propagate(&mut world);
    refresh(&mut table, &world);
    assert_eq!(table.extracted, 8);
    let material = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            double_sided: true,
            ..Default::default()
        })
        .unwrap(),
    );
    world.entity_mut(owner).insert((
        StandardMaterial::from_asset(material.clone()),
        NotShadowCaster,
        NotShadowReceiver,
        NotDecalReceiver,
        Lightmap3d::new(LightmapAtlas3d::default(), 0),
    ));
    refresh(&mut table, &world);
    for (slot, draw) in table
        .draws
        .iter()
        .enumerate()
        .filter(|(_, d)| d.entity == owner)
    {
        assert_eq!(Vec3::from(draw.transform.translation), Vec3::Y);
        assert!(draw.no_shadow_caster && draw.no_decal_receiver && draw.double_sided);
        assert_ne!(table.data[slot].flags & NO_SHADOW_RECEIVER, 0);
        assert!(Arc::ptr_eq(
            table.materials.get(draw.material).source.as_ref().unwrap(),
            &material
        ));
        assert_eq!(draw.lightmap.as_ref().unwrap().intensity, 1.);
    }
    world.get_mut::<Lightmap3d>(owner).unwrap().intensity = 2.;
    world
        .entity_mut(owner)
        .remove::<(NotShadowCaster, NotShadowReceiver, NotDecalReceiver)>();
    refresh(&mut table, &world);
    for draw in table.draws.iter().filter(|d| d.entity == owner) {
        assert!(!draw.no_shadow_caster && !draw.no_decal_receiver);
        assert_eq!(draw.lightmap.as_ref().unwrap().intensity, 2.);
    }
    let mut teleport = nara_app::SpatialDiscontinuity::default();
    teleport.bump();
    world.entity_mut(owner).insert(teleport);
    let mut multi = world.get_mut::<MultiMesh3d>(owner).unwrap();
    multi.reset_motion_history();
    multi.lods.push(nara_render_data_3d::MultiMeshLod3d {
        material: None,
        mesh: nara_asset::AssetSlot::inline(triangle(MeshAttributes::default())),
        min_distance: 20.,
        max_screen_fraction: None,
    });
    refresh(&mut table, &world);
    assert_eq!(table.multi_lods(owner).count(), 1);
    for draw in table.draws.iter().filter(|d| d.entity == owner) {
        assert_eq!(draw.teleport_generation, 1);
        assert_eq!(draw.multi.unwrap().history, (8, 8, 1));
    }
    world.despawn(owner);
    refresh(&mut table, &world);
    assert_eq!(table.multi_lods(owner).count(), 0);
    assert_eq!(table.draws.len(), 4);
    assert!(table.draws.iter().all(|draw| draw.entity == first));
}

#[test]
fn static_mesh_tables_check_membership_ticks_origin_and_asset_replacement() {
    let mut world = World::new();
    let handle = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<MeshAsset>>()
        .insert(handle, triangle(MeshAttributes::default()));
    let ids: Vec<_> = world
        .spawn_batch((0..1024).map(|_| Mesh3d::handle(handle)))
        .collect();
    let entity = ids[42];
    let mut table = InstanceTable::default();
    propagate(&mut world);
    refresh(&mut table, &world);
    world.increment_change_tick();
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.extracted, 0);
    world.get_mut::<Transform>(entity).unwrap().translation = Vec3::Z;
    propagate(&mut world);
    refresh(&mut table, &world).assert_slots(&[42], &[]);
    world.entity_mut(entity).insert(InheritedVisibility::HIDDEN);
    refresh(&mut table, &world);
    assert!(table.authored_slot(entity).is_none());
    world
        .entity_mut(entity)
        .insert(InheritedVisibility::VISIBLE);
    refresh(&mut table, &world);
    assert!(table.authored_slot(entity).is_some());
    world
        .entity_mut(entity)
        .insert((StandardMaterial::default(), NotShadowCaster));
    refresh(&mut table, &world);
    let draw = &table.draws[table.authored_slot(entity).unwrap()];
    assert!(draw.no_shadow_caster && table.materials.get(draw.material).source.is_some());
    world
        .entity_mut(entity)
        .remove::<(NotShadowCaster, StandardMaterial)>();
    refresh(&mut table, &world);
    let draw = &table.draws[table.authored_slot(entity).unwrap()];
    assert!(!draw.no_shadow_caster && table.materials.get(draw.material).source.is_none());
    let before = draw.mesh.clone();
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(handle, triangle(MeshAttributes::default()));
    refresh(&mut table, &world);
    assert!(table.draws.iter().all(|d| d.mesh != before));
    let replacement = Arc::new(triangle(MeshAttributes::default()));
    world.get_mut::<Mesh3d>(entity).unwrap().0 = replacement.clone().into();
    refresh(&mut table, &world);
    assert!(Arc::ptr_eq(
        &table.draws[table.authored_slot(entity).unwrap()].mesh.0,
        &replacement
    ));
    world.increment_change_tick();
    refresh(&mut table, &world);
    world.insert_resource(nara_scene::spatial::WorldOriginOffset3d::default());
    refresh(&mut table, &world);
    assert_eq!(table.extracted, 1024);
    world.despawn(entity);
    let other = world.spawn(Mesh3d::handle(handle)).id();
    refresh(&mut table, &world);
    assert!(table.authored_slot(entity).is_none());
    assert!(table.authored_slot(other).is_some());
}

#[test]
fn dynamic_table_does_not_invalidate_other_static_tables() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    world.spawn_batch((0..2048).map(|_| mesh.clone()));
    let actor = world.spawn((mesh, MaterialInstanceData3d(Vec4::ONE))).id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    world.get_mut::<MaterialInstanceData3d>(actor).unwrap().0 = Vec4::ZERO;
    let slot = table.authored_slot(actor).unwrap();
    refresh(&mut table, &world).assert_slots(&[], &[slot]);
    assert_eq!(table.extracted, 1);
}

fn assert_static_parity(world: &World, table: &InstanceTable) {
    let mut reference = InstanceTable::default();
    refresh(&mut reference, world);
    assert_eq!(reference.order.len(), table.order.len());
    for (i, (&actual, &expected)) in table.order.iter().zip(&reference.order).enumerate() {
        let a = &table.draws[actual];
        let b = &reference.draws[expected];
        assert_eq!(a.order, i);
        assert_eq!(a.entity, b.entity);
        assert!(a.mesh == b.mesh && a.layers == b.layers);
        assert_eq!(a.bounds, b.bounds);
        assert_eq!(a.no_shadow_caster, b.no_shadow_caster);
        assert_eq!(a.teleport_generation, b.teleport_generation);
        assert_eq!(
            bytemuck::bytes_of(&table.data[actual]),
            bytemuck::bytes_of(&reference.data[expected])
        );
    }
}

#[test]
fn static_mesh_same_table_sparse_rows_and_swap_removal() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let ids: Vec<_> = world
        .spawn_batch((0..50_000).map(|_| mesh.clone()))
        .collect();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, ids.len());
    for row in [0, 25_000, 49_999] {
        world.get_mut::<Transform>(ids[row]).unwrap().translation = Vec3::Y;
        propagate(&mut world);
        refresh(&mut table, &world).assert_slots(&[row], &[]);
        assert_eq!(table.mesh_calls, 1);
        assert_static_parity(&world, &table);
    }
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.mesh_calls, 0);
    for visibility in [InheritedVisibility::HIDDEN, InheritedVisibility::VISIBLE] {
        world.increment_change_tick();
        world.entity_mut(ids[2]).insert(visibility);
        world.entity_mut(ids[49_990]).insert(visibility);
        refresh(&mut table, &world);
        assert_eq!(table.mesh_calls, if visibility.get() { 2 } else { 0 });
        assert_static_parity(&world, &table);
    }
    world.despawn(ids[5]);
    world.spawn(mesh.clone());
    propagate(&mut world);
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 50_000);
    assert_static_parity(&world, &table);
    world.despawn(ids[7]);
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 49_999);
    assert_static_parity(&world, &table);
}

#[test]
#[cfg(feature = "shader-reflect")]
fn static_mesh_parent_propagation_and_custom_material_fallback() {
    use nara_scene::spatial::ChildOf;
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let parents: Vec<_> = world.spawn_batch([Transform::default(); 2]).collect();
    let ids = parents
        .iter()
        .map(|&parent| world.spawn((mesh.clone(), ChildOf(parent))).id())
        .collect::<Vec<_>>();
    let mut table = InstanceTable::default();
    propagate(&mut world);
    refresh(&mut table, &world);
    world.get_mut::<Transform>(parents[1]).unwrap().translation = Vec3::X;
    propagate(&mut world);
    refresh(&mut table, &world).assert_slots(&[1], &[]);
    assert_eq!(table.mesh_calls, 1);
    assert_eq!(table.draws[1].transform.translation, Vec3::X.into());
    let shader = |value| {
        ShaderMaterial3d::from_parameters("fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(material_parameters.value); }", &Tint { value }).unwrap()
    };
    for id in &ids {
        world.entity_mut(*id).insert(shader(0.2));
    }
    refresh(&mut table, &world);
    let changed = shader(0.7);
    world.entity_mut(ids[0]).insert(changed.clone());
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 2);
    let slot = table.authored_slot(ids[0]).unwrap();
    let material = table.materials.get(table.draws[slot].material);
    assert_eq!(
        material.custom.as_ref().unwrap().uniform_data(),
        changed.uniform_data()
    );
}

#[test]
fn static_mesh_optional_columns_refresh_only_their_union() {
    use nara_app::SpatialDiscontinuity;
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let material = StandardMaterial::default();
    let ids: Vec<_> = world
        .spawn_batch((0..32).map(|_| {
            (
                mesh.clone(),
                material.clone(),
                RenderLayers::DEFAULT,
                Outline3d::VISIBLE,
                SpatialDiscontinuity::default(),
            )
        }))
        .collect();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    world
        .get_mut::<SpatialDiscontinuity>(ids[3])
        .unwrap()
        .bump();
    world.entity_mut(ids[3]).insert(RenderLayers::layer(4));
    world.entity_mut(ids[6]).insert(Outline3d::OCCLUDED);
    world.entity_mut(ids[9]).insert(StandardMaterial::default());
    world
        .entity_mut(ids[13])
        .insert(Mesh3d::from_mesh(triangle(MeshAttributes::default())));
    world.increment_change_tick();
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 4);
    assert_static_parity(&world, &table);
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 0);
    world
        .entity_mut(ids[3])
        .insert((NotShadowCaster, NotShadowReceiver));
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, ids.len());
    assert!(table.draws[table.authored_slot(ids[3]).unwrap()].no_shadow_caster);
    assert_ne!(
        table.data[table.authored_slot(ids[3]).unwrap()].flags & NO_SHADOW_RECEIVER,
        0
    );
}

#[test]
fn static_mesh_tracks_catalogue_remaps_publication_and_store_edits_without_ecs_ticks() {
    use nara_asset::{AssetEvents, AssetProductRef};
    let mut world = World::new();
    let product = AssetProductRef::primary("0193f601-2100-7000-8000-000000000010".parse().unwrap());
    let mut first = AssetServer::new();
    let mut second = AssetServer::new();
    let a = first.reserve_product::<MeshAsset>(product).unwrap();
    let b = second.reserve_product::<MeshAsset>(product).unwrap();
    let mut store = Assets::<MeshAsset>::default();
    let mut states = AssetStates::new();
    let mut events = AssetEvents::default();
    for handle in [a, b] {
        store
            .commit_loaded(
                handle,
                triangle(MeshAttributes::default()),
                &mut states,
                &mut events,
            )
            .unwrap();
    }
    world.insert_resource(store);
    world.insert_resource(first);
    world.insert_resource(states);
    let actor = world.spawn(Mesh3d(product.into())).id();
    world.spawn(Mesh3d::from_mesh(triangle(MeshAttributes::default())));
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let mesh = |table: &InstanceTable| {
        table.draws[table.authored_slot(actor).unwrap()]
            .mesh
            .clone()
    };
    let before = mesh(&table);
    world.increment_change_tick();
    world.resource_mut::<AssetServer>().dependency_graph_mut();
    world.resource_mut::<AssetStates>().set_changed();
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 0);
    world.insert_resource(second);
    refresh(&mut table, &world);
    assert!(mesh(&table) != before);
    let mapped = mesh(&table);
    world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
        world
            .resource_mut::<Assets<MeshAsset>>()
            .bypass_change_detection()
            .commit_loaded(
                b,
                triangle(MeshAttributes::default()),
                states.bypass_change_detection(),
                &mut events,
            )
            .unwrap();
    });
    refresh(&mut table, &world);
    assert!(mesh(&table) != mapped);
    // Remove just the publication while leaving the resident mesh untouched.
    let mut removed = AssetStates::new();
    Assets::<MeshAsset>::default()
        .remove_with_state(b, &mut removed, &mut AssetEvents::default())
        .unwrap();
    world.insert_resource(removed);
    refresh(&mut table, &world);
    assert!(table.authored_slot(actor).is_none());
    world.remove_resource::<AssetStates>();
    refresh(&mut table, &world);
    assert!(table.authored_slot(actor).is_some());
}

#[cfg(feature = "shader-reflect")]
#[test]
fn detail_tier_warnings_survive_empty_sync_and_skip_singular_draws() {
    use nara_asset::TextureRef;
    use nara_pbr_shader::DetailLayerIssue;

    let mut world = World::new();
    let mut table = InstanceTable::default();
    for tier in [MaterialLayoutTier::LeanPbr, MaterialLayoutTier::UnlitCustom] {
        let shader = ShaderMaterial3d::from_wgsl_with_options(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
            Material3dOptions { tier, ..Default::default() }
        ).unwrap();
        let actor = world
            .spawn((
                Mesh3d::from_mesh(triangle(MeshAttributes::default())),
                Transform {
                    scale: Vec3::ZERO,
                    ..Default::default()
                },
                DetailLayer3d {
                    albedo: Some(TextureRef::product(
                        nara_asset::AssetProductRef::from_bytes([8; 32]).unwrap(),
                    )),
                    ..Default::default()
                },
                shader,
            ))
            .id();
        let issue = DetailLayerIssue::UnsupportedTier(tier);
        propagate(&mut world);
        refresh(&mut table, &world);
        assert!(table.draws.is_empty());
        assert!(!table.materials.reported.contains(&issue));
        for _ in 0..2 {
            world.entity_mut(actor).insert(Transform::default());
            propagate(&mut world);
            refresh(&mut table, &world);
            let material = table.materials.get(table.draws[0].material);
            assert_eq!(material.tier(), tier);
            assert!(!material.images.has_detail());
            assert!(table.materials.reported.contains(&issue));
            world.get_mut::<Transform>(actor).unwrap().scale = Vec3::ZERO;
            propagate(&mut world);
            refresh(&mut table, &world);
            assert!(table.draws.is_empty());
            assert!(table.materials.reported.contains(&issue));
        }
        assert_eq!(
            issue.warning().code.as_deref(),
            Some("render3d.material.detail_requires_full_pbr")
        );
        assert!(issue.warning().message.contains(&format!("{tier:?}")));
        world.despawn(actor);
    }
    assert_eq!(table.materials.reported.len(), 2);
    refresh(&mut table, &World::new());
    assert!(table.materials.reported.is_empty());
}

#[test]
fn detail_render_target_warnings_name_only_active_fields_once() {
    use nara_asset::TextureRef;
    use nara_pbr_shader::DetailLayerIssue;
    let mut world = World::new();
    let mut table = InstanceTable::default();
    let target = TextureRef::RenderTarget(nara_asset::RenderImage2d::allocate_handle().unwrap());
    let layer = DetailLayer3d {
        albedo: Some(target.clone()),
        normal: Some(target.clone()),
        roughness: Some(target.clone()),
        mask: Some(target),
        normal_strength: 0.0,
        ..Default::default()
    };
    for _ in 0..2 {
        world.spawn((
            Mesh3d::from_mesh(triangle(MeshAttributes::default())),
            layer.clone(),
        ));
        propagate(&mut world);
        refresh(&mut table, &world);
        assert!(
            !table
                .materials
                .get(table.draws[0].material)
                .images
                .has_detail()
        );
        assert_eq!(table.materials.reported.len(), 3);
        for field in ["albedo", "roughness", "mask"] {
            let issue = DetailLayerIssue::ScalarAtlasRenderTarget(field);
            assert!(table.materials.reported.contains(&issue));
            assert!(
                issue
                    .warning()
                    .message
                    .contains(&format!("DetailLayer3d.{field}"))
            );
            assert_eq!(
                issue.warning().code.as_deref(),
                Some("render3d.material.detail_render_target")
            );
        }
    }
}

#[test]
fn detail_image_residency_splits_and_rejoins_shared_stock_surfaces() {
    use nara_asset::TextureRef;
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    let mut world = World::new();
    world.init_resource::<Assets<ImageAsset>>();
    let handle = allocate_anonymous_handle::<ImageAsset>().unwrap();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let base = StandardMaterial::from_asset(Arc::new(Material3dAsset::default()));
    let plain = world.spawn((mesh.clone(), base.clone())).id();
    let actor = world
        .spawn((
            mesh,
            base,
            DetailLayer3d {
                albedo: Some(TextureRef::handle(handle)),
                ..Default::default()
            },
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    let slot =
        |table: &InstanceTable, entity| table.draws[table.authored_slot(entity).unwrap()].material;
    refresh(&mut table, &world);
    assert_eq!(slot(&table, plain), slot(&table, actor));
    world.increment_change_tick();
    for value in [80, 170] {
        world.resource_mut::<Assets<ImageAsset>>().insert(
            handle,
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![value; 4],
            )
            .unwrap(),
        );
        refresh(&mut table, &world);
        let material = table.materials.get(slot(&table, actor));
        assert_eq!(material.tier(), MaterialLayoutTier::FullPbr);
        assert_eq!(
            material.images.slots[15].image.as_ref().unwrap().pixels()[0],
            value
        );
        assert_eq!(
            table.materials.get(slot(&table, plain)).tier(),
            MaterialLayoutTier::LeanPbr
        );
        world.increment_change_tick();
    }
    world.resource_mut::<Assets<ImageAsset>>().remove(handle);
    refresh(&mut table, &world);
    assert_eq!(slot(&table, plain), slot(&table, actor));
    assert_eq!(table.materials.surfaces.len(), 1);
}

#[test]
fn static_mesh_image_refresh_only_invalidates_shadow_coverage_and_survives_tick_wrap() {
    use nara_asset::{
        AssetProductRef, TextureRef,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    let mut world = World::new();
    let product = AssetProductRef::primary("0193f601-2100-7000-8000-000000000011".parse().unwrap());
    let mut first = AssetServer::new();
    let mut second = AssetServer::new();
    let a = first.reserve_product::<ImageAsset>(product).unwrap();
    let b = second.reserve_product::<ImageAsset>(product).unwrap();
    let opaque = allocate_anonymous_handle::<ImageAsset>().unwrap();
    let pixel = |v| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![v; 4],
        )
        .unwrap()
    };
    for h in [a, b, opaque] {
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(h, pixel(255));
    }
    world.insert_resource(first);
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    world.spawn((
        mesh.clone(),
        StandardMaterial::default().base_color_texture(TextureRef::handle(opaque)),
    ));
    let actor = world
        .spawn((
            mesh,
            StandardMaterial::default()
                .alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
                .base_color_texture(TextureRef::product(product)),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let old = table.caster_revision;
    world.increment_change_tick();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .bypass_change_detection()
        .insert(opaque, pixel(90));
    refresh(&mut table, &world);
    assert_eq!(old, table.caster_revision);
    assert_eq!(table.mesh_calls, 0);
    // A remap to identical pixels must still update the captured handle after tick wrap.
    *world
        .resource_mut::<AssetServer>()
        .bypass_change_detection() = second;
    table.stamp = Some((world.id(), Tick::new(u32::MAX - 1)));
    refresh(&mut table, &world);
    assert_ne!(old, table.caster_revision);
    let old = table.caster_revision;
    world
        .resource_mut::<Assets<ImageAsset>>()
        .bypass_change_detection()
        .remove(b);
    refresh(&mut table, &world);
    assert_ne!(old, table.caster_revision);
    assert_eq!(table.mesh_calls, 0);
    world.entity_mut(actor).insert(NotShadowCaster);
    refresh(&mut table, &world);
    let old = table.caster_revision;
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(b, pixel(50));
    refresh(&mut table, &world);
    assert_eq!(old, table.caster_revision);

    world.entity_mut(actor).remove::<NotShadowCaster>();
    for alpha_mode in [
        AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        AlphaMode::Opaque,
    ] {
        let asset = Material3dAsset::new(Material3dDescriptor {
            alpha_mode,
            transmission_factor: 1.0,
            transmission_texture: Some(TextureRef::handle(b).into()),
            ..Default::default()
        })
        .unwrap();
        world
            .entity_mut(actor)
            .insert(StandardMaterial::from_asset(Arc::new(asset)));
        refresh(&mut table, &world);
        let casts = alpha_mode == AlphaMode::Opaque;
        world.increment_change_tick();
        refresh(&mut table, &world);
        let revision = table.caster_revision;
        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(b, pixel(if casts { 70 } else { 60 }));
        refresh(&mut table, &world);
        assert_eq!(table.mesh_calls, 0);
        assert_eq!(table.caster_revision != revision, casts);
    }
}

#[test]
fn multi_mesh_3d_sparse_and_consecutive_edits_extract_only_dirty_slots() {
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};

    const COUNT: usize = 50_000;
    let mut world = World::new();
    let mesh = Arc::new(triangle(MeshAttributes::default()));
    let records: Vec<_> = (0..COUNT)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(i as f32, 0.0, 0.0)),
            ..Default::default()
        })
        .collect();
    let entity = world
        .spawn((
            MultiMesh3d::new(mesh, MultiMesh3dInstances::new(records).unwrap()),
            Transform::IDENTITY,
        ))
        .id();
    propagate(&mut world);

    let mut table = InstanceTable::default();
    let initial_dirty = refresh(&mut table, &world);
    assert_eq!(table.extracted, COUNT);
    assert_eq!(initial_dirty.geometry.len(), COUNT);
    assert_eq!(initial_dirty.appearance.len(), COUNT);
    assert_eq!(table.order.len(), COUNT);

    // Idle frame extracts zero instances.
    let idle_dirty = refresh(&mut table, &world);
    assert_eq!(table.extracted, 0);
    assert!(idle_dirty.is_empty());

    // Two consecutive set_range edits at head (0) and tail (COUNT - 1) must extract only 2 slots.
    {
        let mut multi = world.get_mut::<MultiMesh3d>(entity).unwrap();
        multi
            .instances
            .set_range(
                0,
                &[MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(-10.0, 2.0, 0.0)),
                    ..Default::default()
                }],
            )
            .unwrap();
        multi
            .instances
            .set_range(
                COUNT - 1,
                &[MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(99_999.0, 5.0, 0.0)),
                    ..Default::default()
                }],
            )
            .unwrap();
    }
    let head_tail_dirty = refresh(&mut table, &world);
    assert_eq!(
        table.extracted, 2,
        "head+tail consecutive set_range edits must extract exactly 2 of 50,000 instances"
    );
    assert_eq!(head_tail_dirty.geometry.len(), 2);
    assert!(head_tail_dirty.appearance.is_empty());
    assert_eq!(table.order.len(), COUNT);
    assert_eq!(
        table.data[table.order[0]].world_from_local_rows[0][3],
        -10.0
    );
    assert_eq!(
        table.data[table.order[25_000]].world_from_local_rows[0][3],
        25_000.0
    );
    assert_eq!(
        table.data[table.order[COUNT - 1]].world_from_local_rows[0][3],
        99_999.0
    );

    // Two interior edits also extract exactly 2 slots and preserve surrounding slots.
    {
        let mut multi = world.get_mut::<MultiMesh3d>(entity).unwrap();
        multi
            .instances
            .set_range(
                1_000,
                &[MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(1_000.5, 1.0, 0.0)),
                    ..Default::default()
                }],
            )
            .unwrap();
        multi
            .instances
            .set_range(
                40_000,
                &[MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(40_000.5, 3.0, 0.0)),
                    ..Default::default()
                }],
            )
            .unwrap();
    }
    let interior_dirty = refresh(&mut table, &world);
    assert_eq!(table.extracted, 2);
    assert_eq!(interior_dirty.geometry.len(), 2);
    assert!(interior_dirty.appearance.is_empty());
    assert_eq!(
        table.data[table.order[1_000]].world_from_local_rows[0][3],
        1_000.5
    );
    assert_eq!(
        table.data[table.order[40_000]].world_from_local_rows[0][3],
        40_000.5
    );

    // 16 dispersed single-slot edits extract exactly 16 slots.
    {
        let mut multi = world.get_mut::<MultiMesh3d>(entity).unwrap();
        for step in 0..16 {
            let idx = step * 3_000 + 7;
            multi
                .instances
                .set_range(
                    idx,
                    &[MultiMesh3dInstance {
                        transform: Affine3A::from_translation(Vec3::new(
                            idx as f32 + 0.25,
                            0.0,
                            0.0,
                        )),
                        ..Default::default()
                    }],
                )
                .unwrap();
        }
    }
    let dispersed_dirty = refresh(&mut table, &world);
    assert_eq!(table.extracted, 16);
    assert_eq!(dispersed_dirty.geometry.len(), 16);
    assert!(dispersed_dirty.appearance.is_empty());
}

#[test]
#[cfg(feature = "shader-reflect")]
fn static_mesh_custom_parameter_and_instance_changes_refresh_only_dirty_rows() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let source = "fn lighting_custom(input: LightingCustomInput) -> vec3f {
        return vec3f(material_parameters.value);
    }";
    let shader = ShaderMaterial3d::from_parameters(source, &Tint { value: 0.25 }).unwrap();
    let ids: Vec<_> = world
        .spawn_batch((0..64).map(|_| {
            (
                mesh.clone(),
                shader.clone(),
                MaterialInstanceData3d(Vec4::ONE),
            )
        }))
        .collect();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 64);
    world.increment_change_tick();
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.mesh_calls, 0);
    world
        .get_mut::<ShaderMaterial3d>(ids[3])
        .unwrap()
        .set_parameters(&Tint { value: 0.8 })
        .unwrap();
    world.get_mut::<MaterialInstanceData3d>(ids[4]).unwrap().0 = Vec4::ZERO;
    world.increment_change_tick();
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 2);
    assert_eq!(table.appearances[4].custom, [0; 4]);
    assert_eq!(
        table
            .materials
            .get(table.draws[3].material)
            .custom
            .as_ref()
            .unwrap()
            .uniform_data(),
        world
            .get::<ShaderMaterial3d>(ids[3])
            .unwrap()
            .uniform_data()
    );
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.mesh_calls, 0);
}

#[test]
fn shadow_proxy_resolves_publications_and_invalidates_cached_hosts() {
    let mut world = World::new();
    let handle = allocate_anonymous_handle().unwrap();
    let host = world.spawn(grove(3).with_shadow_proxy(handle)).id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    assert!(table.shadow_proxy(host).is_none());
    for _ in 0..2 {
        let before = table.caster_revision;
        world
            .get_resource_or_init::<Assets<MeshAsset>>()
            .insert(handle, triangle(MeshAttributes::default()));
        refresh(&mut table, &world);
        assert!(table.shadow_proxy(host).is_some());
        assert_ne!(before, table.caster_revision);
        refresh(&mut table, &world);
        assert_eq!(table.extracted, 0);
    }
    world.resource_mut::<Assets<MeshAsset>>().remove(handle);
    refresh(&mut table, &world);
    assert!(table.shadow_proxy(host).is_none());
}

#[test]
fn shadow_proxy_padding_covers_large_mesh_without_changing_camera_bounds() {
    let mut world = World::new();
    let proxy = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X * 3.0, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let owner = world.spawn(grove(2).with_shadow_proxy(proxy)).id();
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(
            1,
            &[MultiMesh3dInstance {
                transform: Affine3A::from_scale(Vec3::new(-2.0, 1.0, 1.0)),
                ..Default::default()
            }],
        )
        .unwrap();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let margin = table.proxy_padding(owner);
    assert!((4.0..4.01).contains(&margin));
    let bounds = table.draws[table.order[1]].bounds.unwrap();
    assert_eq!(bounds.min().x, -2.0);
    assert!(pad_vertex_bounds(bounds, margin).unwrap().min().x <= -6.0);
    assert_eq!(table.host_spans().count(), 1);
    assert_eq!(table.host_variants(table.order.iter().copied()).count(), 2);
}

#[test]
fn static_mesh_detects_bypassed_instance_bits_once() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let ids: Vec<_> = world
        .spawn_batch((0..3).map(|_| (mesh.clone(), MaterialInstanceData3d(Vec4::ZERO))))
        .collect();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    world.increment_change_tick();
    refresh(&mut table, &world);
    assert_eq!(table.mesh_calls, 0);
    let value = Vec4::new(-0.0, 0.0, 0.0, 0.0);
    world
        .get_mut::<MaterialInstanceData3d>(ids[1])
        .unwrap()
        .bypass_change_detection()
        .0 = value;
    let slot = table.authored_slot(ids[1]).unwrap();
    refresh(&mut table, &world).assert_slots(&[], &[slot]);
    assert_eq!(table.mesh_calls, 1);
    assert_eq!(
        table.appearances[slot].custom,
        value.to_array().map(f32::to_bits)
    );
    assert!(refresh(&mut table, &world).is_empty());
    assert_eq!(table.mesh_calls, 0);
}

#[test]
#[cfg(feature = "shader-reflect")]
fn static_mesh_textured_custom_material_keeps_authored_generation() {
    use nara_asset::{
        TextureRef,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    let mut world = World::new();
    let handle = allocate_anonymous_handle::<ImageAsset>().unwrap();
    let image = |byte| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![byte; 4],
        )
        .unwrap()
    };
    world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .insert(handle, image(255));
    let shader = ShaderMaterial3d::from_wgsl(
        "@group(3) @binding(4) var image: texture_2d<f32>;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return textureLoad(image, vec2i(0), 0).rgb;
        }",
    )
    .unwrap()
    .with_texture(4, TextureRef::handle(handle))
    .unwrap();
    let authored = shader.material_gen();
    world.spawn((
        Mesh3d::from_mesh(triangle(MeshAttributes::default())),
        shader,
    ));
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let generation = |t: &InstanceTable| {
        t.materials
            .get(t.draws[0].material)
            .custom
            .as_ref()
            .unwrap()
            .material_gen()
    };
    let resident = generation(&table);
    assert_ne!(authored, resident);
    world.increment_change_tick();
    for _ in 0..2 {
        assert!(refresh(&mut table, &world).is_empty());
        assert_eq!(table.mesh_calls, 0);
        assert_eq!(generation(&table), resident);
    }
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, image(64));
    refresh(&mut table, &world);
    assert_ne!(generation(&table), resident);
    assert_eq!(table.mesh_calls, 0);
}

#[test]
fn model_scene_and_baked_draws_share_mask4_visibility_and_shadow_flag_semantics() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
        model::{ModelAsset, ModelNode, ModelPrimitive},
    };
    use nara_core::{Affine3A, AssetId};
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::{
        NotShadowCaster, NotShadowReceiver,
        model_scene::{ModelScene3d, ModelScene3dPlugin},
    };
    use nara_scene::{components::ModelScene3dSource, spatial::SpatialPlugin};

    use nara_render_data_3d::ViewVisibility;

    let mask1 = RenderLayers::from_bits(1);
    let mask4 = RenderLayers::from_bits(4);
    let source_id: AssetId = "0193cfee-1971-7000-8000-00000000012e".parse().unwrap();
    let model_ref = AssetProductRef::primary(source_id);
    let mesh_ref = AssetProductRef::named(source_id, "mesh:wall:0").unwrap();
    let mesh = triangle(MeshAttributes::default());
    let model = ModelAsset::new(vec![ModelNode {
        id: "0193cfee-1971-7000-8000-00000000012f".parse().unwrap(),
        name: "Wall".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: mesh_ref,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap();
    let model_bytes = model.encode_cooked().unwrap();
    let mesh_bytes = mesh.encode_cooked().unwrap();
    let archive = NpakArchive::from_bytes(
        encode_npak(&[
            NpakInput::for_product(
                model_ref,
                NpakEntryKind::Model,
                &model_bytes,
                NpakCompression::None,
            ),
            NpakInput::for_product(
                mesh_ref,
                NpakEntryKind::Mesh,
                &mesh_bytes,
                NpakCompression::None,
            ),
        ])
        .unwrap(),
    )
    .unwrap();

    // 1. Live runtime world modeled on wall-probe/assets/layers.scene.ron.
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, ModelScene3dPlugin))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let world = app.world_mut().unwrap();
    let cam_mask1 = world.spawn((Transform::IDENTITY, mask1)).id();
    let cam_mask4 = world.spawn((Transform::IDENTITY, mask4)).id();
    let barrier = world
        .spawn((
            Transform::IDENTITY,
            ModelScene3dSource {
                model: model_ref,
                material: None,
                enable_cameras: false,
                enable_shadows: true,
                animation_root: None,
                collider: "none".into(),
            },
            mask4,
            NotShadowCaster,
            NotShadowReceiver,
        ))
        .id();
    ModelScene3d::instantiate_authored(world, barrier).unwrap();
    app.update().unwrap();

    let mut live_table = InstanceTable::default();
    refresh(&mut live_table, app.world());
    let live_view1 = ViewVisibility::with_layers(app.world(), cam_mask1, mask1);
    let live_view4 = ViewVisibility::with_layers(app.world(), cam_mask4, mask4);
    let live_summary: Vec<_> = live_table
        .draws
        .iter()
        .enumerate()
        .map(|(slot, draw)| {
            (
                live_view1.sees(draw.entity, draw.layers),
                live_view4.sees(draw.entity, draw.layers),
                draw.layers,
                draw.no_shadow_caster,
                live_table.data[slot].flags & NO_SHADOW_RECEIVER != 0,
            )
        })
        .collect();
    assert_eq!(live_summary, vec![(false, true, mask4, true, true)]);

    // 2. Lighting-baked expanded draw entity world (matches nara_bake_lighting/src/model.rs).
    let mut baked_world = World::new();
    let baked_cam1 = baked_world.spawn((Transform::IDENTITY, mask1)).id();
    let baked_cam4 = baked_world.spawn((Transform::IDENTITY, mask4)).id();
    baked_world.spawn((
        Mesh3d::from_mesh(Arc::new(mesh)),
        Transform::IDENTITY,
        mask4,
        NotShadowCaster,
        NotShadowReceiver,
    ));
    propagate(&mut baked_world);
    let mut baked_table = InstanceTable::default();
    refresh(&mut baked_table, &baked_world);
    let baked_view1 = ViewVisibility::with_layers(&baked_world, baked_cam1, mask1);
    let baked_view4 = ViewVisibility::with_layers(&baked_world, baked_cam4, mask4);
    let baked_summary: Vec<_> = baked_table
        .draws
        .iter()
        .enumerate()
        .map(|(slot, draw)| {
            (
                baked_view1.sees(draw.entity, draw.layers),
                baked_view4.sees(draw.entity, draw.layers),
                draw.layers,
                draw.no_shadow_caster,
                baked_table.data[slot].flags & NO_SHADOW_RECEIVER != 0,
            )
        })
        .collect();
    assert_eq!(live_summary, baked_summary);

    // 3. Updating root RenderLayers and NotShadowCaster at runtime updates InstanceTable extraction.
    app.world_mut()
        .unwrap()
        .entity_mut(barrier)
        .insert(mask1)
        .remove::<NotShadowCaster>();
    app.update().unwrap();
    refresh(&mut live_table, app.world());
    let updated_view1 = ViewVisibility::with_layers(app.world(), cam_mask1, mask1);
    let updated_view4 = ViewVisibility::with_layers(app.world(), cam_mask4, mask4);
    let updated_summary: Vec<_> = live_table
        .draws
        .iter()
        .enumerate()
        .map(|(slot, draw)| {
            (
                updated_view1.sees(draw.entity, draw.layers),
                updated_view4.sees(draw.entity, draw.layers),
                draw.layers,
                draw.no_shadow_caster,
                live_table.data[slot].flags & NO_SHADOW_RECEIVER != 0,
            )
        })
        .collect();
    assert_eq!(updated_summary, vec![(true, false, mask1, false, true)]);
}

#[test]
fn descriptor_shader_resolves_live_product_and_ecs_takes_precedence() {
    use crate::Shader3dAsset;
    use nara_asset::{
        AssetProductRef,
        model::{CustomShaderBinding3d, CustomShaderParamValue3d, CustomShaderTexture3d},
    };
    let mut world = World::new();
    let mut server = AssetServer::default();
    let product = AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    let image = AssetProductRef::primary("77777777-0000-4000-a000-000000000002".parse().unwrap());
    let handle = server.reserve_product::<Shader3dAsset>(product).unwrap();
    world.insert_resource(server);
    world.init_resource::<Assets<Shader3dAsset>>();
    let binding = CustomShaderBinding3d {
        shader: product,
        interface_digest: None,
        parameters: [("tint".to_owned(), CustomShaderParamValue3d::Vec4([0.75; 4]))].into(),
        textures: vec![CustomShaderTexture3d {
            slot: 0,
            texture: image.into(),
            sampler: Default::default(),
        }],
    };
    let asset = Material3dAsset::new(Material3dDescriptor {
        custom_shader: Some(Box::new(binding)),
        ..Default::default()
    })
    .unwrap();
    let entity = world
        .spawn((
            Mesh3d::from_mesh(triangle(Default::default())),
            StandardMaterial::from_asset(Arc::new(asset)),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    assert!(
        table
            .materials
            .get(table.draws[0].material)
            .custom
            .is_none()
    );
    let cooked =
        Shader3dAsset::from_cooked(include_bytes!("../../../../fixtures/tint.nm3s")).unwrap();
    world
        .resource_mut::<Assets<Shader3dAsset>>()
        .insert(handle, cooked.clone());
    refresh(&mut table, &world);
    let shader = table
        .materials
        .get(table.draws[0].material)
        .custom
        .as_ref()
        .unwrap();
    assert_eq!(shader.shader_asset(), Some(handle));
    assert_eq!(
        shader.uniform_data().unwrap().as_ref(),
        bytemuck::bytes_of(&[0.75f32; 4])
    );
    assert!(shader.resource(4).is_some() && shader.resource(5).is_some());
    world
        .entity_mut(entity)
        .insert(ShaderMaterial3d::from_cooked(&cooked));
    refresh(&mut table, &world);
    assert!(
        table
            .materials
            .get(table.draws[0].material)
            .custom
            .as_ref()
            .unwrap()
            .shader_asset()
            .is_none()
    );
    world.entity_mut(entity).remove::<ShaderMaterial3d>();
    refresh(&mut table, &world);
    assert_eq!(
        table
            .materials
            .get(table.draws[0].material)
            .custom
            .as_ref()
            .unwrap()
            .shader_asset(),
        Some(handle)
    );
}

#[test]
fn descriptor_product_switch_keeps_last_good_until_valid() {
    use crate::Shader3dAsset;
    use nara_asset::{
        AssetProductRef,
        model::{CustomShaderBinding3d, CustomShaderParamValue3d, CustomShaderTexture3d},
    };
    let mut world = World::new();
    let mut server = AssetServer::default();
    let [a, b, image] = [21, 22, 23].map(|v| AssetProductRef::from_bytes([v; 32]).unwrap());
    let [first, next] = [a, b].map(|p| server.reserve_product::<Shader3dAsset>(p).unwrap());
    let handle = allocate_anonymous_handle::<Material3dAsset>().unwrap();
    let material = |shader, name: &str| {
        Material3dAsset::new(Material3dDescriptor {
            custom_shader: Some(Box::new(CustomShaderBinding3d {
                shader,
                interface_digest: None,
                parameters: [(name.into(), CustomShaderParamValue3d::Vec4([0.5; 4]))].into(),
                textures: vec![CustomShaderTexture3d {
                    slot: 0,
                    texture: image.into(),
                    sampler: Default::default(),
                }],
            })),
            ..Default::default()
        })
        .unwrap()
    };
    let cooked =
        Shader3dAsset::from_cooked(include_bytes!("../../../../fixtures/tint.nm3s")).unwrap();
    world.insert_resource(server);
    world
        .get_resource_or_init::<Assets<Shader3dAsset>>()
        .insert(first, cooked.clone());
    world
        .get_resource_or_init::<Assets<Material3dAsset>>()
        .insert(handle, material(a, "tint"));
    let entity = world
        .spawn((
            Mesh3d::from_mesh(triangle(Default::default())),
            StandardMaterial(handle.into()),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    let selected = |table: &InstanceTable| {
        table
            .materials
            .get(table.draws[0].material)
            .custom
            .clone()
            .unwrap()
    };
    refresh(&mut table, &world);
    let id = table.draws[0].material_id.clone();
    table.last_good.insert(id.clone(), selected(&table));
    world
        .resource_mut::<Assets<Material3dAsset>>()
        .insert(handle, material(b, "missing"));
    refresh(&mut table, &world);
    assert!(id.1.retained(&world, entity, table.last_good.get(&id)));
    assert!(matches!(table.blocked_shader(&id), Some(None)));
    assert_eq!(selected(&table).shader_asset(), Some(first));
    world
        .resource_mut::<Assets<Shader3dAsset>>()
        .insert(next, cooked);
    refresh(&mut table, &world);
    assert_eq!(table.binding_errors().next().unwrap().0, entity);
    assert_eq!(selected(&table).shader_asset(), Some(first));
    world
        .resource_mut::<Assets<Material3dAsset>>()
        .insert(handle, material(b, "tint"));
    refresh(&mut table, &world);
    assert!(table.blocked_shader(&id).is_none());
    assert_eq!(selected(&table).shader_asset(), Some(next));
}

#[test]
fn inline_keys_pin_the_address_without_retaining_the_asset() {
    let asset = Arc::new(Material3dAsset::new(Material3dDescriptor::default()).unwrap());
    let key = MaterialVariantKey::for_slot(&nara_asset::AssetSlot::Inline(asset.clone()));
    assert_eq!(Arc::strong_count(&asset), 1);
    assert_eq!(Arc::weak_count(&asset), 1);
    drop(asset);
    let MaterialVariantKey::Inline(old) = key else {
        panic!()
    };
    assert!(old.0.upgrade().is_none());
}
