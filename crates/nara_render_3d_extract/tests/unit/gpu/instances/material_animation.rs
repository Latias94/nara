use super::*;
use crate::material::{
    Material3dPropertyAnimationPlugin, Material3dShaderAsset, MaterialParameterValue,
    MaterialParameters, StandardMaterial3d,
};
use nara_animation::{Easing, Tween3d, TweenPlugin};
use nara_render_data::{
    MaterialAnimationTarget as Target, MaterialParameterOverrides as Overrides,
    MaterialParameterValue as Value,
};
use std::time::Duration;

#[derive(MaterialParameters)]
struct Flash {
    damage_flash: f32,
}

const HOOK: &str = "fn lighting_custom(input: LightingCustomInput) -> vec3f {return vec3f(material_parameters.damage_flash);}";

#[test]
fn material_tween_isolates_shared_asset_and_cached_draw_surfaces() {
    let mut app = nara_app::App::new();
    app.add_plugins((TweenPlugin, Material3dPropertyAnimationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<Material3dAsset>>();
    let original = Material3dDescriptor {
        roughness: 0.75,
        metallic: 0.125,
        ..Default::default()
    };
    world
        .resource_mut::<Assets<Material3dAsset>>()
        .insert(handle, Material3dAsset::new(original.clone()).unwrap());
    let base = StandardMaterial::handle(handle);
    let shader = Material3d::from_parameters(HOOK, &Flash { damage_flash: 0.25 }).unwrap();
    let mesh = Mesh3d::from_mesh(Arc::new(triangle(MeshAttributes::default())));
    let step = Duration::from_millis(25);
    let tween = Tween3d::new(step * 4, Easing::Linear)
        .with_material_parameter("damage_flash", 1.0_f32, 0.0_f32)
        .with_material_base_color(Color::BLACK, Color::WHITE)
        .with_material_emissive(Color::BLACK, Color::rgba(4.0, 2.0, 1.0, 1.0))
        .with_material_metallic(0.0, 1.0)
        .with_material_roughness(1.0, 0.0);
    let a = world
        .spawn((mesh.clone(), base.clone(), shader.clone(), tween))
        .id();
    let b = world.spawn((mesh, base, shader)).id();
    let mut table = InstanceTable::default();
    refresh(&mut table, world);
    let slot =
        |table: &InstanceTable, entity| table.draws[table.authored_slot(entity).unwrap()].material;
    assert_eq!(slot(&table, a), slot(&table, b));
    for progress in [0.25, 0.5] {
        app.step_fixed(step).unwrap();
        let world = app.world();
        let fields = world.get::<Overrides>(a).unwrap();
        assert_eq!(
            fields.get(&Target::Roughness),
            Some(Value::F32(1.0 - progress))
        );
        assert_eq!(fields.get(&Target::Metallic), Some(Value::F32(progress)));
        assert_eq!(
            fields.get(&Target::Emissive),
            Some(Value::Vec3(Vec3::new(4.0, 2.0, 1.0) * progress))
        );
        assert!(world.get::<Overrides>(b).is_none());
        refresh(&mut table, world);
        assert_ne!(slot(&table, a), slot(&table, b));
        for (entity, flash) in [(a, 1.0 - progress), (b, 0.25)] {
            let index = slot(&table, entity);
            let extracted = table.materials.get(index);
            let base = extracted.custom.as_ref().unwrap();
            let animated = extracted.apply_parameters(base);
            let custom = animated.as_ref().unwrap_or(base);
            assert_eq!(
                custom.parameter_values().unwrap()["damage_flash"],
                MaterialParameterValue::F32(flash)
            );
            let surface = if entity == a {
                fields.surface().apply(&original).into_owned()
            } else {
                original.clone()
            };
            let expected = crate::material::surface::pack_surface(
                extracted.images.surface_data(&surface),
                StandardMaterial3d::default().key(),
            );
            assert_eq!(
                bytemuck::bytes_of(&table.materials.surfaces[index]),
                bytemuck::bytes_of(&expected)
            );
            assert_eq!(
                world
                    .get::<Material3d>(entity)
                    .unwrap()
                    .read_parameters::<Flash>()
                    .unwrap()
                    .damage_flash,
                0.25
            );
        }
        let shared = world
            .resource::<Assets<Material3dAsset>>()
            .get(handle)
            .unwrap();
        assert_eq!(shared.descriptor().roughness, 0.75);
        assert_eq!(shared.descriptor().base_color, original.base_color);
    }
    app.world_mut()
        .unwrap()
        .get_mut::<Tween3d>(a)
        .unwrap()
        .cancel();
    app.step_fixed(step).unwrap();
    refresh(&mut table, app.world());
    assert_eq!(slot(&table, a), slot(&table, b));
    assert!(app.world().get::<Overrides>(a).is_none());
}

#[derive(MaterialParameters)]
struct Original {
    other: f32,
    damage_flash: f32,
}

#[derive(MaterialParameters)]
struct Renamed {
    #[material(id = "damage_flash")]
    intensity: f32,
}

#[derive(MaterialParameters)]
struct Changed {
    damage_flash: u32,
}

#[test]
fn live_material_reload_matches_semantic_ids_and_rejects_changed_types() {
    let mut world = World::new();
    let handle = allocate_anonymous_handle().unwrap();
    let shader = |layout: Option<crate::material::MaterialParameterLayout>| {
        Material3dShaderAsset::from_compiled(nara_pbr_shader::compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f {return input.shaded_color;}",
            layout.as_ref(),Material3dOptions::default()).unwrap())
    };
    let mut assets = Assets::default();
    assets.insert(handle, shader(Some(Original::parameter_layout().unwrap())));
    let authored = Material3d::from_live_asset_parameters(
        handle,
        &assets,
        &Original {
            other: 0.5,
            damage_flash: 0.125,
        },
    )
    .unwrap();
    world.insert_resource(assets);
    let mut overrides = Overrides::default();
    overrides
        .set(
            Target::ShaderParameter("damage_flash".into()),
            Value::F32(0.75),
        )
        .unwrap();
    let mut snapshots = LiveMaterialSnapshots::default();
    for (layout, compatible) in [
        (Some(Renamed::parameter_layout().unwrap()), true),
        (None, false),
        (Some(Changed::parameter_layout().unwrap()), false),
        (Some(Flash::parameter_layout().unwrap()), true),
    ] {
        world
            .resource_mut::<Assets<Material3dShaderAsset>>()
            .insert(handle, shader(layout));
        snapshots.begin();
        let resolved = snapshots.resolve(&world, Some(&authored)).unwrap();
        let animated = resolved.animated(&overrides.shader_overrides());
        assert_eq!(animated.is_some(), compatible);
        if let Some(snapshot) = animated {
            assert_eq!(
                snapshot.parameter_values().unwrap()["damage_flash"],
                MaterialParameterValue::F32(0.75)
            );
        }
        snapshots.finish();
    }
}

#[test]
fn reflected_material_animation_never_moves_flash_to_glow() {
    let shader = |members: &str| {
        let source = format!(
            "struct MaterialParameters {{ {members} }};
            @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
            fn lighting_custom(input: LightingCustomInput) -> vec3f {{
                return vec3f(material_parameters.glow);
            }}"
        );
        Material3dShaderAsset::from_compiled(
            nara_pbr_shader::compile_material_3d(&source, None, Material3dOptions::default())
                .unwrap(),
        )
    };
    let mut world = World::new();
    let mut assets = Assets::default();
    let handle = allocate_anonymous_handle().unwrap();
    assets.insert(handle, shader("flash: f32, glow: f32"));
    let authored = Material3d::from_live_asset_with_values(
        handle,
        &assets,
        [
            ("field.0".into(), MaterialParameterValue::F32(0.25)),
            ("field.1".into(), MaterialParameterValue::F32(0.5)),
        ]
        .into(),
    )
    .unwrap();
    world.insert_resource(assets);
    let mut overrides = Overrides::default();
    overrides
        .set(Target::ShaderParameter("field.0".into()), Value::F32(1.0))
        .unwrap();
    let mut snapshots = LiveMaterialSnapshots::default();
    for members in ["glow: f32", "glow: f32, flash: f32"] {
        world
            .resource_mut::<Assets<Material3dShaderAsset>>()
            .insert(handle, shader(members));
        snapshots.begin();
        let resolved = snapshots.resolve(&world, Some(&authored)).unwrap();
        resolved.validate_live_parameters().unwrap();
        let animated = resolved.animated(&overrides.shader_overrides());
        let selected = animated.as_ref().unwrap_or(resolved);
        let bytes = selected.uniform_data().unwrap();
        assert_eq!(&bytes[..4], &0.5f32.to_le_bytes());
        if members.contains("flash") {
            assert_eq!(&bytes[4..8], &1.0f32.to_le_bytes());
        } else {
            assert!(animated.is_none());
        }
        snapshots.finish();
    }
}
