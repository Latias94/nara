use super::*;

fn quad(center: Vec3, horizontal: Vec3) -> MeshAsset {
    let positions = [
        -horizontal - Vec3::Y,
        horizontal - Vec3::Y,
        horizontal + Vec3::Y,
        -horizontal + Vec3::Y,
    ]
    .map(|p| p + center);
    MeshAsset::new(
        positions.to_vec(),
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
            ..Default::default()
        },
    )
    .unwrap()
}
fn config() -> OctahedralImpostorBakeConfig {
    OctahedralImpostorBakeConfig {
        grid_size: 2,
        cell_size: 32,
        ..Default::default()
    }
}

#[test]
fn a4_orthogonal_panels_stay_isolated_at_every_mip_and_repeat_exactly() {
    // The two perpendicular panels are edge-on in each other's axial views.
    let x = quad(-Vec3::X, Vec3::Z * 3.0);
    let z = quad(-Vec3::Z * 2.0, Vec3::X * 2.0);
    let sources = [
        ImpostorSubMesh {
            base_color: Vec4::new(1., 0., 0., 1.),
            roughness: 0.,
            ..ImpostorSubMesh::new(&x)
        },
        ImpostorSubMesh {
            base_color: Vec4::new(0., 1., 0., 1.),
            ..ImpostorSubMesh::new(&z)
        },
    ];
    let bake = || bake_octahedral_impostor(config(), &sources).unwrap();
    let a = bake();
    let b = bake();
    assert_eq!(a.content_digest(), b.content_digest());
    assert_eq!(a.base_color_alpha.mip_level_count(), 6);
    assert_eq!(a.normal_depth_roughness.mip_level_count(), 6);
    for (first, second) in [
        (&a.base_color_alpha, &b.base_color_alpha),
        (&a.normal_depth_roughness, &b.normal_depth_roughness),
    ] {
        for (x, y) in first.mips().zip(second.mips()) {
            assert_eq!(x.bytes, y.bytes);
            assert_eq!(content_digest(x.bytes), content_digest(y.bytes));
        }
    }
    let mut base_count = [0usize; 4];
    for (level, (color, data)) in a
        .base_color_alpha
        .mips()
        .zip(a.normal_depth_roughness.mips())
        .enumerate()
    {
        let size = 32 >> level;
        assert_eq!(color.extent.width as usize, 2 * size);
        for (frame, offset) in [1., 2., -2., -1.].into_iter().enumerate() {
            let red = frame == 0 || frame == 3;
            let depth = unorm(0.5 - 0.5 * offset / a.manifest.radius);
            let mut count = 0;
            for y in 0..size {
                for x in 0..size {
                    let i = 4 * ((frame / 2 * size + y) * 2 * size + frame % 2 * size + x);
                    assert_eq!(
                        &color.bytes[i..i + 3],
                        if red { &[255, 0, 0] } else { &[0, 255, 0] }
                    );
                    assert_eq!(data.bytes[i + 2], depth);
                    assert_eq!(data.bytes[i + 3], if red { 0 } else { 255 });
                    count += usize::from(color.bytes[i + 3] >= 128);
                    if level == 0 && (x < 2 || y < 2 || x >= size - 2 || y >= size - 2) {
                        assert_eq!(color.bytes[i + 3], 0);
                    }
                }
            }
            if level == 0 {
                assert!(count > 0);
                base_count[frame] = count;
            }
            assert_eq!(
                count,
                (base_count[frame] as f64 / (1usize << (2 * level)) as f64).round() as usize
            );
        }
    }
    let quad = build_impostor_billboard_mesh(&a.manifest).unwrap();
    let mesh = quad.0.inline_asset().unwrap();
    assert_eq!(mesh.positions().len(), 6);
    assert_eq!(mesh.indices().len(), 6);
    assert!(
        mesh.positions()[..4]
            .iter()
            .all(|p| (p.x - a.manifest.center.x).abs() > a.manifest.radius)
    );
    let bounds = mesh.bounds();
    for axis in 0..3 {
        assert!(bounds.min()[axis] < a.manifest.center[axis] - a.manifest.radius);
        assert!(bounds.max()[axis] > a.manifest.center[axis] + a.manifest.radius);
    }
    assert_eq!(encode_impostor_normal(Vec3::ZERO), [128, 128]);
    assert!(decode_impostor_normal([128, 128]).y > 0.99);
}

