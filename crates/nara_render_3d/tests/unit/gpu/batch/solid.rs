use super::*;
use crate::{
    Material3dAsset, Material3dDescriptor, StandardMaterial, gpu::instances::MaterialBindingKey,
    material::MaterialLayoutTier,
};
use nara_asset::{
    TextureRef,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{AlphaMode, ShadingModel3d, TextureBinding3d},
};
use nara_render_data::{
    MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
};

fn material(desc: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Material3dAsset::new(desc).unwrap())
}

fn batches(
    scene: &Scene,
    frame: &RenderFramePacket,
    indirect: bool,
) -> Vec<(MaterialBindingKey, usize)> {
    let mut draws = ViewDraws::default();
    let mut pool = MeshPool::default();
    draws.prepare(
        scene,
        frame,
        indirect.then(|| CullAdmission {
            limits: indirect_limits(),
            pool: &mut pool,
            frame: 1,
        }),
        0.0,
    );
    let view = draws.view(frame.views()[0].id).unwrap();
    view.all()
        .iter()
        .map(|batch| {
            assert_eq!(batch.indirect.is_some(), indirect);
            let key = |index: usize| {
                let slot = scene.instances.draws[index].material;
                scene.instances.materials.get(slot).binding_key(slot)
            };
            let binding = key(batch.draw);
            for i in batch.instances.clone() {
                assert_eq!(key(draws.instances[i as usize] as usize), binding);
            }
            (binding, batch.instances.len())
        })
        .collect()
}

#[test]
fn distinct_solid_surfaces_batch_once_per_tier_direct_and_indirect() {
    for (count, mixed) in [(256, false), (1024, false), (512, true)] {
        let mut world = World::new();
        let mesh = geometry::cuboid(Vec3::ONE).unwrap();
        for i in 0..count {
            world.spawn((
                Mesh3d::from_mesh(mesh.clone()),
                material(Material3dDescriptor {
                    base_color: Color::rgb(i as f32 / count as f32, 0.5, 1.0),
                    clearcoat_factor: if mixed && i % 2 == 1 { 1.0 } else { 0.0 },
                    ..Default::default()
                }),
            ));
        }
        let frame = batch_frame(&mut world);
        let mut fixture = BatchFixture::default();
        let scene = fixture.capture(&world, &frame, false);
        assert_eq!(scene.instances.materials.surfaces.len(), count);
        for indirect in [false, true] {
            let result = batches(&scene, &frame, indirect);
            assert_eq!(result.len(), if mixed { 2 } else { 1 });
            assert!(result.contains(&(
                MaterialBindingKey::StockSolid(MaterialLayoutTier::LeanPbr),
                if mixed { 256 } else { count }
            )));
            if mixed {
                assert!(result.contains(&(
                    MaterialBindingKey::StockSolid(MaterialLayoutTier::FullPbr),
                    256
                )));
            }
        }
    }
}

#[test]
fn shared_asset_clearcoat_override_splits_layout_tiers() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap());
    let base = Arc::new(Material3dAsset::default());
    let mut overrides = MaterialParameterOverrides::default();
    overrides
        .set(
            MaterialAnimationTarget::ClearcoatFactor,
            MaterialParameterValue::F32(1.0),
        )
        .unwrap();
    world.spawn((mesh.clone(), StandardMaterial::from_asset(base.clone())));
    world.spawn((mesh, StandardMaterial::from_asset(base), overrides));
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    for indirect in [false, true] {
        let result = batches(&scene, &frame, indirect);
        assert_eq!(result.len(), 2);
        for tier in [MaterialLayoutTier::LeanPbr, MaterialLayoutTier::FullPbr] {
            assert!(result.contains(&(MaterialBindingKey::StockSolid(tier), 1)));
        }
    }
}

fn image() -> TextureRef {
    TextureRef::inline(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 4],
        )
        .unwrap(),
    )
}
fn textured(texture: TextureRef, sampler: SamplerDescriptor) -> StandardMaterial {
    material(Material3dDescriptor {
        base_color_texture: Some(TextureBinding3d {
            texture,
            sampler,
            uv_set: Default::default(),
            uv_transform: Default::default(),
        }),
        ..Default::default()
    })
}

