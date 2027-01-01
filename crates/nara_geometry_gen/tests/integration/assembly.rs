use nara_asset_formats::model::{
    GlbExportMaterial, Indices, MeshAsset, MeshAttributes, MeshMorphTarget, MeshTopology,
    MorphDelta3d, VertexSkin,
};
use nara_core::{Affine3A, Color, Quat, Vec2, Vec3, Vec4};
use nara_geometry_gen::{
    AssemblySlotDesc, AssemblySlotId, AssemblySocket3d, GeometryGenError, MeshAssembly3d,
    MeshAuxVertex, MeshBuilder3d, cuboid, export_assembly_to_glb, export_assembly_to_glb_default,
};

fn unit_box_builder() -> MeshBuilder3d {
    let mesh = cuboid(Vec3::ONE).unwrap();
    let mut builder = MeshBuilder3d::from_mesh(&mesh).unwrap();
    builder.set_uv1(|_, p| Vec2::new(p.x + 0.5, p.z + 0.5));
    builder.set_vertex_colors(|_, _| Vec4::new(0.8, 0.4, 0.2, 1.0));
    builder.set_auxiliary(|_, _, n, _, mut row| {
        row.geo_normal = n.to_array();
        row.thickness = 0.75;
        row
    });
    builder
}

fn collect_triangles(
    mesh: &MeshAsset,
    range: nara_asset_formats::model::SubMeshRange,
) -> Vec<[Vec3; 3]> {
    let positions = mesh.positions();
    let start = range.first_index as usize;
    let end = start + range.index_count as usize;
    let mut tris = Vec::with_capacity((end - start) / 3);
    match mesh.indices() {
        Indices::U16(idx) => {
            for tri in idx[start..end].as_chunks::<3>().0 {
                tris.push([
                    positions[usize::from(tri[0])],
                    positions[usize::from(tri[1])],
                    positions[usize::from(tri[2])],
                ]);
            }
        }
        Indices::U32(idx) => {
            for tri in idx[start..end].as_chunks::<3>().0 {
                tris.push([
                    positions[tri[0] as usize],
                    positions[tri[1] as usize],
                    positions[tri[2] as usize],
                ]);
            }
        }
    }
    tris
}

fn verify_glb_structure(glb: &[u8]) -> String {
    assert!(glb.len() >= 28, "GLB shorter than header + chunks");
    assert_eq!(&glb[0..4], b"glTF");
    assert_eq!(u32::from_le_bytes(glb[4..8].try_into().unwrap()), 2);
    let total_len = u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize;
    assert_eq!(total_len, glb.len());
    assert_eq!(total_len % 4, 0);

    let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let json_kind = u32::from_le_bytes(glb[16..20].try_into().unwrap());
    assert_eq!(json_kind, 0x4E4F_534A); // JSON
    assert_eq!(json_len % 4, 0);
    let json_end = 20 + json_len;
    let json_str = std::str::from_utf8(&glb[20..json_end]).unwrap().to_owned();

    let bin_len = u32::from_le_bytes(glb[json_end..json_end + 4].try_into().unwrap()) as usize;
    let bin_kind = u32::from_le_bytes(glb[json_end + 4..json_end + 8].try_into().unwrap());
    assert_eq!(bin_kind, 0x004E_4942); // BIN
    assert_eq!(bin_len % 4, 0);
    assert_eq!(json_end + 8 + bin_len, glb.len());
    json_str
}

