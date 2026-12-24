//! Bounded non-blocking development session event spool DTOs (`nara_events`).

use serde::{Deserialize, Serialize};

/// Hard serialized cap per individual event entry (`16 KiB`).
pub const MAX_EVENT_ENTRY_BYTES: usize = 16 * 1024;
/// Default ring capacity for in-memory event spools.
pub const DEFAULT_EVENT_SPOOL_CAPACITY: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventChannel {
    Compiler,
    Runtime,
    Shader,
    Asset,
    Fret,
    Audio,
    Panic,
    Lifecycle,
    BuildStage,
}

impl EventChannel {
    pub const ALL: [Self; 9] = [
        Self::Compiler,
        Self::Runtime,
        Self::Shader,
        Self::Asset,
        Self::Fret,
        Self::Audio,
        Self::Panic,
        Self::Lifecycle,
        Self::BuildStage,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compiler => "compiler",
            Self::Runtime => "runtime",
            Self::Shader => "shader",
            Self::Asset => "asset",
            Self::Fret => "fret",
            Self::Audio => "audio",
            Self::Panic => "panic",
            Self::Lifecycle => "lifecycle",
            Self::BuildStage => "build_stage",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "compiler" => Some(Self::Compiler),
            "runtime" => Some(Self::Runtime),
            "shader" => Some(Self::Shader),
            "asset" => Some(Self::Asset),
            "fret" => Some(Self::Fret),
            "audio" => Some(Self::Audio),
            "panic" => Some(Self::Panic),
            "lifecycle" => Some(Self::Lifecycle),
            "build_stage" => Some(Self::BuildStage),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventLevel {
    Error,
    Warning,
    Info,
    Debug,
}

/// One bounded, revision-stamped session spool entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub channel: EventChannel,
    pub level: EventLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_tick: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_json: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl EventRecord {
    /// Enforces [`MAX_EVENT_ENTRY_BYTES`] on variable fields so one hostile log line
    /// can never blow the spool or MCP response wire budget.
    pub fn clamp_to_budget(&mut self) {
        const FIXED_OVERHEAD: usize = 512;
        const MAX_MESSAGE: usize = 8 * 1024;
        const MAX_DATA: usize = MAX_EVENT_ENTRY_BYTES - FIXED_OVERHEAD - MAX_MESSAGE;
        if self.message.len() > MAX_MESSAGE {
            truncate_utf8(&mut self.message, MAX_MESSAGE);
            self.truncated = true;
        }
        if let Some(data) = &mut self.data_json
            && data.len() > MAX_DATA
        {
            truncate_utf8(data, MAX_DATA);
            self.truncated = true;
        }
        if let Some(rev) = &mut self.scene_revision
            && rev.len() > 128
        {
            truncate_utf8(rev, 128);
            self.truncated = true;
        }
        if let Some(code) = &mut self.code
            && code.len() > 128
        {
            truncate_utf8(code, 128);
            self.truncated = true;
        }
    }
}

fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...");
}

/// Cursor-paginated slice of the non-blocking session spool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSpoolPage {
    pub events: Vec<EventRecord>,
    pub next_cursor: u64,
    pub dropped_count: u64,
    pub has_more: bool,
}
