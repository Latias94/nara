use super::plan::WORKING_LIMIT;
use nara_asset::model::MToonDescriptor;
use nara_core::Affine3A;
#[cfg(feature = "baozi-importer")]
use {
    crate::Inspection,
    nara_asset::{AssetProductRef, NpakEntryKind},
};

use super::*;

#[test]
fn mtoon_materials_accept_lightmaps_and_use_unit_diffuse_scale() {
    let mtoon = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        metallic: 0.9,
        transmission_factor: 0.6,
        mtoon: Some(Box::new(MToonDescriptor::default())),
        ..Default::default()
    };
    assert!(accepts_lightmap_receiver(&mtoon));
    assert_eq!(material_diffuse_scale(&mtoon), 1.0);

    let pbr = Material3dDescriptor {
        shading_model: ShadingModel3d::Pbr,
        metallic: 0.9,
        transmission_factor: 0.6,
        ..Default::default()
    };
    assert!(accepts_lightmap_receiver(&pbr));
    assert!((material_diffuse_scale(&pbr) - 0.04).abs() < 1e-6);

    let unlit = Material3dDescriptor {
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    };
    assert!(!accepts_lightmap_receiver(&unlit));
}

#[test]
fn repeated_placements_rejected_before_expansion() {
    let mesh = Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            [0, 1, 2].repeat(4096),
            Default::default(),
        )
        .unwrap(),
    );
    let material = Arc::new(Material3dDescriptor::default());
    let placement = || MeshPlacement {
        frame: Frame {
            row: 0,
            world: Affine3A::IDENTITY,
            moving: false,
            visible: true,
            layers: RenderLayers::DEFAULT,
        },
        id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        binding: None,
        casts_shadows: true,
        receives_shadows: true,
        color: Vec4::ONE,
    };
    let mut plan = BakePlan::default();
    plan.stage(&mesh, &material, placement(), true, &|| false)
        .unwrap();
    assert!(plan.placements.is_empty());
    let result =
        (0..4096).try_for_each(|_| plan.stage(&mesh, &material, placement(), false, &|| false));
    assert!(result.is_err());
    assert!(plan.placements.len() > 1);
    assert!(plan.bytes <= WORKING_LIMIT);
    assert!(plan.charge(usize::MAX, 2).is_err());
}
#[test]
fn finite_large_triangle_retains_unit_normal() {
    let (_, normal) = geometry([Vec3::ZERO, Vec3::X * 1e30, Vec3::Y * 1e30]).unwrap();
    assert_eq!(normal, Vec3::Z);
    assert!(uv_area([Vec2::ZERO, Vec2::splat(0.5), Vec2::ONE]).is_none());
}

#[test]
fn degenerate_receivers_do_not_consume_pages_and_planning_stops_early() {
    let mut plan = BakePlan::default();
    let material = Arc::new(Material3dDescriptor::default());
    let good = Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap(),
    );
    let bad = Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::X * 2.],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap(),
    );
    for row in 0..8 {
        let placement = MeshPlacement {
            frame: Frame {
                row,
                world: Affine3A::IDENTITY,
                moving: false,
                visible: true,
                layers: RenderLayers::DEFAULT,
            },
            id: format!("00000000-0000-4000-8000-{row:012}")
                .parse()
                .unwrap(),
            binding: Some(Default::default()),
            casts_shadows: true,
            receives_shadows: true,
            color: Vec4::ONE,
        };
        plan.stage(
            if row == 0 { &good } else { &bad },
            &material,
            placement,
            true,
            &|| false,
        )
        .unwrap();
    }
    let mut report = crate::BakeLightingReport {
        schema_version: 1,
        ok: false,
        interrupted: false,
        dry_run: true,
        mode: crate::BakeLightingMode::MixedShadowmask,
        directional_lightmaps: false,
        include_direct: false,
        samples: 1,
        bounces: 1,
        atlas_size: 2048,
        effective_atlas_size: 2048,
        elapsed_ms: 0,
        probe_count: 0,
        atlas_texel_coverage: 0,
        scenes: vec![],
        diagnostics: vec![],
    };
    assert_eq!(plan.admit_atlas(&report, &[], &|| false).unwrap().len(), 1);
    assert!(matches!(
        plan.admit_atlas(&report, &[], &|| true),
        Err(BakeError::Interrupted)
    ));
    let id = plan.layers.keys().next().unwrap().0;
    for i in 1..10 {
        plan.layers.insert((id, i), RenderLayers::DEFAULT);
    }
    assert!(
        plan.admit_atlas(&report, &[], &|| panic!(
            "oversized set reached light planning"
        ))
        .is_err()
    );
    report.directional_lightmaps = true;
    report.effective_atlas_size = 1024;
    let polls = std::cell::Cell::new(0);
    assert!(
        plan.admit_atlas(&report, &[], &|| {
            polls.set(polls.get() + 1);
            false
        })
        .is_err()
    );
    assert_eq!(polls.get(), 8);
}

#[cfg(feature = "baozi-importer")]
#[test]
fn next_scene_revalidates_companion_before_decoded_mesh_hit() {
    use std::fs;
    const ALBEDO_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xb8,
        0x1d, 0xa7, 0xfd, 0x1f, 0x00, 0x05, 0xe0, 0x02, 0x64, 0x73, 0x39, 0x52, 0xcf, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    const EDITED_ALBEDO_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x50,
        0x9e, 0x72, 0xef, 0x3f, 0x00, 0x05, 0x08, 0x02, 0x95, 0xdc, 0x8f, 0x90, 0xfb, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Example'\nversion='0.1.0'\n",
    )
    .unwrap();
    for (i,(file,importer,bytes)) in [("panel.obj","nara.baozi",b"mtllib panel.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nusemtl Paint\nf 1/1 2/2 3/3\n".as_slice()),("panel.mtl","nara.raw",b"newmtl Paint\nKd 1 1 1\nmap_Kd color.png\n"),("color.png","nara.image",ALBEDO_PNG)].into_iter().enumerate(){
 fs::write(assets.join(file),bytes).unwrap();fs::write(assets.join(format!("{file}.meta")),format!(r#"(id:"a3f0ba10-0100-7000-8000-{i:012}",importer:"{importer}",settings:())"#)).unwrap();
 }
    let index = Inspection::open(root).unwrap();
    let mut products = Products::new(&index, root, &|| false);
    let id = "a3f0ba10-0100-7000-8000-000000000000".parse().unwrap();
    products.begin_scene();
    products
        .product(AssetProductRef::primary(id), NpakEntryKind::Model, |_| {
            Ok(())
        })
        .unwrap();
    let [mesh, image] = [NpakEntryKind::Mesh, NpakEntryKind::Image].map(|kind| {
        products.bundles[&id]
            .0
            .products()
            .find(|p| p.kind == kind)
            .unwrap()
            .reference
    });
    let original = products.mesh(mesh).unwrap();
    let pixels = products.image(image).unwrap();
    fs::write(assets.join("color.png"), EDITED_ALBEDO_PNG).unwrap();
    products.begin_scene();
    assert!(!Arc::ptr_eq(&original, &products.mesh(mesh).unwrap()));
    assert_ne!(pixels.pixels(), products.image(image).unwrap().pixels());
}
