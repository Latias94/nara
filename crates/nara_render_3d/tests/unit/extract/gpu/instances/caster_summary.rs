use super::*;
use nara_scene::spatial::Frustum;

fn at(x: f32, z: f32) -> MultiMesh3dInstance {
    MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, 0.0, z)),
        ..Default::default()
    }
}

fn forest(count: usize) -> MultiMesh3d {
    let records: Vec<_> = (0..count)
        .map(|i| at((i % 250) as f32 * 4.0, (i / 250) as f32 * 4.0))
        .collect();
    let proxy = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X * 3.0, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    MultiMesh3d::from_mesh(
        triangle(MeshAttributes::default()),
        MultiMesh3dInstances::new(records).unwrap(),
    )
    .with_shadow_proxy(proxy)
}

fn edit(world: &mut World, owner: Entity, ordinal: usize, record: MultiMesh3dInstance) {
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(ordinal, &[record])
        .unwrap();
}

#[track_caller]
fn work(table: &InstanceTable, visits: usize, chunks: usize) {
    assert_eq!(table.multi.work.visited_bounds, visits);
    assert_eq!(table.multi.work.rebuilt_chunks, chunks);
}

fn bits(bounds: &[Aabb3d]) -> Vec<[[u32; 3]; 2]> {
    bounds
        .iter()
        .map(|b| [b.min(), b.max()].map(|v| v.to_array().map(f32::to_bits)))
        .collect()
}

fn buckets(table: &InstanceTable, owner: Entity) -> &[Aabb3d] {
    table.multi_caster_buckets(owner).unwrap()
}

// Independent full scan in extraction order. Optionally use the original pinned
// domain to check the conservative regrouping after a small edge movement.
#[track_caller]
fn check_full(table: &InstanceTable, owner: Entity, margin: f32, pinned: Option<Aabb3d>) -> Aabb3d {
    let slots = table
        .host_spans()
        .find(|(draw, _)| draw.entity == owner)
        .unwrap()
        .1;
    let bounds: Vec<_> = slots
        .iter()
        .filter_map(|&slot| table.draws[slot].bounds)
        .collect();
    let union =
        |a: Aabb3d, b: Aabb3d| Aabb3d::new(a.min().min(b.min()), a.max().max(b.max())).unwrap();
    let overall = bounds.iter().copied().reduce(union).unwrap();
    let expected = if slots.len() <= 64 {
        bounds
    } else {
        let domain = pinned.unwrap_or(overall);
        let span = (domain.max() - domain.min()).max(Vec3::splat(1e-3));
        let mut cells = [None; 64];
        for b in bounds {
            let cell =
                ((b.center() - domain.min()) / span * 8.0).clamp(Vec3::ZERO, Vec3::splat(7.0));
            let target = &mut cells[cell.z as usize * 8 + cell.x as usize];
            *target = Some(target.map_or(b, |old| union(old, b)));
        }
        cells.into_iter().flatten().collect()
    };
    assert_eq!(bits(buckets(table, owner)), bits(&expected));
    let mut raw = 0.0f32;
    if let Some(proxy) = table.resolved_proxy(owner) {
        let local = pad_vertex_bounds(proxy.0.bounds(), margin).unwrap();
        for &slot in slots {
            let draw = &table.draws[slot];
            let Some(base) = draw.bounds else { continue };
            let low = table.data[slot].translation_low();
            let Some(world) = local
                .transformed(draw.transform)
                .and_then(|b| b.transformed(Affine3A::from_translation(low)))
                .and_then(|b| pad_vertex_bounds(b, draw.route.padding))
            else {
                raw = f32::INFINITY;
                break;
            };
            raw = raw
                .max((base.min() - world.min()).max_element())
                .max((world.max() - base.max()).max_element());
        }
    }
    let padding = if raw > 0.0 { raw.next_up() } else { 0.0 };
    assert_eq!(table.proxy_padding(owner).to_bits(), padding.to_bits());
    overall
}

