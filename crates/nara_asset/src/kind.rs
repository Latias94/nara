/// Stable type tags stored in the NPAK table of contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
}

#[cfg(feature = "cooked")]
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
            _ => None,
        }
    }
}