#[test]
fn a5_fold_corners_survive_vector_filtering_with_zero_roughness() {
    let c = OctahedralImpostorBakeConfig {
        cell_size: 4,
        gutter_px: 0,
        ..config()
    };
    let cell = (0..16)
        .map(|i| {
            let x = if i % 2 == 0 { -0.03 } else { 0.03 };
            let z = if i / 4 % 2 == 0 { -0.03 } else { 0.03 };
            let [u, v] = encode_impostor_normal(Vec3::new(x, -1., z).normalize());
            mip::Pixel {
                rgb: [255; 3],
                data: [u, v, 77, 0],
                lighting: [255, 0, 0, 0],
                coverage: 1.0,
            }
        })
        .collect();
    let mut data = vec![0; 8 * (64 + 16 + 4)];
    mip::write_frame(c, 1, 0, 0, cell, &mut vec![0; data.len()], &mut data);
    for offset in [0, 64 * 8, 80 * 8] {
        assert!(decode_impostor_normal([data[offset], data[offset + 1]]).y < -0.99);
        assert_eq!(&data[offset + 2..offset + 4], &[77, 0]);
    }
}

#[test]
fn basis_is_orthonormal_at_poles_and_fold_edges() {
    for mode in [
        OctahedralImpostorFrameMode::FullOctahedron,
        OctahedralImpostorFrameMode::HemiOctahedron,
    ] {
        let c = OctahedralImpostorBakeConfig {
            mode,
            grid_size: 5,
            ..config()
        };
        assert_eq!(c.frame_basis(2, 2).unwrap().view, Vec3::Y);
        if mode == OctahedralImpostorFrameMode::FullOctahedron {
            assert_eq!(c.frame_basis(0, 0).unwrap().view, -Vec3::Y);
        }
        for y in 0..5 {
            for x in 0..5 {
                let b = c.frame_basis(x, y).unwrap();
                assert!(b.view.is_normalized() && b.up.is_normalized() && b.right.is_normalized());
                assert!(b.right.cross(b.up).abs_diff_eq(b.view, 1e-6));
            }
        }
    }
}

#[test]
fn masked_pixels_do_not_write_depth_and_coplanar_ties_use_first_primitive() {
    let mesh = quad(Vec3::ZERO, Vec3::X);
    let texture = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255, 0, 0, 0, 255, 0, 0, 255],
    )
    .unwrap();
    let red = ImpostorSubMesh {
        base_color_map: Some(&texture),
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        ..ImpostorSubMesh::new(&mesh)
    };
    let green = ImpostorSubMesh {
        base_color: Vec4::new(0., 1., 0., 1.),
        ..ImpostorSubMesh::new(&mesh)
    };
    let a = bake_octahedral_impostor(config(), &[red, green]).unwrap();
    let image = a.base_color_alpha.pixels();
    // +Z is frame (0,1), with the diagonal passing through pixel centres.
    for y in 6..26 {
        for x in 6..26 {
            let i = 4 * ((32 + y) * 64 + x);
            assert_eq!(
                &image[i..i + 4],
                if x < 16 {
                    &[0, 255, 0, 255]
                } else {
                    &[255, 0, 0, 255]
                }
            );
        }
    }
}

#[test]
fn diagonal_has_exactly_one_owner_in_both_draw_orders() {
    let corners = quad(Vec3::ZERO, Vec3::X);
    let triangle = |indices| {
        MeshAsset::new(
            corners.positions().to_vec(),
            indices,
            MeshAttributes::default(),
        )
        .unwrap()
    };
    let lower = triangle(vec![0, 1, 2]);
    let upper = triangle(vec![0, 2, 3]);
    let a = ImpostorSubMesh {
        base_color: Vec4::X,
        ..ImpostorSubMesh::new(&lower)
    };
    let b = ImpostorSubMesh {
        base_color: Vec4::Y,
        ..ImpostorSubMesh::new(&upper)
    };
    let first = bake_octahedral_impostor(config(), &[a, b]).unwrap();
    let second = bake_octahedral_impostor(config(), &[b, a]).unwrap();
    assert_eq!(first.content_digest(), second.content_digest());
    for x in 6..26 {
        let i = 4 * ((32 + 31 - x) * 64 + x);
        assert_eq!(first.base_color_alpha.pixels()[i + 3], 255);
    }
}