#[test]
fn fifty_thousand_appearance_movement_and_maximum_shrink() {
    let mut world = World::new();
    let owner = world.spawn(forest(50_000)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    check_full(&table, owner, 0.0, None);
    let initial = bits(buckets(&table, owner));
    let padding = table.proxy_padding(owner);
    let revision = table.caster_revision;
    let mut record = at(4.0, 4.0);
    record.color = Vec4::splat(0.5);
    record.custom = Vec4::X;
    edit(&mut world, owner, 251, record);
    refresh(&mut table, &world).assert_slots(&[], &[251]);
    work(&table, 0, 0);
    assert_eq!(table.caster_revision, revision);
    assert_eq!(bits(buckets(&table, owner)), initial);
    assert_eq!(table.proxy_padding(owner).to_bits(), padding.to_bits());

    // Make the edited instance the highest point, then move it from cell 0 to 63.
    for (x, z, scale) in [(8.0, 6.0, 7.0), (960.0, 770.0, 7.0), (960.0, 770.0, 1.0)] {
        let mut record = at(x, z);
        record.transform *= Affine3A::from_scale(Vec3::splat(scale));
        edit(&mut world, owner, 251, record);
        let revision = table.caster_revision;
        refresh(&mut table, &world);
        assert_ne!(revision, table.caster_revision);
        work(&table, 256, 1);
        check_full(&table, owner, 0.0, None);
        assert_eq!(
            table.proxy_padding(owner).to_bits(),
            (2.0 * scale).next_up().to_bits()
        );
    }
    // Two disjoint edits in one chunk, a color-only chunk, and the partial tail.
    edit(&mut world, owner, 1, at(10.0, 12.0));
    edit(&mut world, owner, 33, at(50.0, 60.0));
    edit(
        &mut world,
        owner,
        1001,
        MultiMesh3dInstance {
            color: record.color,
            ..at(4.0, 16.0)
        },
    );
    edit(&mut world, owner, 49_998, at(230.0, 504.0));
    refresh(&mut table, &world);
    work(&table, 256 + 80, 2);
    check_full(&table, owner, 0.0, None);
}

#[test]
fn multi_mesh_appearance_tracks_scattered_dense_slots_and_pending_edits() {
    let mut world = World::new();
    let prefix = world
        .spawn(Mesh3d::from_mesh(triangle(MeshAttributes::default())))
        .id();
    let owner = world.spawn(forest(600)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    world.despawn(prefix);
    refresh(&mut table, &world);
    // Swap removal placed the last ordinal at the beginning of the dense table.
    assert_eq!(table.order[599], 0);
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_color_ranges(&[(599, &[Vec4::X]), (0, &[Vec4::Y])])
        .unwrap();
    table.begin_extraction();
    assert!(table.sync(&world, &LodViews::default()));
    assert_eq!(table.dirty_appearances, [0, 1]);
    assert!(table.dirty.is_empty());
    assert_eq!(table.multi.work.appearance_only_slots, 2);
    work(&table, 0, 0);

    // Re-extract before upload. A mixed edit must preserve pending writes exactly once.
    edit(
        &mut world,
        owner,
        0,
        MultiMesh3dInstance {
            color: Vec4::Z,
            ..at(1.0, 0.0)
        },
    );
    table.begin_extraction();
    assert!(table.sync(&world, &LodViews::default()));
    assert_eq!(table.multi.work.geometry_slots, 1);
    assert_eq!(table.multi.work.appearance_only_slots, 0);
    assert_eq!(table.dirty_appearances, [0, 1]);
    assert_eq!(table.dirty, BTreeSet::from([1]));
    assert_eq!(table.appearances[0].instance_color, Vec4::X.to_array());
    assert_eq!(table.appearances[1].instance_color, Vec4::Z.to_array());
    work(&table, 256, 1);
}

#[test]
#[cfg(feature = "shader-reflect")]
fn appearance_signed_zero_invalidates_custom_coverage_and_survives_swap_remove() {
    let mut world = World::new();
    let material = ShaderMaterial3d::from_wgsl(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            return VertexDisplacement(input.instance_color.xyz, input.world_normal, input.world_tangent);
        }",
    ).unwrap();
    let positive = Vec4::W;
    let negative = positive.with_x(-0.0);
    let mut multi = forest(1);
    multi.instances.set_colors(0, &[positive]).unwrap();
    let first = world.spawn((multi.clone(), material.clone())).id();
    let last = world.spawn((multi, material)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world).assert_slots(&[0, 1], &[0, 1]);
    for color in [negative, positive, negative] {
        let before = table.caster_revision;
        if color.x.is_sign_negative() {
            world
                .get_mut::<MultiMesh3d>(last)
                .unwrap()
                .instances
                .set_colors(0, &[color])
                .unwrap();
        } else {
            edit(
                &mut world,
                last,
                0,
                MultiMesh3dInstance {
                    color,
                    ..Default::default()
                },
            );
        }
        refresh(&mut table, &world).assert_slots(&[], &[1]);
        work(&table, 0, 0);
        assert_ne!(table.caster_revision, before);
        assert_eq!(
            table.appearances[1].instance_color[0].to_bits(),
            color.x.to_bits()
        );
    }
    world.despawn(first);
    refresh(&mut table, &world).assert_slots(&[], &[0]);
    assert_eq!(table.draws[0].entity, last);
    assert_eq!(
        table.appearances[0].instance_color[0].to_bits(),
        (-0.0_f32).to_bits()
    );
}

#[test]
#[cfg(feature = "shader-reflect")]
fn coverage_edits_refresh_shadows_without_spatial_work() {
    let mut world = World::new();
    let owner = world
        .spawn((
            forest(4096),
            StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.5 }),
        ))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let mut record = at(4.0, 4.0);
    for (alpha, expected) in [(1.0, false), (0.25, true)] {
        let before = table.caster_revision;
        record.color = Vec4::new(0.2, 0.4, 0.6, alpha);
        edit(&mut world, owner, 251, record);
        refresh(&mut table, &world);
        assert_eq!(table.caster_revision != before, expected);
        work(&table, 0, 0);
    }
    world.entity_mut(owner).insert(ShaderMaterial3d::from_wgsl(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            return VertexDisplacement(input.instance_custom.xyz, input.world_normal, input.world_tangent);
        }",
    ).unwrap());
    refresh(&mut table, &world);
    let before = table.caster_revision;
    record.custom = Vec4::X;
    edit(&mut world, owner, 251, record);
    refresh(&mut table, &world);
    work(&table, 0, 0);
    assert_ne!(before, table.caster_revision);
    let before = table.caster_revision;
    world.get_mut::<MultiMesh3d>(owner).unwrap().cast_shadows = false;
    refresh(&mut table, &world);
    assert_ne!(before, table.caster_revision);
    let before = table.caster_revision;
    record.custom = Vec4::Y;
    edit(&mut world, owner, 251, record);
    refresh(&mut table, &world);
    work(&table, 0, 0);
    assert_eq!(before, table.caster_revision);
}