#[test]
fn slot_and_socket_validation_and_empty_assembly_errors() {
    let mut assembly = MeshAssembly3d::new();
    assert!(assembly.is_empty());
    assert!(matches!(
        assembly.build_parts(),
        Err(GeometryGenError::EmptyAssembly)
    ));
    assert!(matches!(
        assembly.build_combined(),
        Err(GeometryGenError::EmptyAssembly)
    ));

    // Reject empty/blank names.
    assert!(matches!(
        assembly.add_slot(AssemblySlotDesc::new("   ")),
        Err(GeometryGenError::InvalidParameter(_))
    ));
    assert!(matches!(
        assembly.add_socket(AssemblySocket3d::new("", Affine3A::IDENTITY)),
        Err(GeometryGenError::InvalidParameter(_))
    ));

    // Deterministic slot IDs and duplicate rejection.
    let s0 = assembly.add_slot(AssemblySlotDesc::new("hull")).unwrap();
    let s1 = assembly
        .add_slot(
            AssemblySlotDesc::new("glass")
                .with_cast_shadows(false)
                .with_receive_shadows(false),
        )
        .unwrap();
    assert_eq!(s0, AssemblySlotId(0));
    assert_eq!(s1, AssemblySlotId(1));
    assert!(matches!(
        assembly.add_slot(AssemblySlotDesc::new("hull")),
        Err(GeometryGenError::DuplicateSlotName(name)) if name == "hull"
    ));
    assert_eq!(
        assembly.ensure_slot(AssemblySlotDesc::new("hull")).unwrap(),
        s0
    );
    assert!(matches!(
        assembly.ensure_slot(AssemblySlotDesc::new("hull").with_cast_shadows(false)),
        Err(GeometryGenError::DuplicateSlotName(name)) if name == "hull"
    ));

    // Unknown slot rejected.
    let box_mesh = cuboid(Vec3::ONE).unwrap();
    assert!(matches!(
        assembly.add_mesh(AssemblySlotId(99), &box_mesh, Affine3A::IDENTITY),
        Err(GeometryGenError::UnknownSlot(99))
    ));

    // Duplicate socket and non-invertible / NaN socket transform rejected.
    assembly
        .add_socket(AssemblySocket3d::new(
            "muzzle",
            Affine3A::from_translation(Vec3::new(0.0, 1.0, -2.0)),
        ))
        .unwrap();
    assert!(matches!(
        assembly.add_socket(AssemblySocket3d::new("muzzle", Affine3A::IDENTITY)),
        Err(GeometryGenError::DuplicateSocketName(name)) if name == "muzzle"
    ));
    assert!(matches!(
        assembly.add_socket(AssemblySocket3d::new("zero", Affine3A::ZERO)),
        Err(GeometryGenError::InvalidParameter(_))
    ));
    assert!(matches!(
        assembly.add_socket(AssemblySocket3d::new(
            "nan",
            Affine3A::from_translation(Vec3::new(f32::NAN, 0.0, 0.0))
        )),
        Err(GeometryGenError::InvalidParameter(_))
    ));
}

#[test]
fn rejects_skinned_morphed_and_non_triangle_meshes() {
    let mut assembly = MeshAssembly3d::new();
    let slot = assembly.add_slot(AssemblySlotDesc::new("body")).unwrap();

    let positions = vec![Vec3::ZERO, Vec3::X, Vec3::Y];
    let skinned = MeshAsset::from_streams(
        positions.clone(),
        Indices::U32(vec![0, 1, 2]),
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap();
    assert!(matches!(
        assembly.add_mesh(slot, &skinned, Affine3A::IDENTITY),
        Err(GeometryGenError::UnsupportedMesh)
    ));

    let morphed = MeshAsset::from_streams(
        positions.clone(),
        Indices::U32(vec![0, 1, 2]),
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![Vec3::Z; 3])),
            normals: None,
            tangents: None,
        }],
        vec![0.0],
    )
    .unwrap();
    assert!(matches!(
        assembly.add_mesh(slot, &morphed, Affine3A::IDENTITY),
        Err(GeometryGenError::UnsupportedMesh)
    ));

    let lines = MeshAsset::from_streams(
        positions,
        Indices::U32(vec![0, 1]),
        MeshAttributes::default(),
        MeshTopology::LineList,
        Vec::new(),
    )
    .unwrap();
    assert!(matches!(
        assembly.add_mesh(slot, &lines, Affine3A::IDENTITY),
        Err(GeometryGenError::UnsupportedMesh)
    ));
}

