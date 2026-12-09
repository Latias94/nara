#![cfg(feature = "baozi-importer")]

use std::{fmt::Write, fs};

use nara_asset::{
    AssetProductRef, NpakEntryKind,
    cooked::NpakArchive,
    model::{MeshAsset, ModelAsset},
};
use nara_import_baozi::optimize::{
    convex_collision_kind, convex_collision_product, decode_convex_hulls, lod_mesh_product,
};
use nara_project::workflow::{ProjectTrust, delivery::cook_project};

const MODEL: &str = "0193a100-1111-7000-8000-000000000281";

#[test]
fn cook_publishes_configured_lods_and_convex_collision_and_rekeys_the_cache() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Geometry Cook'\nversion='0.1.0'\n[delivery]\nassets=['{MODEL}']\n"
        ),
    )
    .unwrap();
    let side = 12_u16;
    let mut source = String::new();
    for y in 0..=side {
        for x in 0..=side {
            let z = f32::from(x) * f32::from(y) * 0.0005;
            writeln!(source, "v {x} {y} {z}").unwrap();
        }
    }
    for y in 0..side {
        for x in 0..side {
            let a = 1 + y * (side + 1) + x;
            let b = a + 1;
            let c = a + side + 1;
            let d = c + 1;
            writeln!(source, "f {a} {b} {d}\nf {a} {d} {c}").unwrap();
        }
    }
    fs::write(root.join("assets/terrain.obj"), source).unwrap();
    let configure = |settings: &str| {
        fs::write(
            root.join("assets/terrain.obj.meta"),
            format!("AssetMeta(id:\"{MODEL}\", importer:\"nara.baozi\", settings:{settings})"),
        )
        .unwrap();
    };
    let cook = || cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let inspect = |archive: &NpakArchive| {
        let model = ModelAsset::from_cooked(
            &archive
                .read_product_kind(
                    AssetProductRef::primary(MODEL.parse().unwrap()),
                    NpakEntryKind::Model,
                )
                .unwrap(),
        )
        .unwrap();
        model
            .nodes()
            .iter()
            .flat_map(|node| &node.primitives)
            .next()
            .unwrap()
            .mesh
    };
    configure("()");
    let standard = cook();
    assert_eq!(standard.cache_misses, 1);
    let plain = NpakArchive::open(standard.archive).unwrap();
    let mesh = inspect(&plain);
    let lod = lod_mesh_product(mesh, 0);
    let collision = convex_collision_product(mesh);
    assert!(plain.read_product_kind(lod, NpakEntryKind::Mesh).is_err());
    assert!(
        plain
            .read_product_kind(collision, convex_collision_kind())
            .is_err()
    );
    drop(plain);
    for (ratios, level_counts) in [
        (
            "[(target_triangle_ratio:0.5), (target_triangle_ratio:0.25)]",
            [144, 72],
        ),
        (
            "[(target_triangle_ratio:0.75), (target_triangle_ratio:0.5)]",
            [216, 144],
        ),
    ] {
        configure(&format!(
            "(geometry:(vertex_cache:true, auto_lod:{ratios}, vhacd:Some((resolution:16, max_convex_hulls:2))))"
        ));
        let cold = cook();
        assert_eq!((cold.cache_hits, cold.cache_misses), (0, 1));
        let bytes = fs::read(&cold.archive).unwrap();
        let archive = NpakArchive::open(&cold.archive).unwrap();
        assert_eq!(inspect(&archive), mesh);
        for (level, triangles) in level_counts.into_iter().enumerate() {
            let bytes = archive
                .read_product_kind(lod_mesh_product(mesh, level), NpakEntryKind::Mesh)
                .unwrap();
            let simplified = MeshAsset::from_cooked(&bytes).unwrap();
            assert_eq!(simplified.indices().len() / 3, triangles);
        }
        let hulls = decode_convex_hulls(
            &archive
                .read_product_kind(collision, convex_collision_kind())
                .unwrap(),
        )
        .unwrap();
        assert!(!hulls.is_empty() && hulls.iter().all(|hull| hull.is_convex()));
        drop(archive);
        let warm = cook();
        assert_eq!((warm.cache_hits, warm.cache_misses), (1, 0));
        assert_eq!(fs::read(&warm.archive).unwrap(), bytes);
    }
}