#[test]
fn coverage_texture_refresh_invalidates_shadows_with_or_without_rgb_edits() {
    use nara_asset::{
        TextureRef,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    let image = |value| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![value; 4],
        )
        .unwrap()
    };
    let mask = AlphaMode::Mask { cutoff: 0.5 };
    for (height, alpha_mode, transmission, expected) in [
        (true, mask, false, true),
        (false, AlphaMode::Opaque, true, true),
        (true, AlphaMode::Opaque, false, false),
        (false, mask, false, false),
    ] {
        let mut world = World::new();
        let handle = allocate_anonymous_handle::<ImageAsset>().unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(handle, image(255));
        let material = Material3dAsset::new(Material3dDescriptor {
            alpha_mode,
            height_scale: if height { 0.1 } else { 0.0 },
            height_texture: height.then(|| TextureRef::handle(handle).into()),
            metallic: 1.0,
            metallic_roughness_texture: (!height).then(|| TextureRef::handle(handle).into()),
            transmission_factor: if transmission { 1.0 } else { 0.0 },
            ..Default::default()
        })
        .unwrap();
        let owner = world
            .spawn((
                forest(512),
                StandardMaterial::from_asset(Arc::new(material)),
            ))
            .id();
        let mut table = InstanceTable::default();
        refresh(&mut table, &world);
        for (value, rgb) in [(127, false), (0, true)] {
            let before = table.caster_revision;
            world.increment_change_tick();
            world
                .resource_mut::<Assets<ImageAsset>>()
                .insert(handle, image(value));
            if rgb {
                edit(
                    &mut world,
                    owner,
                    0,
                    MultiMesh3dInstance {
                        color: Vec4::new(0.5, 0.5, 0.5, 1.0),
                        ..Default::default()
                    },
                );
            }
            refresh(&mut table, &world).assert_slots(&[], if rgb { &[0] } else { &[] });
            assert_eq!(table.multi.work.appearance_only_slots, usize::from(rgb));
            assert_eq!(
                table.appearances[table.order[0]].instance_color,
                if rgb { [0.5, 0.5, 0.5, 1.0] } else { [1.0; 4] }
            );
            assert_eq!(
                table.caster_revision != before,
                expected,
                "height={height}, transmission={transmission}, rgb={rgb}"
            );
            assert_eq!(table.extracted, 0);
            work(&table, 0, 0);
        }
    }
}

