#![deny(unused_qualifications)]

// Keep the proc-macro test independent of the renderer that consumes it.
mod __macro_support {
    pub type TextureRef = u32;
    pub struct MaterialTextureField {
        pub id: &'static str,
        pub name: &'static str,
    }
    pub trait MaterialBindings {
        type Parameters;
        const TEXTURES: &'static [MaterialTextureField];
        fn parameters(&self) -> &Self::Parameters;
        fn textures(&self) -> Vec<TextureRef>;
    }
}

use __macro_support::MaterialBindings;
use nara_material_derive::MaterialBindings;

#[derive(MaterialBindings)]
#[material(crate = crate)]
struct Surface {
    #[material(parameters)]
    gain: f32,
    #[material(id = "base.mask")]
    mask: u8,
}

#[test]
fn binding_converts_to_the_support_texture_type() {
    let surface = Surface { gain: 1.0, mask: 7 };
    assert_eq!(surface.parameters(), &1.0);
    assert_eq!(Surface::TEXTURES[0].id, "base.mask");
    assert_eq!(Surface::TEXTURES[0].name, "mask");
    assert_eq!(surface.textures(), [7_u32]);
}
