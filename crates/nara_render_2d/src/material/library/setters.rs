use std::sync::Arc;

use nara_asset::TextureRef;
use nara_core::{Color, Vec2, Vec3, Vec4};

use super::{Material2dBinding, MaterialBindingError};
use crate::material::{
    __macro_support::{
        MaterialParameterField,
        encase::{ShaderType, UniformBuffer},
        material_parameter_value,
    },
    MaterialDeclarationError,
};

macro_rules! parameter_accessors {
    ($($set:ident, $with:ident, $get:ident: $ty:ty);+ $(;)?) => {$(
        pub fn $set(&mut self, id: &str, value: $ty) -> Result<bool, MaterialBindingError> {
            self.set_field(id, value)
        }

        pub fn $with(mut self, id: &str, value: $ty) -> Result<Self, MaterialBindingError> {
            self.$set(id, value)?;
            Ok(self)
        }

        #[must_use]
        pub fn $get(&self, id: &str) -> Option<$ty> {
            let value = self.parameters().get(id)?;
            if value.kind() != <$ty>::KIND {
                return None;
            }
            <$ty>::from_parameter_value(id, value).ok()
        }
    )+};
}

impl Material2dBinding {
    parameter_accessors! {
        set_f32, with_f32, get_f32: f32;
        set_float, with_float, get_float: f32;
        set_i32, with_i32, get_i32: i32;
        set_u32, with_u32, get_u32: u32;
        set_vec2, with_vec2, get_vec2: Vec2;
        set_vec3, with_vec3, get_vec3: Vec3;
        set_vec4, with_vec4, get_vec4: Vec4;
        set_color, with_color, get_color: Color;
    }

    // The admitted scalar/vector codecs fit in one vec4. Encode only this field
    // using the same encase codec as a complete bind, preserving adjacent padding.
    fn set_field<T: MaterialParameterField>(
        &mut self,
        id: &str,
        value: T,
    ) -> Result<bool, MaterialBindingError> {
        let field = self
            .generation
            .declaration()
            .parameters()
            .fields()
            .iter()
            .find(|field| field.id() == id)
            .ok_or_else(|| MaterialDeclarationError::UnknownParameter(id.to_owned()))?;
        if field.kind() != T::KIND {
            return Err(MaterialDeclarationError::ParameterKindMismatch {
                id: id.to_owned(),
                expected: field.kind(),
                actual: T::KIND,
            }
            .into());
        }
        let semantic = material_parameter_value(id, &value)?;
        let mut buffer = UniformBuffer::new([0_u8; 16]);
        buffer
            .write(&value.uniform())
            .map_err(|error| MaterialDeclarationError::UniformEncoding(error.to_string()))?;
        let bytes = buffer.into_inner();
        let bytes = &bytes[..T::Uniform::min_size().get() as usize];
        let offset = field.offset() as usize;
        let range = offset..offset + bytes.len();
        // Signed zero differs at the bit level even when the semantic values compare equal.
        if &self.uniform_bytes()[range.clone()] == bytes {
            return Ok(false);
        }
        let values = Arc::make_mut(&mut self.values);
        *values
            .parameters
            .get_mut(id)
            .ok_or(MaterialBindingError::ParameterLayout)? = semantic;
        values.uniform[range].copy_from_slice(bytes);
        Ok(true)
    }

    pub fn set_texture(
        &mut self,
        id: &str,
        texture: impl Into<TextureRef>,
    ) -> Result<bool, MaterialBindingError> {
        let texture = texture.into();
        let old = self
            .get_texture(id)
            .ok_or(MaterialBindingError::TextureFields)?;
        if *old == texture {
            return Ok(false);
        }
        *Arc::make_mut(&mut self.values)
            .textures
            .get_mut(id)
            .ok_or(MaterialBindingError::TextureFields)? = texture;
        Ok(true)
    }

    pub fn with_texture(
        mut self,
        id: &str,
        texture: impl Into<TextureRef>,
    ) -> Result<Self, MaterialBindingError> {
        self.set_texture(id, texture)?;
        Ok(self)
    }

