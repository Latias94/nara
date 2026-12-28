#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicQuantization {
    Immediate,
    NextBeat,
    NextHalfBar,
    NextBar,
    NextBars(u16),
    NextMarker(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MusicRule {
    pub from: Option<u32>,
    pub to: u32,
    pub quantize: MusicQuantization,
    pub fade_frames: u32,
    pub stinger: Option<usize>,
}
