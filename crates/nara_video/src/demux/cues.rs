use super::*;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cue {
    pub pts_us: i64,
    pub cluster_offset: u64,
    pub track: u32,
}
pub fn seek_point(cues: &[Cue], target: i64) -> Option<&Cue> {
    let n = cues.partition_point(|c| c.pts_us <= target);
    cues.get(n.saturating_sub(1))
}
#[derive(Default)]
pub(super) struct PendingCue {
    pub time: Option<u64>,
    pub track: Option<u32>,
    pub cluster: Option<u64>,
}
impl PendingCue {
    pub fn resolve(&self, base: u64, end: u64, scale: u64) -> Result<Cue> {
        let cluster_offset = self
            .cluster
            .and_then(|n| n.checked_add(base))
            .filter(|p| *p < end)
            .ok_or(DemuxError::InvalidCue)?;
        Ok(Cue {
            pts_us: rescale(self.time.ok_or(DemuxError::InvalidCue)?, 0, scale)?,
            cluster_offset,
            track: self.track.ok_or(DemuxError::InvalidCue)?,
        })
    }
}
