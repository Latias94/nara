use super::retirement::Resource;
use crate::VoiceId;
#[cfg(test)]
use kira::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RenderAdmissionError {
    #[error("invalid render slot or generation")]
    InvalidSlot,
    #[error("invalid prepared sound")]
    #[cfg(test)]
    InvalidSound,
    #[error("audio command queue full")]
    CommandFull,
    #[error("audio retirement capacity reserved")]
    RetirementFull,
    #[error("target frame precedes worst-case queue drain")]
    Deadline,
    #[error("too many event boundaries in one audio block")]
    BoundaryFull,
    #[error("renderer has exited")]
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderStamp {
    pub epoch: u64,
    pub format_revision: u32,
    pub plan_revision: u64,
    pub target_frame: u64,
}

/// PCM offsets are in frames. A generation is single-use within an output epoch.
#[cfg(test)]
pub enum RenderCommand {
    Invalidate(u64),
    Stop(VoiceId),
    Cancel(VoiceId),
    Seek(VoiceId, usize),
    Start(VoiceId, Box<[Frame]>),
    Param(VoiceId, f32),
}

#[cfg(test)]
pub struct RenderEvent {
    pub stamp: RenderStamp,
    pub command: RenderCommand,
}

pub(super) enum Op {
    #[cfg(test)]
    Invalidate(u64),
    #[cfg(test)]
    Stop(VoiceId),
    #[cfg(test)]
    Seek(VoiceId, usize),
    Start(Resource),
    #[cfg(test)]
    Param(VoiceId, f32),
}

impl Op {
    pub fn start_id(&self) -> Option<VoiceId> {
        match self {
            Self::Start(resource) => Some(resource.id),
            #[cfg(test)]
            _ => None,
        }
    }
    pub fn into_resource(self) -> Option<Resource> {
        match self {
            Self::Start(resource) => Some(resource),
            #[cfg(test)]
            _ => None,
        }
    }
    pub fn stop_id(&self) -> Option<VoiceId> {
        match self {
            #[cfg(test)]
            Self::Stop(id) => Some(*id),
            _ => None,
        }
    }

    pub fn precedence(&self) -> u8 {
        match self {
            #[cfg(test)]
            Self::Invalidate(_) => 0,
            #[cfg(test)]
            Self::Stop(_) => 1,
            #[cfg(test)]
            Self::Seek(..) => 2,
            Self::Start(_) => 3,
            #[cfg(test)]
            Self::Param(..) => 4,
        }
    }

    pub fn id(&self) -> Option<VoiceId> {
        match self {
            #[cfg(test)]
            Self::Stop(id) | Self::Seek(id, _) | Self::Param(id, _) => Some(*id),
            Self::Start(resource) => Some(resource.id),
            #[cfg(test)]
            _ => None,
        }
    }
}

#[cfg(test)]
impl From<RenderCommand> for Op {
    fn from(command: RenderCommand) -> Self {
        match command {
            RenderCommand::Invalidate(epoch) => Self::Invalidate(epoch),
            RenderCommand::Stop(id) | RenderCommand::Cancel(id) => Self::Stop(id),
            RenderCommand::Seek(id, cursor) => Self::Seek(id, cursor),
            RenderCommand::Start(id, pcm) => Self::Start(Resource::pcm(id, pcm)),
            RenderCommand::Param(id, gain) => Self::Param(id, gain),
        }
    }
}

pub(super) struct Command {
    pub stamp: RenderStamp,
    pub sequence: u64,
    pub ticket: usize,
    pub immediate: bool,
    pub op: Op,
}

impl Command {
    pub fn key(&self) -> (u64, u8, u64) {
        (self.stamp.target_frame, self.op.precedence(), self.sequence)
    }
}