#[test]
fn mirrored_negative_determinant_transform_flips_winding_and_keeps_outward_normals_and_uvs() {
    let mut assembly = MeshAssembly3d::new();
    let slot = assembly
        .add_slot(AssemblySlotDesc::new("mirrored"))
        .unwrap();
    let builder = unit_box_builder();
    let mirror = Affine3A::from_scale_rotation_translation(
        Vec3::new(-2.0, 1.0, 1.0),
        Quat::IDENTITY,
        Vec3::new(3.0, 0.0, 0.0),
    );
    assembly.add_builder(slot, builder, mirror).unwrap();

    let built = assembly.build_parts().unwrap();
    assert_eq!(built.parts().len(), 1);
    let mesh = &built.parts()[0].mesh;
    let attrs = mesh.attributes();
    let normals = attrs.normals.as_ref().expect("normals preserved");
    let tangents = attrs.tangents.as_ref().expect("tangents preserved");
    assert!(attrs.tex_coords_0.is_some());
    assert!(attrs.tex_coords_1.is_some());
    assert!(attrs.colors.is_some());
    let aux = mesh.aux().expect("aux stream preserved");
    assert_eq!(aux.len(), mesh.positions().len());
    assert!(aux.iter().all(|row: &MeshAuxVertex| row.thickness == 0.75));

    // Every triangle's geometric winding normal must align positively with its vertex normals
    // (outward from the box center (3, 0, 0)) after mirroring!
    let center = Vec3::new(3.0, 0.0, 0.0);
    for tri in mesh.draw_triangles() {
        let [a, b, c] = tri.map(|i| mesh.positions()[i as usize]);
        let face_normal = (b - a).cross(c - a).normalize();
        let centroid_dir = ((a + b + c) / 3.0 - center).normalize();
        assert!(
            face_normal.dot(centroid_dir) > 0.5,
            "mirrored face winding points inward: face={face_normal:?}, outward={centroid_dir:?}"
        );
        for i in tri {
            let n = normals[i as usize];
            assert!(n.is_normalized());
            assert!(
                face_normal.dot(n) > 0.99,
                "vertex normal {n:?} disagrees with face normal {face_normal:?}"
            );
            let t = tangents[i as usize];
            assert!(t.truncate().is_normalized());
            assert!(t.w == 1.0 || t.w == -1.0);
        }
    }
}

#[test]
fn compaction_omits_unused_vertices_and_empty_slots_while_preserving_slot_ids_and_equivalence() {
    let mut assembly = MeshAssembly3d::new();
    let s0 = assembly
        .add_slot(AssemblySlotDesc::new("unused_first"))
        .unwrap();
    let s1 = assembly.add_slot(AssemblySlotDesc::new("metal")).unwrap();
    let s2 = assembly
        .add_slot(AssemblySlotDesc::new("unused_middle"))
        .unwrap();
    let s3 = assembly
        .add_slot(AssemblySlotDesc::new("glass").with_cast_shadows(false))
        .unwrap();
    assert_eq!((s0.0, s1.0, s2.0, s3.0), (0, 1, 2, 3));

    // Add a builder with an extra unreferenced vertex far away at (1000, 1000, 1000).
    let mut b1 = unit_box_builder();
    let original_verts = b1.vertices().len();
    b1.push_vertex(Vec3::splat(1000.0), Vec3::Y, Vec2::ZERO, None)
        .unwrap();
    assert_eq!(b1.vertices().len(), original_verts + 1);
    assembly
        .add_builder(
            s1,
            b1,
            Affine3A::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
        )
        .unwrap();

    assembly
        .add_builder(
            s3,
            unit_box_builder(),
            Affine3A::from_translation(Vec3::new(4.0, 1.0, 0.0)),
        )
        .unwrap();

    let parts = assembly.build_parts().unwrap();
    let combined = assembly.build_combined().unwrap();

    // Empty slots s0 and s2 are omitted, while s1 and s3 keep their original IDs!
    assert_eq!(parts.parts().len(), 2);
    assert_eq!(parts.parts()[0].slot_id, s1);
    assert_eq!(parts.parts()[1].slot_id, s3);
    assert_eq!(combined.material_groups, vec![s1.raw(), s3.raw()]);
    assert_eq!(combined.mesh.submeshes().len(), 2);

    // Unused far-away vertex was compacted out: bounds are tight around (-2,0,0) +/- 0.5!
    let p0_bounds = parts.parts()[0].mesh.bounds();
    assert!((p0_bounds.min() - Vec3::new(-2.5, -0.5, -0.5)).length() < 1e-5);
    assert!((p0_bounds.max() - Vec3::new(-1.5, 0.5, 0.5)).length() < 1e-5);
    assert_eq!(parts.parts()[0].mesh.positions().len(), original_verts);

    // Union bounds match combined mesh bounds.
    let union_bounds = parts.bounds().expect("non-empty bounds");
    assert!((union_bounds.min() - combined.mesh.bounds().min()).length() < 1e-5);
    assert!((union_bounds.max() - combined.mesh.bounds().max()).length() < 1e-5);

    // Geometric equivalence between build_parts() and build_combined() per slot!
    for (part, &submesh) in parts.parts().iter().zip(combined.mesh.submeshes()) {
        let part_tris = collect_triangles(&part.mesh, part.mesh.submeshes()[0]);
        let combined_tris = collect_triangles(&combined.mesh, submesh);
        assert_eq!(part_tris, combined_tris);
    }
}