#[test]
fn mirrored_bounds_margin_and_low_translation_are_spatial_inputs() {
    let mut world = World::new();
    let owner = world
        .spawn((
            forest(4096).with_displacement_margin(0.25),
            Transform::from_translation(Vec3::X * 67_108_864.0),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    for low in [0.25, 0.5] {
        let mut record = at(400.0 + low, 20.0);
        record.transform *= Affine3A::from_scale(Vec3::new(-3.0, 2.0, 0.5));
        record.bounds = Aabb3d::new(Vec3::splat(-1.0), Vec3::splat(1.5));
        edit(&mut world, owner, 1350, record);
        refresh(&mut table, &world);
        work(&table, 256, 1);
        let slot = table.order[1350];
        assert_eq!(table.data[slot].translation_low().x, low);
        assert!(table.draws[slot].reflected);
        check_full(&table, owner, 0.25, None);
    }
}

#[test]
fn unknown_caster_bounds_survive_bucketing_and_clear_on_repair() {
    for count in [2, 600] {
        let mut world = World::new();
        let owner = world
            .spawn((
                forest(count),
                crate::ShadowMobility3d::anchored_displacement(0.1),
            ))
            .id();
        let mut table = InstanceTable::default();
        let unknown = MultiMesh3dInstance {
            transform: Affine3A::from_scale(Vec3::new(1., 1.5e38, 1.)),
            bounds: Aabb3d::new(Vec3::ZERO, Vec3::new(1., 4., 1.)),
            ..Default::default()
        };
        for record in [unknown, at(0., 0.)] {
            edit(&mut world, owner, count - 1, record);
            refresh(&mut table, &world);
            assert!(!buckets(&table, owner).is_empty());
            let draw = &table.draws[table.anchored_caster_hosts[0]];
            assert_eq!(
                table.caster_intersects(draw, |_| false),
                record.bounds.is_some()
            );
        }
    }
}

#[test]
fn proxy_overflow_recovers_and_bounds_only_edits_update_the_summary() {
    let proxy = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y * 3.0],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let mut world = World::new();
    let owner = world.spawn(forest(600).with_shadow_proxy(proxy)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    // The base still fits, but the proxy extends past the finite range on Y.
    let mut record = MultiMesh3dInstance {
        transform: Affine3A::from_scale(Vec3::new(1.0, 1.5e38, 1.0)),
        ..Default::default()
    };
    edit(&mut world, owner, 0, record);
    refresh(&mut table, &world);
    work(&table, 256, 1);
    assert_eq!(table.proxy_padding(owner), f32::INFINITY);
    assert!(table.shadow_proxy(owner).is_none());
    check_full(&table, owner, 0.0, None);
    record.transform = Affine3A::IDENTITY;
    edit(&mut world, owner, 0, record);
    refresh(&mut table, &world);
    work(&table, 256, 1);
    assert_eq!(table.proxy_padding(owner), 2.0f32.next_up());
    assert_eq!(table.shadow_proxy(owner).unwrap().padding, 2.0f32.next_up());
    let before = table.caster_revision;
    record.bounds = Aabb3d::new(Vec3::ZERO, Vec3::new(1.0, 10.0, 0.0));
    edit(&mut world, owner, 0, record);
    refresh(&mut table, &world);
    work(&table, 256, 1);
    assert_ne!(table.caster_revision, before);
    check_full(&table, owner, 0.0, None);
}

fn check_coverage(table: &InstanceTable, owner: Entity, x: f32) {
    let buckets = buckets(table, owner);
    let draws: Vec<_> = table.draws.iter().filter_map(|draw| draw.bounds).collect();
    for b in &draws {
        assert!(
            buckets
                .iter()
                .any(|cell| cell.min().cmple(b.min()).all() && cell.max().cmpge(b.max()).all())
        );
    }
    // The narrow frusta include the edited outlier, an interior point and empty space.
    for center in [
        Vec3::new(x, 0.0, 4.0),
        Vec3::new(400.0, 0.0, 8.0),
        Vec3::new(x + 100.0, 0.0, 4.0),
    ] {
        let frustum = Frustum::from_clip_matrix(Mat4::from_translation(-center)).unwrap();
        assert_eq!(
            buckets.iter().any(|&b| frustum.intersects_aabb(b)),
            draws.iter().any(|&b| frustum.intersects_aabb(b))
        );
    }
}

#[test]
fn edge_drift_pins_the_grid_until_reanchor_and_preserves_coverage() {
    let mut world = World::new();
    let owner = world.spawn(forest(4096)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let domain = check_full(&table, owner, 0.0, None);
    for x in [1040.0, 1012.0] {
        edit(&mut world, owner, 251, at(x, 4.0));
        refresh(&mut table, &world);
        work(&table, 256, 1);
        check_full(&table, owner, 0.0, Some(domain));
        check_coverage(&table, owner, x);
    }
    edit(&mut world, owner, 251, at(9000.0, 4.0));
    refresh(&mut table, &world);
    work(&table, 4096 + 256, 1);
    check_full(&table, owner, 0.0, None);
    check_coverage(&table, owner, 9000.0);
    let moved: Vec<_> = (0..4096)
        .map(|i| at(20000.0 + (i % 250) as f32 * 4.0, (i / 250) as f32 * 4.0))
        .collect();
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(0, &moved)
        .unwrap();
    refresh(&mut table, &world);
    work(&table, 8192, 16);
    check_full(&table, owner, 0.0, None);
    check_coverage(&table, owner, 20996.0);
}

#[test]
fn replacement_threshold_changes_and_prefix_compaction_rebuild_in_order() {
    let mut world = World::new();
    let owner = world.spawn(forest(80).with_visible_count(60)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    for count in [60, 80, 64, 65, 80, 60] {
        world.get_mut::<MultiMesh3d>(owner).unwrap().visible_count = Some(count);
        edit(&mut world, owner, 2, at(count as f32, 0.0));
        refresh(&mut table, &world);
        let count = count as usize;
        if count <= 64 {
            work(&table, count, 0);
            assert_eq!(buckets(&table, owner).len(), count);
        } else {
            work(&table, count * 2, 1);
            assert!(buckets(&table, owner).len() <= 8);
        }
        check_full(&table, owner, 0.0, None);
    }
    world.entity_mut(owner).insert(forest(600));
    refresh(&mut table, &world);
    work(&table, 1200, 3);
    check_full(&table, owner, 0.0, None);
    let prefix = world
        .spawn(Mesh3d::from_mesh(triangle(MeshAttributes::default())))
        .id();
    refresh(&mut table, &world);
    assert_eq!(table.draws[table.order[0]].entity, prefix);
    work(&table, 1200, 3);
    check_full(&table, owner, 0.0, None);
    world.despawn(prefix);
    refresh(&mut table, &world);
    work(&table, 1200, 3);
    world.get_mut::<MultiMesh3d>(owner).unwrap().shadow_proxy = None;
    refresh(&mut table, &world);
    work(&table, 1200, 3);
    check_full(&table, owner, 0.0, None);
    world.entity_mut(owner).insert(forest(600));
    refresh(&mut table, &world);
    work(&table, 1200, 3);
    check_full(&table, owner, 0.0, None);
}

#[test]
fn rejected_composed_transform_compacts_the_suffix_and_requires_recovery() {
    let mut world = World::new();
    let owner = world
        .spawn((
            forest(600),
            Transform {
                scale: Vec3::splat(2.0),
                ..Default::default()
            },
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    // The authored transform is finite. Host composition overflows its translation.
    edit(&mut world, owner, 7, at(f32::MAX, 0.0));
    refresh(&mut table, &world);
    assert_eq!(table.order.len(), 599);
    assert_eq!(table.draws[table.order[7]].multi.unwrap().ordinal, 8);
    work(&table, 1198, 3);
    check_full(&table, owner, 0.0, None);
    edit(&mut world, owner, 7, at(28.0, 0.0));
    refresh(&mut table, &world);
    work(&table, 1200, 3);
    assert_eq!(table.extracted, 600);
    check_full(&table, owner, 0.0, None);
    edit(&mut world, owner, 7, at(20.0, 4.0));
    refresh(&mut table, &world);
    work(&table, 256, 1);
    check_full(&table, owner, 0.0, None);
}

#[test]
fn static_multimesh_ignores_rgb_but_tracks_geometry_lod_proxy_and_mobility() {
    use crate::{MultiMeshLod3d, ShadowMobility3d};
    let mut world = World::new();
    let owner = world.spawn((forest(2), ShadowMobility3d::Static)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let mut check = |world: &World, changed: bool, label: &str| {
        let before = table.static_caster_revision;
        refresh(&mut table, world);
        assert_eq!(before != table.static_caster_revision, changed, "{label}");
    };
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_colors(0, &[Vec4::W])
        .unwrap();
    check(&world, false, "opaque RGB");
    world.spawn((
        Mesh3d::from_mesh(triangle(MeshAttributes::default())),
        ShadowMobility3d::Dynamic,
    ));
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_colors(0, &[Vec4::ONE])
        .unwrap();
    check(&world, false, "opaque RGB with shifted prefix");
    edit(&mut world, owner, 0, at(1.0, 0.0));
    check(&world, true, "geometry");
    world.get_mut::<MultiMesh3d>(owner).unwrap().mesh = triangle(MeshAttributes::default()).into();
    check(&world, true, "mesh identity");
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .lods
        .push(MultiMeshLod3d {
            material: None,
            mesh: triangle(MeshAttributes::default()).into(),
            min_distance: 10.0,
            max_screen_fraction: None,
        });
    check(&world, true, "LOD");
    world.get_mut::<MultiMesh3d>(owner).unwrap().shadow_proxy = None;
    check(&world, true, "proxy");
    for mobility in [ShadowMobility3d::Dynamic, ShadowMobility3d::Static] {
        world.entity_mut(owner).insert(mobility);
        check(&world, true, "mobility");
        check(&world, false, "unchanged");
    }
}

#[test]
fn static_multimesh_mask_tracks_alpha_across_prefix_changes() {
    let mut world = World::new();
    let owner = world
        .spawn((
            forest(1),
            crate::ShadowMobility3d::Static,
            StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.5 }),
        ))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    for (color, shifted, changed) in [
        (Vec4::W, false, false),
        (Vec4::ZERO, false, true),
        (Vec4::ONE, true, true),
    ] {
        let before = table.static_caster_revision;
        if shifted {
            world.spawn((
                Mesh3d::from_mesh(triangle(MeshAttributes::default())),
                crate::ShadowMobility3d::Dynamic,
            ));
        }
        world
            .get_mut::<MultiMesh3d>(owner)
            .unwrap()
            .instances
            .set_colors(0, &[color])
            .unwrap();
        refresh(&mut table, &world);
        assert_eq!(before != table.static_caster_revision, changed);
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn static_multimesh_custom_appearance_invalidates_cascades() {
    let mut world = World::new();
    let shader = ShaderMaterial3d::from_wgsl(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            return VertexDisplacement(input.instance_custom.xyz + input.instance_color.xyz, input.world_normal, input.world_tangent);
        }",
    ).unwrap();
    let owner = world
        .spawn((forest(1), crate::ShadowMobility3d::Static, shader))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    for color in [Vec4::ONE, Vec4::W] {
        let before = table.static_caster_revision;
        edit(
            &mut world,
            owner,
            0,
            MultiMesh3dInstance {
                custom: Vec4::X,
                color,
                ..Default::default()
            },
        );
        refresh(&mut table, &world);
        assert_ne!(before, table.static_caster_revision);
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn static_mesh_custom_displacement_tracks_instance_edits() {
    use nara_render_data_3d::MaterialInstanceData3d;
    let mut world = World::new();
    let shader = ShaderMaterial3d::from_wgsl(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            return VertexDisplacement(input.instance_custom.xyz, input.world_normal, input.world_tangent);
        }",
    ).unwrap();
    let owner = world
        .spawn((
            Mesh3d::from_mesh(triangle(MeshAttributes::default())),
            crate::ShadowMobility3d::Static,
            shader,
            MaterialInstanceData3d(Vec4::X),
        ))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let before = table.static_caster_revision;
    world.get_mut::<MaterialInstanceData3d>(owner).unwrap().0 = Vec4::Y;
    refresh(&mut table, &world);
    let edited = table.static_caster_revision;
    assert_ne!(before, edited);
    refresh(&mut table, &world);
    assert_eq!(edited, table.static_caster_revision);
}

#[test]
fn anchored_multimesh_canonicalizes_mobility_and_tracks_only_real_changes() {
    use crate::ShadowMobility3d;
    let mut world = World::new();
    let owner = world
        .spawn((forest(3), ShadowMobility3d::anchored_displacement(0.)))
        .id();
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    let initial = table.static_caster_revision;
    for max_displacement in [f32::NAN, -0., -0.1, f32::INFINITY] {
        world
            .entity_mut(owner)
            .insert(ShadowMobility3d::AnchoredDisplacement { max_displacement });
        refresh(&mut table, &world);
        assert_eq!(table.static_caster_revision, initial);
        assert!(table.dynamic_caster_hosts.is_empty());
        assert_eq!(table.anchored_caster_hosts.len(), 1);
        let Some(ShadowMobility3d::AnchoredDisplacement { max_displacement }) =
            table.draws[table.anchored_caster_hosts[0]].shadow_mobility
        else {
            panic!("missing anchor")
        };
        assert_eq!(max_displacement.to_bits(), 0);
    }
    world
        .entity_mut(owner)
        .insert(ShadowMobility3d::anchored_displacement(0.28));
    refresh(&mut table, &world);
    let revised = table.static_caster_revision;
    assert_ne!(initial, revised);
    edit(&mut world, owner, 1, at(4., 1.));
    refresh(&mut table, &world);
    assert_ne!(table.static_caster_revision, revised);
}
