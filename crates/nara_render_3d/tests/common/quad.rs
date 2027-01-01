fn quad(half: Vec2) -> Mesh3d {
    let positions = [
        -half,
        Vec2::new(half.x, -half.y),
        half,
        Vec2::new(-half.x, half.y),
    ];
    Mesh3d::from_mesh(Arc::new(
        MeshAsset::new(
            positions.map(|position| position.extend(0.0)).to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
                ..Default::default()
            },
        )
        .unwrap(),
    ))
}
