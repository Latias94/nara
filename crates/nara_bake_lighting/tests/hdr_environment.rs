#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, ImportedBundle, NpakEntryKind,
    image::{ImageFormat, encode_rgb32f_hdr, encode_rgba32f_exr, f16_to_f32},
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
};
use nara_bake_lighting::{BakeLightingOptions, bake_project_lighting};
use nara_cook::{
    delivery::{DeliveryError, cook_project_with_importers, default_importers},
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{AssetId, Color, EntityUuid, UVec3, Vec2, Vec3};
use nara_reflect::{ComponentTypeId, PackedU32, Schema};
use nara_render_data_3d::{
    AmbientCubeGrid3d, IrradianceProbe3d, LightCookie3d, Lightmap3dSource, LightmapAtlas3d,
    LightmapUvRect,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::{CameraSource, DirectionalLight, EnvironmentMapSource, Mesh3d, StandardMaterial},
    cooked::{CookedRegistry, CookedScene},
    spatial::Transform,
};

const SCENE: &str = "0193a100-1111-7000-8000-000000000751";

fn entity(value: u8) -> EntityUuid {
    format!("0193a100-1111-7000-8000-0000000007{value:02x}")
        .parse()
        .unwrap()
}

fn asset(value: u8) -> AssetId {
    format!("0193a100-1111-7000-8000-0000000008{value:02x}")
        .parse()
        .unwrap()
}

fn primary(value: u8) -> AssetProductRef {
    AssetProductRef::primary(asset(value))
}

fn registry() -> CookedRegistry {
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    registry
        .register::<AmbientCubeGrid3d>()
        .unwrap()
        .register::<LightmapAtlas3d>()
        .unwrap()
        .register::<Lightmap3dSource>()
        .unwrap()
        .register::<IrradianceProbe3d>()
        .unwrap()
        .register::<LightCookie3d>()
        .unwrap()
        .register::<nara_render_data::RenderLayers>()
        .unwrap();
    registry
}

fn build_asymmetric_hdr_panorama(width: u32, height: u32) -> (Vec<[f32; 3]>, Vec<[f32; 4]>) {
    // Equirectangular convention in environment.rs:
    //   u = atan2(dir.z, dir.x) / TAU + 0.5
    //   v = acos(dir.y) / PI
    // Bright directional sun (radiance = [12.0, 6.0, 2.0]) on the +X upper hemisphere
    // (u in 0.35..0.65, v in 0.0..0.45), dim cool sky ([0.15, 0.2, 0.3]) everywhere else.
    let mut rgb = Vec::with_capacity((width * height) as usize);
    let mut rgba = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        let v = (y as f32 + 0.5) / height as f32;
        for x in 0..width {
            let u = (x as f32 + 0.5) / width as f32;
            let pixel = if (0.35..=0.65).contains(&u) && v <= 0.45 {
                [12.0_f32, 6.0, 2.0]
            } else {
                [0.15, 0.2, 0.3]
            };
            rgb.push(pixel);
            rgba.push([pixel[0], pixel[1], pixel[2], 1.0]);
        }
    }
    (rgb, rgba)
}

fn write_product(root: &Path, label: &str, id: u8, bytes: &[u8]) {
    let asset_id = asset(id);
    let path = root.join(format!("assets/{label}-{id}.fixture"));
    fs::write(&path, bytes).unwrap();
    fs::write(
        path.with_extension("fixture.meta"),
        format!(r#"AssetMeta(id: "{asset_id}", importer: "fixture.{label}", settings: ())"#),
    )
    .unwrap();
}

fn cook_with_hdr(root: &Path) -> Result<(), DeliveryError> {
    let mut importers = default_importers().unwrap();
    for (label, kind) in [
        ("mesh", NpakEntryKind::Mesh),
        ("material", NpakEntryKind::Material3d),
    ] {
        importers
            .register_path_independent_adapter(
                format!("fixture.{label}"),
                "1",
                move |bytes, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        kind,
                        bytes.to_vec(),
                        Vec::new(),
                    ))
                },
            )
            .unwrap();
    }
    cook_project_with_importers(root, ProjectTrust::Untrusted, importers, || false, |_| {})
        .map(|_| ())
}

