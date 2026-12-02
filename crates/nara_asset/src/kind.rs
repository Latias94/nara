/// Stable type tags stored in the NPAK table of contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[repr(u64)]
pub enum NpakEntryKind {
    Scene = 1,
    Image = 2,
    Shader = 3,
    Material = 4,
    Raw = 5,
    Audio = 6,
    Font = 7,
    TileSet = 8,
    SpriteAnimation = 9,
    PropertyAnimation = 10,
    Mesh = 11,
    Skeleton = 12,
    Material3d = 13,
    Model = 14,
    /// A complete, validated WGSL module for post-processing.
    PostProcessShader = 15,
    /// An entry Fret document and its transitive authored dependencies.
    FretBundle = 16,
    /// Named sprite regions and references to cooked atlas images.
    FretAtlas = 17,
    /// A complete cooked WGSL module with Fret's `QUAD_SHADER_PRELUDE` prepended.
    FretShader = 18,
    /// An indexed walkable 3D surface encoded as NNAV.
    NavMesh = 19,
}

impl NpakEntryKind {
    pub(crate) const fn from_wire(tag: u64) -> Option<Self> {
        match tag {
            1 => Some(Self::Scene),
            2 => Some(Self::Image),
            3 => Some(Self::Shader),
            4 => Some(Self::Material),
            5 => Some(Self::Raw),
            6 => Some(Self::Audio),
            7 => Some(Self::Font),
            8 => Some(Self::TileSet),
            9 => Some(Self::SpriteAnimation),
            10 => Some(Self::PropertyAnimation),
            11 => Some(Self::Mesh),
            12 => Some(Self::Skeleton),
            13 => Some(Self::Material3d),
            14 => Some(Self::Model),
            15 => Some(Self::PostProcessShader),
            16 => Some(Self::FretBundle),
            17 => Some(Self::FretAtlas),
            18 => Some(Self::FretShader),
            19 => Some(Self::NavMesh),
            _ => None,
        }
    }
}
