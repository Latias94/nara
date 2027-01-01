use super::{MAX_SESSION_RPC_RESPONSE_BYTES, SessionSampleStamp};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SyntheticInputKind {
    TouchStart {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
        x: f32,
        y: f32,
        #[serde(default)]
        force: Option<f32>,
    },

    TouchMove {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
        x: f32,
        y: f32,
        #[serde(default)]
        force: Option<f32>,
    },

    TouchEnd {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
        x: f32,
        y: f32,
    },

    TouchCancel {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
    },

    ImeBegin {
        window: u64,
        composition: u64,
    },

    ImePreedit {
        window: u64,
        composition: u64,
        text: String,
        #[serde(default)]
        cursor: Option<[u32; 2]>,
    },

    ImeCommit {
        window: u64,
        composition: u64,
        text: String,
    },

    ImeCancel {
        window: u64,
        composition: u64,
    },

    GamepadConnect {
        gamepad: u64,
    },

    GamepadDisconnect {
        gamepad: u64,
    },

    WindowFocus {
        window: u64,
    },

    WindowBlur {
        window: u64,
    },

    ViewportMetricsChanged {
        window: u64,
        metrics: SyntheticViewportMetrics,
    },

    KeyDown {
        code: String,
        #[serde(default)]
        text: Option<String>,
    },
    KeyUp {
        code: String,
    },
    Text {
        text: String,
    },
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerDown {
        button: String,
        x: f32,
        y: f32,
    },
    PointerUp {
        button: String,
        x: f32,
        y: f32,
    },
    PointerScroll {
        dx: f32,
        dy: f32,
    },
    GamepadButton {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gamepad: Option<u64>,
        button: String,
        pressed: bool,
    },
    GamepadAxis {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gamepad: Option<u64>,
        axis: String,
        value: f32,
    },
    SemanticUiClick {
        node_id: String,
        #[serde(default)]
        surface_id: Option<String>,
    },
    SemanticUiText {
        node_id: String,
        text: String,
        #[serde(default)]
        surface_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticViewportMetrics {
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f64,
    pub safe_area_px: [f32; 4],
    pub visible_rect: [f64; 4],

    #[serde(default)]
    pub ime_occlusion: Option<[f64; 4]>,

    pub keyboard_mode: SyntheticKeyboardMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SyntheticKeyboardMode {
    Unknown,
    Hidden,
    Resized,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevelopmentActionClass {
    Gameplay,
    LifecycleFault,
}
pub fn classify_dev_action(action_id: &str) -> DevelopmentActionClass {
    match action_id {
        "test.surface_lost"
        | "test.device_lost"
        | "test.application_suspend"
        | "test.application_resume"
        | "test.audio_interrupted"
        | "test.audio_resume"
        | "test.memory_pressure" => DevelopmentActionClass::LifecycleFault,
        _ => DevelopmentActionClass::Gameplay,
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TickInputEvent {
    #[serde(default)]
    pub tick_offset: u32,
    #[serde(default)]
    pub seat: u32,
    pub kind: SyntheticInputKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TickActionCall {
    #[serde(default)]
    pub tick_offset: u32,
    pub action_id: String,
    #[serde(default)]
    pub args: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepUntilCondition {
    FixedTick {
        target: u64,
    },
    ActionQueueIdle,
    ReloadIdle,
    EntityFieldEquals {
        entity: String,
        component: String,
        path: String,
        value: Value,
    },
    AnimationState {
        entity: String,
        #[serde(default)]
        clip: Option<String>,
        #[serde(default)]
        playing: Option<bool>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunOp {
    StepFixed {
        ticks: u32,
        #[serde(default)]
        inputs: Vec<TickInputEvent>,
        #[serde(default)]
        actions: Vec<TickActionCall>,
    },
    StepUntil {
        max_ticks: u32,
        condition: StepUntilCondition,
        #[serde(default)]
        inputs: Vec<TickInputEvent>,
        #[serde(default)]
        actions: Vec<TickActionCall>,
    },
    HostFrame {
        #[serde(default)]
        inputs: Vec<TickInputEvent>,
    },
    Input {
        inputs: Vec<TickInputEvent>,
    },
    Action {
        action_id: String,
        #[serde(default)]
        args: Map<String, Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    pub lease_id: u64,
    pub op: RunOp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputReceipt {
    pub index: usize,
    pub tick: u64,
    pub accepted: bool,
    pub consumed_by_ui: bool,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub index: usize,
    pub tick: u64,
    pub action_id: String,
    pub ok: bool,
    pub value: Option<Value>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayActionRecord {
    pub tick: u64,
    pub order: u32,
    #[serde(deserialize_with = "gameplay_action_id")]
    pub action_id: String,
    pub args: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunResponse {
    pub stamp: SessionSampleStamp,
    pub ticks_executed: u32,
    pub condition_met: Option<bool>,
    pub input_receipts: Vec<InputReceipt>,
    pub action_receipts: Vec<ActionReceipt>,
    pub replay_records: Vec<ReplayActionRecord>,
}

// Only RuntimeAction replay records are classified. Resolved InputAction names remain opaque.
fn gameplay_action_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if classify_dev_action(&id) == DevelopmentActionClass::LifecycleFault {
        return Err(serde::de::Error::custom(
            "lifecycle fault in gameplay replay",
        ));
    }
    Ok(id)
}

/// Reserve trusted metadata and replay arguments before invoking mutable providers.
pub struct RunBudget {
    remaining: usize,
}
impl RunBudget {
    pub fn reserve(inputs: usize, actions: &[TickActionCall]) -> Option<Self> {
        let mut remaining = MAX_SESSION_RPC_RESPONSE_BYTES
            .checked_sub(inputs.checked_mul(256)?.checked_add(4096)?)?;
        for call in actions {
            // Both the trusted receipt and replay record carry the escaped identifier.
            let id = serde_json::to_vec(&call.action_id).ok()?.len();
            let args = serde_json::to_vec(&call.args).ok()?.len();
            remaining = remaining
                .checked_sub(512)?
                .checked_sub(id.checked_mul(2)?)?
                .checked_sub(args)?;
        }
        Some(Self { remaining })
    }
    pub fn fit(&mut self, receipt: &mut ActionReceipt) {
        if let Some(value) = &receipt.value {
            let size = serde_json::to_vec(value).map_or(usize::MAX, |v| v.len());
            if size > self.remaining {
                receipt.value = None;
            } else {
                self.remaining -= size;
            }
        }
    }
}