#[test]
fn asymmetric_hdr_and_exr_environments_bake_linear_radiance_above_one_without_runtime_fallback() {
    let (rgb, rgba) = build_asymmetric_hdr_panorama(64, 32);
    let hdr_bytes = encode_rgb32f_hdr(64, 32, &rgb).unwrap();
    let exr_bytes = encode_rgba32f_exr(64, 32, &rgba).unwrap();

    for (ext, env_bytes) in [("hdr", hdr_bytes), ("exr", exr_bytes)] {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let assets = root.join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::create_dir_all(root.join(".nara")).unwrap();
        fs::write(
            root.join("nara.toml"),
            format!(
                "[project]\nname = 'HdrBake'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n"
            ),
        )
        .unwrap();

        // Write source .hdr / .exr + nara.hdr-image sidecar.
        let env_id = asset(21);
        let env_file = assets.join(format!("sky.{ext}"));
        fs::write(&env_file, &env_bytes).unwrap();
        fs::write(
            assets.join(format!("sky.{ext}.meta")),
            format!(
                r#"AssetMeta(id: "{env_id}", importer: "nara.hdr-image", settings: (panorama: true))"#
            ),
        )
        .unwrap();

        // Simple upward-facing receiver floor (y = 0) with unit white diffuse albedo.
        let floor_mesh = MeshAsset::new(
            vec![
                Vec3::new(-2.0, 0.0, 2.0),
                Vec3::new(2.0, 0.0, 2.0),
                Vec3::new(2.0, 0.0, -2.0),
                Vec3::new(-2.0, 0.0, -2.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
                tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
                ..Default::default()
            },
        )
        .unwrap();
        let white_mat = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            ..Default::default()
        })
        .unwrap();
        write_product(root, "mesh", 1, &floor_mesh.encode_cooked().unwrap());
        write_product(root, "material", 2, &white_mat.encode_cooked().unwrap());

        let mut scene = SceneDocument::new(SCENE.parse().unwrap());
        let mut floor = SceneEntity::new(entity(1), "Floor");
        floor.set(&Transform::IDENTITY).unwrap();
        floor.set(&Mesh3d::product(primary(1))).unwrap();
        floor.set(&StandardMaterial::product(primary(2))).unwrap();
        floor
            .set(&Lightmap3dSource {
                uv_rect: LightmapUvRect::new(Vec2::splat(0.125), Vec2::splat(0.75)).unwrap(),
                ..Default::default()
            })
            .unwrap();
        scene.entities.push(floor);

        let mut camera = SceneEntity::new(entity(2), "HdrCamera");
        camera.set(&CameraSource::pbr_3d()).unwrap();
        camera
            .set(&EnvironmentMapSource { image: primary(21) })
            .unwrap();
        scene.entities.push(camera);

        let mut probe = SceneEntity::new(entity(3), "Probe");
        probe
            .set(&Transform::from_translation(Vec3::new(0.0, 1.5, 0.0)))
            .unwrap();
        probe.set(&IrradianceProbe3d::default()).unwrap();
        scene.entities.push(probe);

        let mut grid = SceneEntity::new(entity(4), "AmbientGrid");
        grid.set(&AmbientCubeGrid3d {
            min: Vec3::new(-0.5, 1.2, -0.5),
            max: Vec3::new(0.5, 2.2, 0.5),
            resolution: UVec3::new(1, 1, 1),
            irradiance: PackedU32(vec![0; 6]),
            ..Default::default()
        })
        .unwrap();
        scene.entities.push(grid);

        // Cook checks exact texture roles even on a zero-intensity light.
        let mut dummy_light = SceneEntity::new(entity(5), "CookieCheckLight");
        dummy_light
            .set(
                &Transform::from_translation(Vec3::Y * 5.0)
                    .try_looking_at(Vec3::ZERO, Vec3::Z)
                    .unwrap(),
            )
            .unwrap();
        dummy_light
            .set(&DirectionalLight {
                intensity: 0.0,
                shadows_enabled: false,
                ..Default::default()
            })
            .unwrap();
        dummy_light
            .set(&LightCookie3d::from_asset(primary(21)))
            .unwrap();
        scene.entities.push(dummy_light);

        let mut schemas = builtin_component_schemas().unwrap();
        schemas.extend(builtin_subsystem_schemas().unwrap());
        fs::write(
            assets.join("hdr.scene.ron"),
            scene.to_ron_with(&schemas).unwrap(),
        )
        .unwrap();
        fs::write(
            assets.join("hdr.scene.ron.meta"),
            format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();

        let error = cook_with_hdr(root).unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::RequiresRgba8 {
            reference, actual: ImageFormat::Rgba16Float,
        } if *reference == primary(21)),
            "{ext}: {error:?}"
        );

        // Keep the panorama on the camera. Only the cookie use is invalid.
        scene
            .entities
            .last_mut()
            .unwrap()
            .components
            .remove(&ComponentTypeId::new(LightCookie3d::COMPONENT_ID));
        fs::write(
            assets.join("hdr.scene.ron"),
            scene.to_ron_with(&schemas).unwrap(),
        )
        .unwrap();
        cook_with_hdr(root).unwrap();
        let report = bake_project_lighting(
            root,
            &BakeLightingOptions {
                samples: 256,
                bounces: 0,
                atlas_size: 64,
                ..Default::default()
            },
            || false,
        );
        assert!(report.ok, "{ext} bake failed: {:?}", report.diagnostics);
        assert!(
            report.scenes[0].unbaked_environments.is_empty(),
            "{ext} must NOT fall back to Environment::Runtime: {:?}",
            report.scenes[0].unbaked_environments
        );

        let baked_bytes = fs::read(root.join(&report.scenes[0].output)).unwrap();
        let cooked = CookedScene::parse(&baked_bytes).unwrap();
        let prepared = cooked.prepare(&registry()).unwrap();

        // 1. Lightmap atlas receives HDR radiance > 1.0 (not clamped to 1.0!) and keeps warm R > G > B.
        let lightmap = prepared
            .row(entity(1))
            .unwrap()
            .get::<Lightmap3dSource>()
            .unwrap();
        assert!(lightmap.replaces_diffuse_ibl, "{ext}");
        let atlas = prepared
            .row(lightmap.atlas.unwrap())
            .unwrap()
            .get::<LightmapAtlas3d>()
            .unwrap();
        let center_px = atlas.half_pixels(0)[32 * 64 + 32];
        let atlas_rgb = Vec3::new(
            f16_to_f32(center_px[0]),
            f16_to_f32(center_px[1]),
            f16_to_f32(center_px[2]),
        );
        assert!(
            atlas_rgb.x > 1.5 && atlas_rgb.x > atlas_rgb.y * 1.4 && atlas_rgb.y > atlas_rgb.z * 1.4,
            "{ext}: expected HDR atlas irradiance > 1.5 with warm sun tint, got {atlas_rgb:?}"
        );

        // 2. IrradianceProbe3d SH receives directional HDR radiance > 1.0 toward +X sun vs -X shadow!
        let baked_probe = prepared
            .row(entity(3))
            .unwrap()
            .get::<IrradianceProbe3d>()
            .unwrap();
        let toward_sun = baked_probe.sh.evaluate(Vec3::X);
        let away_from_sun = baked_probe.sh.evaluate(Vec3::NEG_X);
        assert!(
            toward_sun.x > 2.5,
            "{ext}: expected SH(+X) > 2.5 from HDR sun, got {toward_sun:?}"
        );
        assert!(
            toward_sun.x > away_from_sun.x * 2.0,
            "{ext}: expected strong directional asymmetry SH(+X)={toward_sun:?} vs SH(-X)={away_from_sun:?}"
        );

        // 3. AmbientCubeGrid3d receives non-zero directional energy with +X face brighter than -X face.
        let baked_grid = prepared
            .row(entity(4))
            .unwrap()
            .get::<AmbientCubeGrid3d>()
            .unwrap();
        assert!(baked_grid.enabled && baked_grid.is_valid(), "{ext}");
        let decode_rgbe9 = |word: u32| -> Vec3 {
            let exp = ((word >> 27) as i32) - 15 - 9;
            let scale = 2.0_f32.powi(exp);
            Vec3::new(
                (word & 0x1FF) as f32 * scale,
                ((word >> 9) & 0x1FF) as f32 * scale,
                ((word >> 18) & 0x1FF) as f32 * scale,
            )
        };
        let pos_x = decode_rgbe9(baked_grid.irradiance.0[0]);
        let neg_x = decode_rgbe9(baked_grid.irradiance.0[1]);
        assert!(
            pos_x.x > 2.0 && pos_x.x > neg_x.x * 2.0,
            "{ext}: expected AmbientCubeGrid +X ({pos_x:?}) > 2.0 and >> -X ({neg_x:?})"
        );
    }
}
