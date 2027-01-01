#[test]
fn fog_tracks_changes_and_only_clears_owned_components() {
    use crate::Fog3d;
    use nara_scene::components::Fog3dSource;

    let mut world = nara_ecs::World::new();
    let owned = world.spawn(Fog3dSource::default()).id();
    let runtime = world.spawn((Fog3dSource::default(), Fog3d::default())).id();
    super::hydrate(&mut world);
    for entity in [owned, runtime] {
        world.get_mut::<Fog3d>(entity).unwrap().base_height = 42.0;
    }
    super::hydrate(&mut world);
    for entity in [owned, runtime] {
        assert_eq!(world.get::<Fog3d>(entity).unwrap().base_height, 42.0);
        world.get_mut::<Fog3dSource>(entity).unwrap().mode = "invalid".into();
    }
    super::hydrate(&mut world);
    assert!(world.get::<Fog3d>(owned).is_none());
    assert_eq!(world.get::<Fog3d>(runtime).unwrap().base_height, 42.0);
    for entity in [owned, runtime] {
        world.entity_mut(entity).insert(Fog3dSource::default());
    }
    super::hydrate(&mut world);
    for entity in [owned, runtime] {
        assert_eq!(world.get::<Fog3d>(entity), Some(&Fog3d::default()));
        world.entity_mut(entity).remove::<Fog3dSource>();
    }
    super::hydrate(&mut world);
    assert!(world.get::<Fog3d>(owned).is_none());
    assert!(world.get::<Fog3d>(runtime).is_some());
}