#[test]
fn merge_preserves_slot_ids_transforms_sockets_and_fails_atomically_on_conflicts() {
    let mut base = MeshAssembly3d::new();
    let hull = base.add_slot(AssemblySlotDesc::new("hull")).unwrap();
    base.add_builder(hull, unit_box_builder(), Affine3A::IDENTITY)
        .unwrap();
    base.add_socket(AssemblySocket3d::new("root", Affine3A::IDENTITY))
        .unwrap();

    // Conflicting shadow policy on matching slot name fails atomically!
    let mut conflicting_slot = MeshAssembly3d::new();
    let bad_hull = conflicting_slot
        .add_slot(AssemblySlotDesc::new("hull").with_cast_shadows(false))
        .unwrap();
    conflicting_slot
        .add_builder(bad_hull, unit_box_builder(), Affine3A::IDENTITY)
        .unwrap();
    let before = base.build_parts().unwrap();
    assert!(matches!(
        base.merge(&conflicting_slot, Affine3A::IDENTITY),
        Err(GeometryGenError::DuplicateSlotName(name)) if name == "hull"
    ));
    assert_eq!(base.build_parts().unwrap(), before);

    // Duplicate socket fails atomically without adding the new slot from `other`!
    let mut conflicting_socket = MeshAssembly3d::new();
    let trim = conflicting_socket
        .add_slot(AssemblySlotDesc::new("trim"))
        .unwrap();
    conflicting_socket
        .add_builder(trim, unit_box_builder(), Affine3A::IDENTITY)
        .unwrap();
    conflicting_socket
        .add_socket(AssemblySocket3d::new("root", Affine3A::IDENTITY))
        .unwrap();
    assert!(matches!(
        base.merge(&conflicting_socket, Affine3A::IDENTITY),
        Err(GeometryGenError::DuplicateSocketName(name)) if name == "root"
    ));
    assert!(base.slot_id("trim").is_none());
    assert_eq!(base.build_parts().unwrap(), before);

    // Valid merge reuses `hull` ID, appends `trim` deterministically, and transforms sockets.
    let mut addon = MeshAssembly3d::new();
    let addon_hull = addon.add_slot(AssemblySlotDesc::new("hull")).unwrap();
    let addon_trim = addon
        .add_slot(AssemblySlotDesc::new("trim").with_receive_shadows(false))
        .unwrap();
    addon
        .add_builder(addon_hull, unit_box_builder(), Affine3A::IDENTITY)
        .unwrap();
    addon
        .add_builder(
            addon_trim,
            unit_box_builder(),
            Affine3A::from_translation(Vec3::new(0.0, 2.0, 0.0)),
        )
        .unwrap();
    addon
        .add_socket(AssemblySocket3d::new(
            "turret",
            Affine3A::from_translation(Vec3::new(1.0, 0.0, 0.0)),
        ))
        .unwrap();

    let offset = Affine3A::from_translation(Vec3::new(10.0, 0.0, 0.0));
    base.merge(&addon, offset).unwrap();
    assert_eq!(base.slot_id("hull"), Some(hull));
    assert_eq!(base.slot_id("trim"), Some(AssemblySlotId(1)));
    let built = base.build_parts().unwrap();
    assert_eq!(built.parts().len(), 2);
    assert_eq!(built.part_by_name("hull").unwrap().mesh.indices().len(), 72);
    assert_eq!(built.part_by_name("trim").unwrap().mesh.indices().len(), 36);
    let turret = built.socket("turret").expect("merged socket");
    assert!((Vec3::from(turret.transform.translation) - Vec3::new(11.0, 0.0, 0.0)).length() < 1e-5);
}

