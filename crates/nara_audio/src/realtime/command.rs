use super::retirement::Resource;
use crate::VoiceId;
use kira::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RenderAdmissionError {
    #[error("invalid render slot or generation")]
    InvalidSlot,
    #[error("invalid prepared sound")]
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
pub enum RenderCommand {
    Invalidate(u64),
    Stop(VoiceId),
    Cancel(VoiceId),
    GraphCommit(u64),
    Seek(VoiceId, usize),
    Start(VoiceId, Box<[Frame]>),
    Transition(VoiceId, Box<[Frame]>),
    Stinger(VoiceId, Box<[Frame]>),
    Param(VoiceId, f32),
}

pub struct RenderEvent {
    pub stamp: RenderStamp,
    pub command: RenderCommand,
}

pub(super) enum Op {
    Invalidate(u64),
    Stop(VoiceId),
    GraphCommit(u64),
    Seek(VoiceId, usize),
    Start(Resource),
    Param(VoiceId, f32),
}

impl Op {
    pub fn precedence(&self) -> u8 {
        match self {
            Self::Invalidate(_) => 0,
            Self::Stop(_) => 1,
            Self::GraphCommit(_) => 2,
            Self::Seek(..) => 3,
            Self::Start(_) => 4,
            Self::Param(..) => 5,
        }
    }

    pub fn id(&self) -> Option<VoiceId> {
        match self {
            Self::Stop(id) | Self::Seek(id, _) | Self::Param(id, _) => Some(*id),
            Self::Start(resource) => Some(resource.id),
            _ => None,
        }
    }
}

impl From<RenderCommand> for Op {
    fn from(command: RenderCommand) -> Self {
        match command {
            RenderCommand::Invalidate(epoch) => Self::Invalidate(epoch),
            RenderCommand::Stop(id) | RenderCommand::Cancel(id) => Self::Stop(id),
            RenderCommand::GraphCommit(revision) => Self::GraphCommit(revision),
            RenderCommand::Seek(id, cursor) => Self::Seek(id, cursor),
            RenderCommand::Start(id, pcm)
            | RenderCommand::Transition(id, pcm)
            | RenderCommand::Stinger(id, pcm) => Self::Start(Resource::pcm(id, pcm)),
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
