use nara_asset::AssetProductRef;

use super::*;

#[test]
fn removing_a_group_retires_its_handles_before_adding_authored_levels() {
    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        nara_scene::spatial::Spatial3dPlugin,
        crate::Render3dCorePlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn(LodGroup3dHandles(vec![LodLevel3dHandles {
            max_distance: 2.0,
            mesh: nara_asset::allocate_anonymous_handle().unwrap().into(),
            material: None,
        }]))
        .id();
    assert!(world.get::<LodState>(entity).is_some());
    world.entity_mut(entity).remove::<LodGroup3d>();
    world.flush();
    assert!(world.get::<LodGroup3dHandles>(entity).is_none());
    assert!(world.get::<LodState>(entity).is_none());
    let authored = LodGroup3d {
        levels: vec![LodLevel3d {
            max_distance: None,
            mesh: AssetProductRef::primary("d88675b4-cfe8-43fa-86e6-b37035ea5541".parse().unwrap())
                .into(),
            material: None,
        }],
        ..Default::default()
    };
    world.entity_mut(entity).insert(authored.clone());
    assert_eq!(world.get::<LodGroup3d>(entity), Some(&authored));
    assert!(world.get::<LodState>(entity).is_some());
    assert!(world.get::<LodGroup3dHandles>(entity).is_none());
}

#[test]
fn unordered_bands_use_the_first_tie_and_keep_hysteresis_through_culling() {
    let mut bands = Vec::new();
    let mesh = nara_asset::allocate_anonymous_handle().unwrap();
    let handles = LodGroup3dHandles(
        [20.0, 10.0, f32::NAN, 20.0, -1.0]
            .map(|max_distance| LodLevel3dHandles {
                max_distance,
                mesh: mesh.into(),
                material: None,
            })
            .into(),
    );
    capture_bands(&mut bands, &LodGroup3d::default(), Some(&handles));
    assert_eq!(
        bands.iter().map(|band| band.index).collect::<Vec<_>>(),
        [1, 0]
    );

    let mut previous = None;
    for (distance, selection) in [
        (9.0, Selection::Level(1)),
        (10.5, Selection::Level(1)),
        (11.5, Selection::Level(0)),
        (9.5, Selection::Level(0)),
        (8.5, Selection::Level(1)),
        (20.5, Selection::Level(0)),
        (21.0, Selection::Level(0)),
        (21.5, Selection::Culled),
        (19.5, Selection::Culled),
        (19.0, Selection::Level(0)),
    ] {
        let actual = select(&bands, distance, previous, 1.0);
        assert_eq!(actual, selection, "distance {distance}");
        previous = Some(actual);
    }
}

#[test]
fn unbounded_authored_band_and_optional_transition_cover_the_distance_range() {
    let mesh = AssetProductRef::primary("d88675b4-cfe8-43fa-86e6-b37035ea5541".parse().unwrap());
    let group = LodGroup3d {
        levels: [Some(10.0), Some(12.0), None]
            .map(|max_distance| LodLevel3d {
                max_distance,
                mesh: mesh.into(),
                material: None,
            })
            .into(),
        ..Default::default()
    };
    let mut bands = Vec::new();
    capture_bands(&mut bands, &group, None);
    assert_eq!(select(&bands, f32::MAX, None, 0.0), Selection::Level(2));
    assert_eq!(transition(&bands, 10.0, 0.0), None);
    assert_eq!(transition(&bands, 10.0, 2.0), Some((0, Some(1), 0.5)));
    assert_eq!(transition(&bands, 11.0, 4.0), None);
    assert_eq!(transition(&bands, 12.0, 4.0), Some((1, Some(2), 1.0 / 3.0)));
    assert_eq!(transition(&bands, 12.0, 2.0), Some((1, Some(2), 0.5)));
    bands.pop();
    assert_eq!(transition(&bands, 12.0, 2.0), Some((1, None, 0.5)));
}