#[test]
fn export_assembly_to_glb_emits_valid_multi_part_glb() {
    let mut assembly = MeshAssembly3d::new();
    let wood = assembly.add_slot(AssemblySlotDesc::new("wood")).unwrap();
    let brass = assembly
        .add_slot(AssemblySlotDesc::new("brass").with_cast_shadows(false))
        .unwrap();
    assembly
        .add_builder(wood, unit_box_builder(), Affine3A::IDENTITY)
        .unwrap();
    assembly
        .add_builder(
            brass,
            unit_box_builder(),
            Affine3A::from_translation(Vec3::new(2.0, 0.0, 0.0)),
        )
        .unwrap();
    let built = assembly.build_parts().unwrap();

    let glb_default = export_assembly_to_glb_default(&built).unwrap();
    let json_default = verify_glb_structure(&glb_default);
    assert!(json_default.contains("\"name\":\"wood\""));
    assert!(json_default.contains("\"name\":\"brass\""));
    assert!(json_default.contains("\"TEXCOORD_0\""));
    assert!(json_default.contains("\"TEXCOORD_1\""));
    assert!(json_default.contains("\"COLOR_0\""));

    let glb_custom = export_assembly_to_glb(&built, |part| match part.slot.name.as_str() {
        "wood" => GlbExportMaterial {
            name: "OakWood",
            base_color: Color::rgb(0.45, 0.28, 0.15),
            roughness: 0.85,
            ..GlbExportMaterial::default()
        },
        _ => GlbExportMaterial {
            name: "PolishedBrass",
            base_color: Color::rgb(0.9, 0.75, 0.3),
            metallic: 1.0,
            roughness: 0.2,
            ..GlbExportMaterial::default()
        },
    })
    .unwrap();
    let json_custom = verify_glb_structure(&glb_custom);
    assert!(json_custom.contains("\"name\":\"OakWood\""));
    assert!(json_custom.contains("\"name\":\"PolishedBrass\""));
    assert!(json_custom.contains("\"metallicFactor\":1"));
}

