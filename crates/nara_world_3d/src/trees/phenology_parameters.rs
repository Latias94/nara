// Shared by the wind shader build and the runtime uniform encoder.
pub(super) const WIND_BOUNDS_PADDING: f32 = 1.75;

#[derive(material::MaterialParameters)]
#[material(crate = "material")]
pub(super) struct TreePhenologyParameters {
    #[material(id = "tree.spring.leaf")]
    leaf_spring: Vec4,
    #[material(id = "tree.summer.leaf")]
    leaf_summer: Vec4,
    #[material(id = "tree.autumn.leaf")]
    leaf_autumn: Vec4,
    #[material(id = "tree.winter.leaf")]
    leaf_winter: Vec4,
    #[material(id = "tree.spring.blossom")]
    blossom_spring: Vec4,
    #[material(id = "tree.summer.blossom")]
    blossom_summer: Vec4,
    #[material(id = "tree.autumn.blossom")]
    blossom_autumn: Vec4,
    #[material(id = "tree.winter.blossom")]
    blossom_winter: Vec4,
    #[material(id = "tree.snow")]
    snow: Vec4,
}
