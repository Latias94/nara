#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ToolMode {
    #[default]
    Select,
    Move,
    Rotate,
    Scale,
    TileBrush,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileBrushMode {
    #[default]
    Paint,
    Erase,
    FloodFill,
    Auto,
}
