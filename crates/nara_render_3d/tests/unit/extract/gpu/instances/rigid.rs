use super::*;
use ShadowMobility3d::{Dynamic, Static};
use static_meshes::RIGID_EXTRACT_PAR_THRESHOLD;

#[derive(nara_ecs::Component)]
struct Unrelated;

#[test]
fn parallel_rigid_and_general_commits_match_both_buffers_byte_for_byte() {
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let materials = [
        StandardMaterial::default(),
        StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.5 }),
    ];
    let count = RIGID_EXTRACT_PAR_THRESHOLD + 5;
    let mut parallel = World::new();
    let mut general = World::new();
    let mut ids = Vec::new();
    for i in 0..count {
        let scale = match i {
            0 => Vec3::ZERO,
            i if i % 2 == 0 => Vec3::new(-1.0, 2.0, 0.5),
            _ => Vec3::ONE,
        };
        let row = (
            mesh.clone(),
            Transform::from_xyz(i as f32, -0.25, 2.0).with_scale(scale),
            materials[i % 2].clone(),
            MaterialInstanceData3d(Vec4::new(-0.0, 0.1, i as f32, 1.0)),
            NotShadowReceiver,
            NotDecalReceiver,
            Static,
        );
        let id = parallel.spawn(row.clone()).id();
        let mut other = general.spawn(row);
        assert_eq!(id, other.id());
        // Split only the reference world into two tables below the batch threshold.
        if i >= count / 2 {
            other.insert(Unrelated);
        }
        ids.push(id);
    }
    let mut fast = InstanceTable::default();
    let mut reference = InstanceTable::default();
    for pass in 0..2 {
        for world in [&mut parallel, &mut general] {
            if pass == 1 {
                for &id in &ids {
                    world.get_mut::<Transform>(id).unwrap().translation.y += 3.75;
                }
                world.get_mut::<Transform>(ids[0]).unwrap().scale = Vec3::ONE;
                world.get_mut::<Transform>(ids[2]).unwrap().scale = Vec3::ZERO;
            }
            propagate(world);
        }
        let a = refresh(&mut fast, &parallel);
        let b = refresh(&mut reference, &general);
        assert_eq!(fast.precomputed, count);
        assert_eq!(reference.precomputed, 0);
        assert_eq!(fast.data.len(), count - 1);
        assert_eq!(fast.order, reference.order);
        assert_eq!(a.geometry, b.geometry);
        assert_eq!(a.appearance, b.appearance);
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&fast.data),
            bytemuck::cast_slice::<_, u8>(&reference.data)
        );
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&fast.appearances),
            bytemuck::cast_slice::<_, u8>(&reference.appearances)
        );
        for (a, b) in fast.draws.iter().zip(&reference.draws) {
            assert_eq!(a.entity, b.entity);
            assert_eq!(a.material, b.material);
            assert_eq!(a.bounds, b.bounds);
            assert_eq!(a.center, b.center);
            assert_eq!(a.reflected, b.reflected);
        }
    }
}

#[track_caller]
fn check_mobility(
    table: &mut InstanceTable,
    world: &mut World,
    id: Entity,
    expected: Option<ShadowMobility3d>,
    is_static: bool,
    changed: bool,
) {
    let before = (table.caster_revision, table.static_caster_revision);
    world.increment_change_tick();
    assert!(refresh(table, world).is_empty());
    let draw = &table.draws[table.authored_slot(id).unwrap()];
    assert_eq!(draw.shadow_mobility, expected);
    assert_eq!(table.is_static_shadow_caster(draw), is_static);
    assert_eq!(before.0 != table.caster_revision, changed);
    assert_eq!(before.1 != table.static_caster_revision, changed);
}

#[test]
fn mobility_add_and_remove_invalidate_even_when_automatic_eligibility_matches() {
    for (alpha, automatic) in [
        (AlphaMode::Opaque, true),
        (AlphaMode::Mask { cutoff: 0.5 }, false),
    ] {
        let mut world = World::new();
        let id = world
            .spawn((
                Mesh3d::from_mesh(triangle(MeshAttributes::default())),
                StandardMaterial::default().alpha_mode(alpha),
            ))
            .id();
        let mut table = InstanceTable::default();
        refresh(&mut table, &world);
        for mobility in [Static, Dynamic] {
            world.entity_mut(id).insert(mobility);
            check_mobility(
                &mut table,
                &mut world,
                id,
                Some(mobility),
                mobility == Static,
                true,
            );
            world.entity_mut(id).remove::<ShadowMobility3d>();
            check_mobility(&mut table, &mut world, id, None, automatic, true);
            check_mobility(&mut table, &mut world, id, None, automatic, false);
        }
    }
}

#[test]
fn mobility_edits_follow_the_dirty_row_across_unrelated_archetype_moves() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let ids: Vec<_> = world
        .spawn_batch((0..8).map(|_| (mesh.clone(), Static)))
        .collect();
    let id = ids[2];
    let mut table = InstanceTable::default();
    world.increment_change_tick();
    refresh(&mut table, &world);
    for mobility in [Dynamic, Static] {
        let expected = Some(mobility);
        let is_static = mobility == Static;
        *world.get_mut::<ShadowMobility3d>(id).unwrap() = mobility;
        check_mobility(&mut table, &mut world, id, expected, is_static, true);
        assert_eq!(table.mesh_calls, 1);
        *world.get_mut::<ShadowMobility3d>(id).unwrap() = mobility;
        check_mobility(&mut table, &mut world, id, expected, is_static, false);
        assert_eq!(table.mesh_calls, 1);
        world.entity_mut(id).insert(Unrelated);
        check_mobility(&mut table, &mut world, id, expected, is_static, false);
        world.entity_mut(id).remove::<Unrelated>();
        check_mobility(&mut table, &mut world, id, expected, is_static, false);
        check_mobility(&mut table, &mut world, id, expected, is_static, false);
        assert_eq!(table.mesh_calls, 0);
    }
}

#[test]
fn batched_mobility_updates_only_recommit_changed_meshes() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(triangle(MeshAttributes::default()));
    let ids: Vec<_> = world
        .spawn_batch((0..2 * RIGID_EXTRACT_PAR_THRESHOLD).map(|_| (mesh.clone(), Static)))
        .collect();
    let mut table = InstanceTable::default();
    world.increment_change_tick();
    refresh(&mut table, &world);
    for mobility in [Dynamic, Static] {
        for &id in ids.iter().step_by(2) {
            *world.get_mut::<ShadowMobility3d>(id).unwrap() = mobility;
        }
        check_mobility(
            &mut table,
            &mut world,
            ids[0],
            Some(mobility),
            mobility == Static,
            true,
        );
        assert_eq!(table.mesh_calls, RIGID_EXTRACT_PAR_THRESHOLD);
        assert_eq!(table.precomputed, RIGID_EXTRACT_PAR_THRESHOLD);
        for (i, &id) in ids.iter().enumerate() {
            let draw = &table.draws[table.authored_slot(id).unwrap()];
            let expected = if i % 2 == 0 { mobility } else { Static };
            assert_eq!(draw.shadow_mobility, Some(expected));
            assert_eq!(table.is_static_shadow_caster(draw), expected == Static);
        }
    }
}