#[test]
fn add_mesh_by_submesh_compacts_each_submesh_independently_and_fails_atomically() {
    // Build a 3-submesh source MeshAsset with uv1, colors, aux, plus an unreferenced outlier vertex.
    let mut source_assembly = MeshAssembly3d::new();
    let g0 = source_assembly
        .add_slot(AssemblySlotDesc::new("g0"))
        .unwrap();
    let g1 = source_assembly
        .add_slot(AssemblySlotDesc::new("g1"))
        .unwrap();
    let g2 = source_assembly
        .add_slot(AssemblySlotDesc::new("g2"))
        .unwrap();
    let box_verts = unit_box_builder().vertices().len();
    source_assembly
        .add_builder(
            g0,
            unit_box_builder(),
            Affine3A::from_translation(Vec3::new(-4.0, 0.0, 0.0)),
        )
        .unwrap();
    source_assembly
        .add_builder(
            g1,
            unit_box_builder(),
            Affine3A::from_translation(Vec3::new(0.0, 2.0, 0.0)),
        )
        .unwrap();
    source_assembly
        .add_builder(
            g2,
            unit_box_builder(),
            Affine3A::from_translation(Vec3::new(6.0, 0.0, 0.0)),
        )
        .unwrap();
    let multi_submesh = source_assembly.build_combined().unwrap().mesh;
    assert_eq!(multi_submesh.submeshes().len(), 3);
    assert_eq!(multi_submesh.positions().len(), box_verts * 3);

    let mut target = MeshAssembly3d::new();
    let slot_a = target.add_slot(AssemblySlotDesc::new("a")).unwrap();
    let slot_b = target
        .add_slot(AssemblySlotDesc::new("b").with_cast_shadows(false))
        .unwrap();

    // Atomic failure when a later submesh maps to an unknown slot leaves target completely empty.
    assert!(matches!(
        target.add_mesh_by_submesh(&multi_submesh, Affine3A::IDENTITY, |ordinal| {
            match ordinal {
                0 => Ok(slot_a),
                1 => Ok(AssemblySlotId(99)),
                _ => Ok(slot_b),
            }
        }),
        Err(GeometryGenError::UnknownSlot(99))
    ));
    assert!(target.is_empty());

    // Route submeshes 0 and 2 into slot_a, and submesh 1 into slot_b under a mirrored transform.
    let mirror = Affine3A::from_scale_rotation_translation(
        Vec3::new(-1.0, 1.0, 1.0),
        Quat::IDENTITY,
        Vec3::new(1.0, 0.0, 0.0),
    );
    target
        .add_mesh_by_submesh(&multi_submesh, mirror, |ordinal| match ordinal {
            0 | 2 => Ok(slot_a),
            _ => Ok(slot_b),
        })
        .unwrap();

    let built = target.build_parts().unwrap();
    let combined = target.build_combined().unwrap();
    assert_eq!(built.parts().len(), 2);

    // Each slot retains ONLY the vertices referenced by its assigned submeshes.
    let part_a = built.part(slot_a).expect("slot_a built");
    let part_b = built.part(slot_b).expect("slot_b built");
    assert_eq!(part_a.mesh.positions().len(), box_verts * 2);
    assert_eq!(part_b.mesh.positions().len(), box_verts);
    assert!(part_a.mesh.attributes().tex_coords_1.is_some());
    assert!(part_a.mesh.attributes().colors.is_some());
    assert!(part_b.mesh.attributes().tex_coords_1.is_some());
    assert!(part_b.mesh.attributes().colors.is_some());
    assert!(
        part_b
            .mesh
            .aux()
            .expect("aux preserved")
            .iter()
            .all(|row: &MeshAuxVertex| row.thickness == 0.75)
    );

    // Tight bounds on slot_b prove submesh 1 did not carry vertices from submeshes 0 or 2!
    let b_bounds = part_b.mesh.bounds();
    assert!((b_bounds.min() - Vec3::new(0.5, 1.5, -0.5)).length() < 1e-5);
    assert!((b_bounds.max() - Vec3::new(1.5, 2.5, 0.5)).length() < 1e-5);

    // Geometric equivalence with build_combined() and valid outward normals after mirror.
    for (part, &submesh) in built.parts().iter().zip(combined.mesh.submeshes()) {
        let part_tris = collect_triangles(&part.mesh, part.mesh.submeshes()[0]);
        let combined_tris = collect_triangles(&combined.mesh, submesh);
        assert_eq!(part_tris, combined_tris);
        let normals = part.mesh.attributes().normals.as_ref().unwrap();
        for tri in part.mesh.draw_triangles() {
            let [a, b, c] = tri.map(|i| part.mesh.positions()[i as usize]);
            let face_normal = (b - a).cross(c - a).normalize();
            for i in tri {
                assert!(face_normal.dot(normals[i as usize]) > 0.99);
            }
        }
    }
}

#[test]
fn partitions_many_submeshes_without_cross_generation_indices() {
    let mut source = MeshAssembly3d::new();
    let count = 256;
    for i in 0..count {
        let slot = source
            .add_slot(AssemblySlotDesc::new(format!("part{i}")))
            .unwrap();
        source
            .add_builder(
                slot,
                unit_box_builder(),
                Affine3A::from_translation(Vec3::X * (i as f32 * 2.)),
            )
            .unwrap();
    }
    let mesh = source.build_combined().unwrap().mesh;
    assert_eq!(mesh.submeshes().len(), count);
    let mut target = MeshAssembly3d::new();
    let slot = target.add_slot(AssemblySlotDesc::new("all")).unwrap();
    target
        .add_mesh_by_submesh(&mesh, Affine3A::IDENTITY, |_| Ok(slot))
        .unwrap();
    let result = target.build_combined().unwrap().mesh;
    assert_eq!(result.positions(), mesh.positions());
    assert_eq!(result.indices(), mesh.indices());
}