#[test]
fn stock_solid_isolates_masks_textures_samplers_detail_and_mtoon() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap());
    world.spawn((mesh.clone(), StandardMaterial::default()));
    world.spawn((
        mesh.clone(),
        material(Material3dDescriptor {
            alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
            ..Default::default()
        }),
    ));
    world.spawn((mesh.clone(), textured(image(), Default::default())));
    let missing = nara_asset::AssetProductRef::from_bytes([42; 32]).unwrap();
    world.spawn((
        mesh.clone(),
        textured(
            TextureRef::product(missing),
            SamplerDescriptor::NEAREST_CLAMP,
        ),
    ));
    world.spawn((
        mesh.clone(),
        StandardMaterial::default(),
        nara_render_data_3d::DetailLayer3d {
            albedo: Some(image()),
            ..Default::default()
        },
    ));
    for _ in 0..2 {
        world.spawn((
            mesh.clone(),
            material(Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                mtoon: Some(Default::default()),
                ..Default::default()
            }),
        ));
    }
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let result = batches(&scene, &frame, false);
    assert_eq!(result.len(), 7, "{result:?}");
    assert_eq!(
        result
            .iter()
            .filter(|(key, _)| matches!(key, MaterialBindingKey::Textured { .. }))
            .count(),
        3
    );
    assert_eq!(
        result
            .iter()
            .filter(|(key, _)| matches!(key, MaterialBindingKey::MToon(_)))
            .count(),
        2
    );
    assert!(result.iter().any(|(key, _)| matches!(
        key,
        MaterialBindingKey::Textured {
            detail_slot: Some(_),
            ..
        }
    )));
}

#[test]
fn changing_live_material_splits_then_rejoins_the_batch() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap());
    world.spawn((mesh.clone(), StandardMaterial::default()));
    let entity = world.spawn((mesh, StandardMaterial::default())).id();
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    for (expected, next) in [
        (1, StandardMaterial::default()),
        (2, textured(image(), Default::default())),
        (1, StandardMaterial::default()),
    ] {
        world.entity_mut(entity).insert(next);
        let scene = fixture.capture(&world, &frame, false);
        assert_eq!(batches(&scene, &frame, false).len(), expected);
    }
}

#[test]
fn multi_hosts_do_not_share_lods_or_shadow_proxies() {
    use crate::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d};
    let mut world = World::new();
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    for i in 0..4 {
        let mut multi = MultiMesh3d::from_mesh(
            mesh.clone(),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 2]).unwrap(),
        );
        let variant = geometry::quad(Vec2::splat(0.2 + i as f32 * 0.1)).unwrap();
        if i < 2 {
            multi = multi.with_shadow_proxy(variant);
        } else {
            multi.lods.push(MultiMeshLod3d {
                mesh: variant.into(),
                min_distance: 8.,
                max_screen_fraction: None,
            });
        }
        world.spawn((multi, StandardMaterial::default()));
    }
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    for indirect in [false, true] {
        let result = batches(&scene, &frame, indirect);
        assert_eq!(result.len(), 4);
        assert!(result.iter().all(|(_, n)| *n == 2));
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
fn custom_full_layout_keeps_distinct_tier2_specializations() {
    let mut world = World::new();
    let mesh = Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap());
    let shader = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
    )
    .unwrap();
    let base = StandardMaterial::default();
    let mut overrides = MaterialParameterOverrides::default();
    overrides
        .set(
            MaterialAnimationTarget::ClearcoatFactor,
            MaterialParameterValue::F32(1.0),
        )
        .unwrap();
    world.spawn((mesh.clone(), base.clone(), shader.clone()));
    world.spawn((mesh, base, shader, overrides));
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    assert_eq!(
        batches(&scene, &frame, false),
        vec![
            (
                MaterialBindingKey::StockSolid(MaterialLayoutTier::FullPbr),
                1
            );
            2
        ]
    );
}
