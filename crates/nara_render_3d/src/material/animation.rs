use super::{MaterialParameterValue, ShaderMaterial3d};
use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::model::Material3dDescriptor;
use nara_ecs::{Entity, World};
use nara_render_data::{
    MaterialAnimationTarget as Target, MaterialParameterValue as Value,
    material_animation::{MaterialBinding, ShaderOverrides, register_material_animation},
};
use nara_render_data_3d::StandardMaterial;

/// Installs the material property writer independently of the render host.
#[derive(Clone, Copy, Default, Debug)]
pub struct Material3dPropertyAnimationPlugin;

impl Plugin for Material3dPropertyAnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.material3d-property-animation"),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data_3d::material_animation::register_standard_material_animation(app)?;
        register_material_animation(app, "3d.shader", read_material)
    }
}

fn read_material(world: &World, entity: Entity, target: &Target) -> MaterialBinding {
    let shader = world.get::<ShaderMaterial3d>(entity);
    if let Target::ShaderParameter(id) = target {
        let candidate;
        let shader = if let Some(shader) = shader {
            shader
        } else {
            let Some(slot) = world.get::<StandardMaterial>(entity).map(|m| &m.0) else {
                return MaterialBinding::Unhandled;
            };
            let Some(desc) = nara_render_data_3d::render_assets3d::material_descriptor(world, slot)
            else {
                return MaterialBinding::Waiting;
            };
            let Some(binding) = &desc.custom_shader else {
                return MaterialBinding::Unhandled;
            };
            candidate = match ShaderMaterial3d::descriptor_candidate(world, binding) {
                Ok(Some(shader)) => shader,
                Ok(None) => return MaterialBinding::Waiting,
                Err(_) => return MaterialBinding::Invalid,
            };
            &candidate
        };
        return shader
            .parameter_values()
            .and_then(|values| values.get(id))
            .map_or(MaterialBinding::Invalid, |v| {
                MaterialBinding::Bound(semantic(v))
            });
    }
    if shader.is_none() || world.get::<StandardMaterial>(entity).is_some() {
        return MaterialBinding::Unhandled;
    }
    MaterialBinding::surface(target, &Material3dDescriptor::default())
}

fn semantic(value: &MaterialParameterValue) -> Value {
    match *value {
        MaterialParameterValue::F32(v) => Value::F32(v),
        MaterialParameterValue::I32(v) => Value::I32(v),
        MaterialParameterValue::U32(v) => Value::U32(v),
        MaterialParameterValue::Vec2(v) => Value::Vec2(v.into()),
        MaterialParameterValue::Vec3(v) => Value::Vec3(v.into()),
        MaterialParameterValue::Vec4(v) => Value::Vec4(v.into()),
    }
}

fn compatible(value: Value, old: &MaterialParameterValue) -> Option<MaterialParameterValue> {
    let new = match value {
        Value::F32(v) => MaterialParameterValue::F32(v),
        Value::I32(v) => MaterialParameterValue::I32(v),
        Value::U32(v) => MaterialParameterValue::U32(v),
        Value::Vec2(v) => MaterialParameterValue::Vec2(v.to_array()),
        Value::Vec3(v) => MaterialParameterValue::Vec3(v.to_array()),
        Value::Vec4(v) => MaterialParameterValue::Vec4(v.to_array()),
        Value::Color(c) => MaterialParameterValue::Vec4([c.r, c.g, c.b, c.a]),
    };
    (new.kind() == old.kind()).then_some(new)
}

impl ShaderMaterial3d {
    /// Detaches the typed uniform only for compatible overrides on the resolved generation.
    pub(crate) fn animated(&self, overrides: &ShaderOverrides) -> Option<Self> {
        self.validate_live_parameters().ok()?;
        let values = overrides.shader_values(self.parameter_values()?, semantic, compatible)?;
        let mut snapshot = self.clone();
        snapshot.set_parameter_values(values).ok()?;
        Some(snapshot)
    }
}

#[test]
fn descriptor_parameter_waits_for_shader_and_defers_to_explicit_ecs_material() {
    use crate::Shader3dAsset;
    use nara_asset::{
        AssetProductRef, AssetServer, Assets,
        model::{
            CustomShaderBinding3d, CustomShaderParamValue3d, CustomShaderTexture3d, Material3dAsset,
        },
    };
    let mut world = World::new();
    let product = AssetProductRef::from_bytes([35; 32]).unwrap();
    let image = AssetProductRef::from_bytes([36; 32]).unwrap();
    let mut server = AssetServer::default();
    let handle = server.reserve_product::<Shader3dAsset>(product).unwrap();
    world.insert_resource(server);
    let binding = CustomShaderBinding3d {
        shader: product,
        interface_digest: None,
        parameters: [("tint".into(), CustomShaderParamValue3d::Vec4([0.75; 4]))].into(),
        textures: vec![CustomShaderTexture3d {
            slot: 0,
            texture: image.into(),
            sampler: Default::default(),
        }],
    };
    let asset = Material3dAsset::new(Material3dDescriptor {
        custom_shader: Some(Box::new(binding)),
        ..Default::default()
    })
    .unwrap();
    let entity = world
        .spawn(StandardMaterial::from_asset(std::sync::Arc::new(asset)))
        .id();
    // NMAT uses the field name, animation uses its stable reflected ID.
    let target = Target::ShaderParameter("field.0".into());
    assert!(matches!(
        read_material(&world, entity, &target),
        MaterialBinding::Waiting
    ));
    let cooked =
        Shader3dAsset::from_cooked(include_bytes!("../../tests/fixtures/tint.nm3s")).unwrap();
    world
        .get_resource_or_init::<Assets<Shader3dAsset>>()
        .insert(handle, cooked.clone());
    assert!(
        matches!(read_material(&world,entity,&target),MaterialBinding::Bound(Value::Vec4(v)) if v.to_array()==[0.75;4])
    );
    world
        .entity_mut(entity)
        .insert(ShaderMaterial3d::from_cooked(&cooked));
    assert!(matches!(
        read_material(&world, entity, &target),
        MaterialBinding::Invalid
    ));
}