    #[must_use]
    pub fn get_texture(&self, id: &str) -> Option<&TextureRef> {
        self.textures().get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::material::combat_fx::{FlashWhite, flash_white};

    #[test]
    fn typed_edits_detach_only_on_change_and_preserve_signed_zero() {
        let mut binding = flash_white(FlashWhite {
            flash_color: Color::WHITE,
            flash_amount: 0.0,
        })
        .unwrap();
        let snapshot = binding.clone();
        assert!(!binding.set_float("flash_amount", 0.0).unwrap());
        assert!(binding.set_u32("flash_amount", 1).is_err());
        assert!(binding.set_f32("unknown", 1.0).is_err());
        assert!(binding.set_f32("flash_amount", f32::NAN).is_err());
        assert_eq!(binding.get_vec2("flash_amount"), None);
        assert!(Arc::ptr_eq(&binding.values, &snapshot.values));
        assert!(binding.set_f32("flash_amount", -0.0).unwrap());
        assert_eq!(
            binding.get_float("flash_amount").unwrap().to_bits(),
            (-0.0f32).to_bits()
        );
        assert_ne!(binding.uniform_bytes(), snapshot.uniform_bytes());
        assert_eq!(binding.generation(), snapshot.generation());
        assert_eq!(snapshot.get_f32("flash_amount").unwrap().to_bits(), 0);
    }

    #[test]
    fn editing_an_ecs_binding_marks_the_component_changed() {
        use nara_ecs::{Changed, World};
        let binding = flash_white(FlashWhite {
            flash_color: Color::WHITE,
            flash_amount: 0.0,
        })
        .unwrap();
        let mut world = World::new();
        let entity = world.spawn(binding).id();
        let mut changed = world.query_filtered::<&Material2dBinding, Changed<Material2dBinding>>();
        world.clear_trackers();
        assert_eq!(changed.iter(&world).count(), 0);
        assert!(
            world
                .get_mut::<Material2dBinding>(entity)
                .unwrap()
                .set_float("flash_amount", 0.75)
                .unwrap()
        );
        assert_eq!(
            changed
                .iter(&world)
                .next()
                .unwrap()
                .get_float("flash_amount"),
            Some(0.75)
        );
    }

    #[cfg(feature = "shader-reflect")]
    #[test]
    fn builders_match_derived_layout_and_rebind_only_declared_textures() {
        use crate::material::{
            AlphaMode, BlendMode, Material2dDeclaration, Material2dGeneration, MaterialParameters,
            MaterialTextureDeclaration,
        };
        use nara_asset::allocate_anonymous_handle;
        use std::collections::BTreeMap;

        #[derive(Clone, Copy, MaterialParameters)]
        #[material(crate = crate::material)]
        struct Params {
            #[material(id = "light.gain")]
            gain: f32,
            flags: u32,
            uv_scale: Vec2,
            direction: Vec3,
            layer: i32,
            weights: Vec4,
            color: Color,
        }
        let declaration = Material2dDeclaration::from_parameters::<Params>(
            "test.parameters",
            1,
            AlphaMode::Blend(BlendMode::Straight),
            vec![MaterialTextureDeclaration::new("detail", "detail_texture", 1).unwrap()],
        )
        .unwrap();
        let fragment = "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
            return sampled * tint * material_parameters.color;
        }";
        let generation = Material2dGeneration::from_shader_source(declaration, fragment).unwrap();
        let old = TextureRef::handle(allocate_anonymous_handle().unwrap());
        let next = TextureRef::handle(allocate_anonymous_handle().unwrap());
        let initial = Params {
            gain: 0.0,
            flags: 0,
            uv_scale: Vec2::ZERO,
            direction: Vec3::ZERO,
            layer: 0,
            weights: Vec4::ZERO,
            color: Color::WHITE,
        };
        let expected = Params {
            gain: 0.5,
            flags: 7,
            uv_scale: Vec2::ONE,
            direction: Vec3::X,
            layer: -3,
            weights: Vec4::Y,
            color: Color::rgba(0.2, 0.3, 0.4, 0.5),
        };
        let original = generation
            .bind(&initial, BTreeMap::from([("detail".into(), old.clone())]))
            .unwrap();
        let mut edited = original
            .clone()
            .with_f32("light.gain", expected.gain)
            .unwrap()
            .with_u32("flags", expected.flags)
            .unwrap()
            .with_vec2("uv_scale", expected.uv_scale)
            .unwrap()
            .with_vec3("direction", expected.direction)
            .unwrap()
            .with_i32("layer", expected.layer)
            .unwrap()
            .with_vec4("weights", expected.weights)
            .unwrap()
            .with_color("color", expected.color)
            .unwrap()
            .with_texture("detail", next.clone())
            .unwrap();
        assert_eq!(edited.parameters(), &expected.parameter_values().unwrap());
        assert_eq!(edited.uniform_bytes(), expected.encode_uniform().unwrap());
        assert_eq!(edited.get_f32("light.gain"), Some(expected.gain));
        assert_eq!(edited.get_u32("flags"), Some(expected.flags));
        assert_eq!(edited.get_vec2("uv_scale"), Some(expected.uv_scale));
        assert_eq!(edited.get_vec3("direction"), Some(expected.direction));
        assert_eq!(edited.get_i32("layer"), Some(expected.layer));
        assert_eq!(edited.get_vec4("weights"), Some(expected.weights));
        assert_eq!(edited.get_color("color"), Some(expected.color));
        assert_eq!(original.get_texture("detail"), Some(&old));
        assert_eq!(edited.get_texture("detail"), Some(&next));
        assert!(!edited.set_texture("detail", next).unwrap());
        assert!(edited.set_texture("missing", old.clone()).is_err());
        assert!(edited.set_texture("detail", old).unwrap());
        assert_eq!(edited.uniform_bytes(), expected.encode_uniform().unwrap());
    }
}