#[test]
fn layout_and_data_maps_reject_invalid_inputs() {
    let mesh = quad(Vec3::ZERO, Vec3::X);
    let m = ImpostorSubMesh::new(&mesh);
    for c in [
        OctahedralImpostorBakeConfig {
            cell_size: 30,
            ..config()
        },
        OctahedralImpostorBakeConfig {
            gutter_px: 16,
            ..config()
        },
        OctahedralImpostorBakeConfig {
            grid_size: u32::MAX,
            ..config()
        },
    ] {
        assert!(matches!(
            bake_octahedral_impostor(c, &[m]),
            Err(ImpostorBakeError::InvalidLayout)
        ));
    }
    let srgb = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    let wrong = ImpostorSubMesh {
        roughness_map: Some(&srgb),
        ..m
    };
    assert!(matches!(
        bake_octahedral_impostor(config(), &[wrong]),
        Err(ImpostorBakeError::InvalidTexture)
    ));
    let neg_color = ImpostorSubMesh {
        base_color: Vec4::new(-0.1, 1.0, 1.0, 1.0),
        ..m
    };
    assert!(matches!(
        bake_octahedral_impostor(config(), &[neg_color]),
        Err(ImpostorBakeError::InvalidSource)
    ));
}

#[test]
fn backface_normals_and_tangents_flip_and_negative_zero_digest_matches() {
    // Back-facing quad at z = 0 facing -Z when viewed from +Z frame (0, 1).
    let positions = vec![
        Vec3::new(-1.0, -1.0, 0.0),
        Vec3::new(-1.0, 1.0, 0.0),
        Vec3::new(1.0, 1.0, 0.0),
        Vec3::new(1.0, -1.0, 0.0),
    ];
    let mesh = MeshAsset::new(
        positions,
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::NEG_Z; 4]),
            ..Default::default()
        },
    )
    .unwrap();
    let baked = bake_octahedral_impostor(config(), &[ImpostorSubMesh::new(&mesh)]).unwrap();
    // +Z frame is (column=0, row=1): center texel must report flipped normal (+Z), not -Z.
    let i = 4 * ((32 + 16) * 64 + 16);
    let data = baked.normal_depth_roughness.pixels();
    let n = decode_impostor_normal([data[i], data[i + 1]]);
    assert!(n.z > 0.9, "expected flipped backface normal +Z, got {n:?}");

    let mut neg_zero = baked.clone();
    neg_zero.manifest.center = Vec3::new(-0.0, -0.0, -0.0);
    let mut pos_zero = baked;
    pos_zero.manifest.center = Vec3::ZERO;
    assert_eq!(neg_zero.content_digest(), pos_zero.content_digest());
}

