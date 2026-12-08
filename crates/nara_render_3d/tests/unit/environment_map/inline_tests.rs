use super::*;

#[test]
fn camera_environment_defaults_to_unit_intensity_and_zero_rotation() {
    let mut world = nara_ecs::World::new();
    let camera = world
        .spawn((crate::Camera3d::default(), EnvironmentSettings3d::default()))
        .id();
    assert_eq!(
        world.get::<EnvironmentSettings3d>(camera),
        Some(&EnvironmentSettings3d {
            intensity: 1.0,
            rotation_y: 0.0,
        })
    );
}

#[test]
fn validates_projection_extents_and_each_faces_texel_count() {
    assert!(matches!(
        EnvironmentMap::equirectangular(3, 2, Vec::new()),
        Err(EnvironmentMapError::InvalidPanoramaExtent { .. })
    ));
    assert!(matches!(
        EnvironmentMap::cubemap(4_096, std::array::from_fn(|_| Vec::new())),
        Err(EnvironmentMapError::InvalidExtent { .. })
    ));
    let mut faces = std::array::from_fn(|_| vec![[0.0; 3]; 4]);
    faces[4].pop();
    assert!(matches!(
        EnvironmentMap::cubemap(2, faces),
        Err(EnvironmentMapError::TexelCount {
            layer: 4,
            expected: 4,
            actual: 3,
        })
    ));
}

#[test]
fn validates_linear_half_float_radiance_and_keys_the_immutable_content() {
    let texels = vec![[0.0, 4.0, MAX_RADIANCE]; 2];
    let a = EnvironmentMap::equirectangular(2, 1, texels.clone()).unwrap();
    let b = EnvironmentMap::equirectangular(2, 1, texels).unwrap();
    assert!(!a.is_cubemap());
    assert_eq!(a.content_hash(), b.content_hash());
    assert!(Arc::ptr_eq(&a.layers, &a.clone().layers));
    let mut faces = std::array::from_fn(|_| vec![[3.0; 3]]);
    faces[2][0] = [1.0; 3];
    let a = EnvironmentMap::cubemap(1, faces.clone()).unwrap();
    faces.swap(2, 3);
    let b = EnvironmentMap::cubemap(1, faces).unwrap();
    assert!(a.is_cubemap());
    assert_ne!(a.content_hash(), b.content_hash());

    for bad in [-1.0, f32::NAN, f32::INFINITY, MAX_RADIANCE + 1.0] {
        let pixels = vec![[3.0; 3], [2.0, bad, 1.0]];
        assert!(matches!(
            EnvironmentMap::equirectangular(2, 1, pixels),
            Err(EnvironmentMapError::InvalidRadiance { layer: 0, texel: 1 })
        ));
    }
}