#[test]
fn repeated_small_submesh_appends_keep_prepopulated_slot_streams() {
    let mut large = MeshBuilder3d::new();
    large
        .push_grid(128, 128, |x, y| {
            (
                Vec3::new(x as f32, y as f32, 0.),
                Vec3::Z,
                Vec2::new(x as f32, y as f32),
            )
        })
        .unwrap();
    large.set_uv1(|_, point| point.truncate());
    let mut assembly = MeshAssembly3d::new();
    let slot = assembly.add_slot(AssemblySlotDesc::new("surface")).unwrap();
    assembly
        .add_builder(slot, large, Affine3A::IDENTITY)
        .unwrap();
    let before = assembly.build_combined().unwrap().mesh;
    let small = unit_box_builder().build().unwrap();
    for ordinal in 0..32 {
        assembly
            .add_mesh_by_submesh(
                &small,
                Affine3A::from_translation(Vec3::Z * (ordinal + 1) as f32),
                |_| Ok(slot),
            )
            .unwrap();
    }
    let after = assembly.build_combined().unwrap().mesh;
    let count = before.positions().len();
    assert_eq!(&after.positions()[..count], before.positions());
    assert_eq!(
        after.positions().len(),
        count + 32 * small.positions().len()
    );
    assert_eq!(
        &after.attributes().tex_coords_1.as_ref().unwrap()[..count],
        before.attributes().tex_coords_1.as_ref().unwrap()
    );
    assert_eq!(
        &after.attributes().tangents.as_ref().unwrap()[..count],
        before.attributes().tangents.as_ref().unwrap()
    );
}

#[test]
fn compact_before_transform_and_roll_back_late_overflow() {
    let outlier = Vec3::X * (f32::MAX * 0.5);
    let asset = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y, outlier],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let mut base = MeshAssembly3d::new();
    let slot = base.add_slot(AssemblySlotDesc::new("shared")).unwrap();
    let scale = Affine3A::from_scale(Vec3::splat(4.));
    base.add_mesh(slot, &asset, scale).unwrap();
    let before = base.build_parts().unwrap();
    assert_eq!(
        before.parts[0].mesh.positions(),
        &[Vec3::ZERO, Vec3::X * 4., Vec3::Y * 4.]
    );
    let mut other = base.clone();
    let extra = other.add_slot(AssemblySlotDesc::new("overflow")).unwrap();
    other
        .add_socket(AssemblySocket3d::new("new", Affine3A::IDENTITY))
        .unwrap();
    let large = MeshAsset::new(
        vec![Vec3::ZERO, outlier, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    other.add_mesh(extra, &large, Affine3A::IDENTITY).unwrap();
    for transform in [scale, Affine3A::from_scale(Vec3::ZERO)] {
        assert!(base.merge(&other, transform).is_err());
        assert_eq!(base.build_parts().unwrap(), before);
        assert_eq!(base.slot_id("overflow"), None);
        assert!(base.sockets().is_empty());
    }
}

#[test]
fn singular_affine_with_roundoff_residual_is_rejected_by_both_entry_points() {
    let tiny = 2_f32.powi(-60);
    let c = Vec3::ONE.extend(0.);
    let matrix = nara_core::Mat4::from_cols(c, c, Vec4::new(0., tiny, 1., 0.), Vec4::W);
    let mut assembly = MeshAssembly3d::new();
    let socket = AssemblySocket3d::new("singular", Affine3A::from_mat4(matrix));
    assert!(matches!(
        assembly.add_socket(socket),
        Err(GeometryGenError::InvalidParameter(_))
    ));
    assert!(assembly.sockets().is_empty());
    let mut builder = MeshBuilder3d::new();
    assert!(matches!(
        builder.transform(matrix),
        Err(GeometryGenError::InvalidParameter(_))
    ));
}