#[test]
fn overhead_occlusion_and_tagged_transmission_survive_filtering_and_dilation() {
    use nara_asset::model::MeshAuxVertex;
    let panel = quad(Vec3::ZERO, Vec3::X);
    let roof = MeshAsset::new(
        vec![
            Vec3::new(-2., 1.1, -2.),
            Vec3::new(2., 1.1, -2.),
            Vec3::new(2., 1.1, 2.),
            Vec3::new(-2., 1.1, 2.),
        ],
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes::default(),
    )
    .unwrap();
    let bake = |mesh: &MeshAsset| {
        bake_octahedral_impostor(
            config(),
            &[ImpostorSubMesh::new(mesh), ImpostorSubMesh::new(&roof)],
        )
        .unwrap()
    };
    let rigid = bake(&panel);
    let tagged = panel
        .with_aux(Some(vec![
            MeshAuxVertex {
                part_flags: 2,
                thickness: 0.4,
                accumulation_weight: 0.8,
                ..Default::default()
            };
            4
        ]))
        .unwrap();
    let foliage = bake(&tagged);
    assert_ne!(foliage.content_digest(), rigid.content_digest());
    assert_eq!(foliage.content_digest(), bake(&tagged).content_digest());
    for (level, (leaf, bark)) in foliage
        .normal_depth_roughness
        .mips()
        .zip(rigid.normal_depth_roughness.mips())
        .enumerate()
    {
        let side = 64 >> level;
        assert_eq!(leaf.extent.height as usize, 2 * side);
        // The roof is edge-on in +Z. Check every texel including dilated borders.
        for y in side / 2..side {
            for x in 0..side / 2 {
                let i = 4 * ((side + y) * side + x);
                assert_eq!(&leaf.bytes[i + 1..i + 4], &[255, 153, 204]);
                assert_eq!(&bark.bytes[i + 1..i + 4], &[0, 0, 0]);
            }
        }
        let center = 4 * ((side + 3 * side / 4) * side + side / 4);
        assert!(leaf.bytes[center] < 255);
    }
}

#[test]
fn petal_cutouts_preserve_the_leaf_behind_them_and_filter_in_isolation() {
    use nara_asset::model::MeshAuxVertex;
    let card = |part_flags, thickness, z| {
        quad(Vec3::Z * z, Vec3::X)
            .with_aux(Some(vec![
                MeshAuxVertex {
                    part_flags,
                    thickness,
                    cluster_id: 0x3450_0000,
                    ..Default::default()
                };
                4
            ]))
            .unwrap()
    };
    let leaf = card(2, 0.2, 0.);
    let flower = card(4, 0.8, 0.1);
    let atlas = bake_octahedral_impostor(
        config(),
        &[
            ImpostorSubMesh {
                base_color: Vec4::new(0., 1., 0., 1.),
                ..ImpostorSubMesh::new(&leaf)
            },
            // A flower ignores both RGB and alpha from the shared leaf texture.
            ImpostorSubMesh {
                base_color: Vec4::ZERO,
                alpha_mode: AlphaMode::Mask { cutoff: 0.42 },
                ..ImpostorSubMesh::new(&flower)
            },
        ],
    )
    .unwrap();
    for (level, (color, data)) in atlas
        .base_color_alpha
        .mips()
        .zip(atlas.normal_depth_roughness.mips())
        .enumerate()
    {
        let size = 32 >> level;
        let stride = size * 4;
        assert_eq!(color.extent.width as usize, stride);
        let mut covered = [0; 2];
        for y in size..2 * size {
            for x in 0..size {
                for (layer, transmission) in [204, 51].into_iter().enumerate() {
                    let i = (y * stride + x + layer * 2 * size) * 4;
                    let lighting = i + 2 * size * stride * 4;
                    assert_eq!(
                        &data.bytes[lighting + 1..lighting + 4],
                        &[255, transmission, 0]
                    );
                    let rgb = &color.bytes[i..i + 3];
                    if layer == 0 {
                        assert_eq!(rgb, &[0, 255, 0]);
                    } else {
                        assert!(rgb[0] > 200 && rgb[0] == rgb[1] && rgb[1] == rgb[2]);
                    }
                    covered[layer] += usize::from(color.bytes[i + 3] >= 128);
                }
            }
        }
        if level == 0 {
            assert!(
                covered[1] > 20 && covered[1] < covered[0] / 3,
                "{covered:?}"
            );
        }
    }
}

#[test]
fn upward_facing_rigid_surfaces_never_acquire_snow_receptivity() {
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::Z, Vec3::X],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let atlas = bake_octahedral_impostor(
        OctahedralImpostorBakeConfig {
            grid_size: 3,
            ..config()
        },
        &[ImpostorSubMesh::new(&mesh)],
    )
    .unwrap();
    assert!(
        atlas
            .base_color_alpha
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] == 255)
    );
    for level in atlas.normal_depth_roughness.mips() {
        let lighting = &level.bytes[level.bytes.len() / 2..];
        assert!(
            lighting
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[1..] == [0, 0, 0])
        );
    }
}
