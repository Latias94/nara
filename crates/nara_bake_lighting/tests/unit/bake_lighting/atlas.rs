use super::*;

#[test]
fn cooked_scene_round_trips_a_2048_rgba16f_lightmap() {
    use nara_reflect::{ComponentSchemaCatalog, Schema};
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        cook::cook_flattened_scene,
        cooked::{CookedRegistry, CookedScene},
    };

    let extent = nara_asset::image::ImageExtent::new(2048, 2048);
    let texel = [0.5, 1.0, 2.0, 1.0];
    let atlas = LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![texel; 2048 * 2048]]).unwrap();
    let mut scene = SceneDocument::new("0193a100-1111-7000-8000-000000000251".parse().unwrap());
    let id = "0193a100-1111-7000-8000-000000000252".parse().unwrap();
    let mut entity = SceneEntity::new(id, "Atlas");
    entity.set(&atlas).unwrap();
    scene.entities.push(entity);
    let catalog =
        ComponentSchemaCatalog::from_components([LightmapAtlas3d::type_schema().unwrap()]).unwrap();
    let cooked = cook_flattened_scene(&scene, &catalog).unwrap();
    drop(scene);
    assert!(cooked.bytes.len() > 32 * 1024 * 1024);

    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<LightmapAtlas3d>()
        .unwrap();
    let scene = CookedScene::parse(&cooked.bytes).unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let decoded = prepared.row(id).unwrap().get::<LightmapAtlas3d>().unwrap();
    assert_eq!(decoded.extent(), extent);
    assert_eq!(decoded.layer_count(), 1);
    assert_eq!(decoded.half_pixels(0), atlas.half_pixels(0));
}

#[test]
fn every_chart_requires_texel_center_coverage() {
    let faces = [
        UvTriangle {
            triangle: 0,
            uv: [Vec2::ZERO, Vec2::X, Vec2::Y],
            chart: 0,
        },
        UvTriangle {
            triangle: 1,
            uv: [
                Vec2::splat(0.95),
                Vec2::new(0.951, 0.95),
                Vec2::new(0.95, 0.951),
            ],
            chart: 1,
        },
    ];
    let Err(error) = rasterize(&faces, 64, &|| false) else {
        panic!("expected an uncovered chart")
    };
    assert!(
        error
            .to_string()
            .contains("chart 1 covers no texel centers")
    );
}

#[test]
fn dilation_keeps_separate_chart_colors_and_a_neutral_boundary() {
    let faces = [
        UvTriangle {
            triangle: 0,
            uv: [Vec2::ZERO; 3],
            chart: 0,
        },
        UvTriangle {
            triangle: 1,
            uv: [Vec2::ZERO; 3],
            chart: 1,
        },
    ];
    let mut texels = vec![None; 25];
    let mut pixels = vec![[0.0; 4]; 25];
    let red = [1.0, 0.0, 0.0, 1.0];
    let blue = [0.0, 0.0, 1.0, 1.0];
    for (face, (index, color)) in [(10, red), (14, blue)].into_iter().enumerate() {
        texels[index] = Some(Texel {
            face,
            bary: Vec2::ZERO,
        });
        pixels[index] = color;
    }
    let dilated = dilate(&faces, 5, &texels, pixels, &|| false).unwrap();
    assert_eq!(&dilated[10..15], &[red, red, [0.0; 4], blue, blue]);
}

#[test]
fn dry_run_rasterizes_without_a_tracer_or_bvh() {
    let face = UvTriangle {
        triangle: usize::MAX,
        uv: [Vec2::ZERO, Vec2::X, Vec2::Y],
        chart: 0,
    };
    let result = bake(
        None,
        &[face],
        &HashMap::new(),
        64,
        LightmapPageLayout::default(),
        &|| false,
    )
    .unwrap();
    assert!(result.covered > 0);
    assert!(result.atlas.is_none());
}
