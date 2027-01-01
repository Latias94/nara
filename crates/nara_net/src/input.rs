//! Deterministic network input quantization, orphan-rule-safe Reelback `InputCodec`,
//! custom `NaraInputPredictor`, and pre-commit MTU validation.
//!
//! Local and remote peers evaluate the exact same quantized representation:
//! - `Axis2d` values are snapped to a deterministic unit-disk lattice so decoded `Vec2` values
//!   always satisfy `nara_input::RecordedActions::from_parts` (`len_sq <= 1 + 4 * EPSILON`).
//! - `NaraInputPredictor` preserves continuous held state & hold progress while stripping
//!   one-shot edges, host fixed messages, and `buffer_discards` / `replay_buffer_clear`.

use std::collections::BTreeMap;

use nara_core::Vec2;
use nara_input::{
    ActionContext, ActionEdge, ActionId, ActionPhase, ActionValue, AxisValue, InputSeatId,
    MAX_ACTION_IDENTIFIER_BYTES, MAX_FIXED_EDGES, MAX_FIXED_HELD_ACTIONS, MAX_SEAT_ACTION_MAPS,
    RecordedActions,
};
use reelback_core::{
    InputCodec, InputPredictor, PredictionContext,
    timeline::BeforeFrame,
    wire::{DecodeError, EncodeError},
};

use crate::NetError;

/// Current wire layout version for [`QuantizedInputFrame`].
pub const QUANTIZED_INPUT_LAYOUT_VERSION: u16 = 1;
/// Mode A minimum usable MTU required by `reelback_core::ArenaRoom`.
pub const MODE_A_MIN_MTU: usize = 50;
/// Mode A per-frame input bundle header overhead before payload bytes.
pub const MODE_A_INPUT_HEADER_BYTES: usize = 17;
/// Mode B upstream single-input maximum payload cap.
pub const MODE_B_MAX_INPUT_BYTES: usize = 1024;
/// Maximum host fixed messages bundled per quantized input frame.
pub const MAX_QUANTIZED_HOST_MESSAGES: usize = 16;
/// Maximum byte length of one opaque host fixed message payload.
pub const MAX_QUANTIZED_HOST_MESSAGE_BYTES: usize = 256;

const AXIS_SCALE: f32 = 32_767.0;
const UNIT_DISK_LIMIT_SQ: f32 = 1.0 + 4.0 * f32::EPSILON;

/// Canonicalizes `-0.0` to `+0.0` and rejects non-finite floats.
fn canonical_finite(value: f32) -> Result<f32, NetError> {
    if !value.is_finite() {
        return Err(NetError::NonFinite);
    }
    Ok(if value == 0.0 { 0.0 } else { value })
}

/// Quantizes a normalized scalar axis in `[-1.0, 1.0]` to symmetric `[-32767, 32767]`.
pub fn quantize_axis1d(value: AxisValue) -> i16 {
    let v = value.get();
    if v == 0.0 {
        return 0;
    }
    let scaled = (v * AXIS_SCALE).round().clamp(-AXIS_SCALE, AXIS_SCALE) as i16;
    if scaled == i16::MIN { -32_767 } else { scaled }
}

/// Decodes a quantized scalar axis, rejecting `i16::MIN`.
pub fn dequantize_axis1d(raw: i16) -> Result<AxisValue, NetError> {
    if raw == i16::MIN {
        return Err(NetError::QuantizationInvalid(
            "quantized axis cannot use asymmetric i16::MIN",
        ));
    }
    let f = if raw == 0 {
        0.0
    } else {
        (f32::from(raw) / AXIS_SCALE).clamp(-1.0, 1.0)
    };
    AxisValue::new(f).map_err(|_| NetError::QuantizationInvalid("decoded axis out of range"))
}

/// Quantizes a 2D unit-disk vector onto symmetric `[-32767, 32767]^2` such that the decoded
/// `f32` vector ALWAYS satisfies `len_sq <= 1.0 + 4.0 * f32::EPSILON` (fixing P1-15 where
/// independent component rounding of e.g. `(0.12186934, 0.99254614)` produces `len_sq > limit`).
pub fn quantize_axis2d(value: Vec2) -> Result<(i16, i16), NetError> {
    let x = canonical_finite(value.x)?;
    let y = canonical_finite(value.y)?;
    let len_sq = x * x + y * y;
    if !len_sq.is_finite() || len_sq > UNIT_DISK_LIMIT_SQ {
        return Err(NetError::QuantizationInvalid(
            "Axis2d input exceeds unit circle",
        ));
    }
    let mut qx = (x * AXIS_SCALE).round().clamp(-AXIS_SCALE, AXIS_SCALE) as i32;
    let mut qy = (y * AXIS_SCALE).round().clamp(-AXIS_SCALE, AXIS_SCALE) as i32;
    // Deterministically contract the dominant magnitude component until the decoded f32 vector
    // strictly satisfies RecordedActions' unit-disk acceptance rule.
    while decoded_len_sq(qx as i16, qy as i16) > UNIT_DISK_LIMIT_SQ {
        if qx.abs() >= qy.abs() && qx != 0 {
            qx -= qx.signum();
        } else if qy != 0 {
            qy -= qy.signum();
        } else {
            break;
        }
    }
    Ok((qx as i16, qy as i16))
}

#[inline]
fn decoded_len_sq(qx: i16, qy: i16) -> f32 {
    let dx = f32::from(qx) / AXIS_SCALE;
    let dy = f32::from(qy) / AXIS_SCALE;
    dx * dx + dy * dy
}

/// Decodes a quantized 2D unit-disk vector, rejecting `i16::MIN` and out-of-disk pairs.
pub fn dequantize_axis2d(qx: i16, qy: i16) -> Result<Vec2, NetError> {
    if qx == i16::MIN || qy == i16::MIN {
        return Err(NetError::QuantizationInvalid(
            "quantized Axis2d cannot use asymmetric i16::MIN",
        ));
    }
    let dx = if qx == 0 {
        0.0
    } else {
        f32::from(qx) / AXIS_SCALE
    };
    let dy = if qy == 0 {
        0.0
    } else {
        f32::from(qy) / AXIS_SCALE
    };
    let v = Vec2::new(dx, dy);
    if !v.is_finite() || v.length_squared() > UNIT_DISK_LIMIT_SQ {
        return Err(NetError::QuantizationInvalid(
            "decoded Axis2d exceeds unit circle",
        ));
    }
    Ok(v)
}

/// Quantizes a hold-progress fraction in `[0.0, 1.0]` to `u16`.
pub fn quantize_progress(value: f32) -> Result<u16, NetError> {
    let v = canonical_finite(value)?;
    if !(0.0..=1.0).contains(&v) {
        return Err(NetError::QuantizationInvalid(
            "action progress must be within [0.0, 1.0]",
        ));
    }
    Ok((v * f32::from(u16::MAX))
        .round()
        .clamp(0.0, f32::from(u16::MAX)) as u16)
}

/// Decodes a quantized hold-progress fraction back to `[0.0, 1.0]`.
#[must_use]
pub fn dequantize_progress(raw: u16) -> f32 {
    if raw == 0 {
        0.0
    } else {
        (f32::from(raw) / f32::from(u16::MAX)).clamp(0.0, 1.0)
    }
}

/// Quantized counterpart of [`nara_input::ActionValue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QuantizedActionValue {
    Button(bool),
    Axis(i16),
    Axis2d(i16, i16),
}

impl QuantizedActionValue {
    pub fn from_action_value(value: ActionValue) -> Result<Self, NetError> {
        match value {
            ActionValue::Button(pressed) => Ok(Self::Button(pressed)),
            ActionValue::Axis(axis) => Ok(Self::Axis(quantize_axis1d(axis))),
            ActionValue::Axis2d(vec) => {
                let (qx, qy) = quantize_axis2d(vec)?;
                Ok(Self::Axis2d(qx, qy))
            }
        }
    }

    pub fn to_action_value(self) -> Result<ActionValue, NetError> {
        match self {
            Self::Button(pressed) => Ok(ActionValue::Button(pressed)),
            Self::Axis(raw) => Ok(ActionValue::Axis(dequantize_axis1d(raw)?)),
            Self::Axis2d(qx, qy) => Ok(ActionValue::axis2d(dequantize_axis2d(qx, qy)?)),
        }
    }
}

/// Quantized held action entry keyed deterministically by `(seat, action, context)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuantizedHeldAction {
    pub seat: u32,
    pub action: String,
    pub context: String,
    pub value: QuantizedActionValue,
}

/// Quantized edge entry preserving caller order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QuantizedActionEdge {
    pub seat: u32,
    pub action: String,
    pub context: String,
    pub phase: ActionPhase,
    pub value: QuantizedActionValue,
}

/// Quantized hold progress entry keyed deterministically by `(seat, action, context)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuantizedActionProgress {
    pub seat: u32,
    pub action: String,
    pub context: String,
    pub progress: u16,
}

/// Opaque ordered host fixed message bound to a specific simulation frame.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QuantizedHostMessage {
    pub type_tag: u32,
    pub payload: Vec<u8>,
}

/// Unique identity shared by clones of a locally frozen message batch.
#[derive(Clone, Debug)]
pub struct LocalMessageReceipt(pub(crate) std::sync::Arc<()>);

/// Orphan-rule-safe deterministic wire input bundle for one player (supporting one or more local
/// seats, ordered host fixed messages, and replay buffer-clear decisions bound to a single frame).
#[derive(Clone, Debug)]
pub struct QuantizedInputFrame {
    pub layout_version: u16,
    pub held: Vec<QuantizedHeldAction>,
    pub continuous: Option<Vec<QuantizedHeldAction>>,
    pub edges: Vec<QuantizedActionEdge>,
    pub progress: Vec<QuantizedActionProgress>,
    pub buffer_discards: Vec<u32>,
    pub replay_buffer_clear: bool,
    pub host_messages: Vec<QuantizedHostMessage>,
    /// Local receipt for a frozen queue prefix. Excluded from prediction, equality and wire data.
    pub receipt: Option<LocalMessageReceipt>,
}

// Reelback compares deterministic input, including after a wire round trip.
impl PartialEq for QuantizedInputFrame {
    fn eq(&self, other: &Self) -> bool {
        self.layout_version == other.layout_version
            && self.held == other.held
            && self.continuous == other.continuous
            && self.edges == other.edges
            && self.progress == other.progress
            && self.buffer_discards == other.buffer_discards
            && self.replay_buffer_clear == other.replay_buffer_clear
            && self.host_messages == other.host_messages
    }
}

impl Eq for QuantizedInputFrame {}

impl Default for QuantizedInputFrame {
    fn default() -> Self {
        Self {
            layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
            held: Vec::new(),
            continuous: None,
            edges: Vec::new(),
            progress: Vec::new(),
            buffer_discards: Vec::new(),
            replay_buffer_clear: false,
            host_messages: Vec::new(),
            receipt: None,
        }
    }
}

/// Marker trait for game-defined or default deterministic network input frames.
pub trait NetworkInput: Clone + PartialEq + Default + InputCodec + Send + Sync + 'static {
    fn layout_version() -> u16;
    fn quantization_version() -> u16 {
        1
    }

    /// Converts this deterministic network input into validated [`RecordedActions`] for Nara's
    /// `FixedInputOverride` pipeline.
    fn to_recorded_actions(&self) -> Result<RecordedActions, NetError>;

    /// Arena player indices own the matching seat. Reserve a disjoint share of
    /// each merged vector, including the continuous prediction source, so even
    /// sparse future confirmations cannot invalidate another player's input.
    fn validate_arena_input(&self, player: usize, players: usize) -> Result<(), NetError> {
        let a = self.to_recorded_actions()?;
        validate_arena_actions(&a, player, players)
    }
    fn host_messages(&self) -> &[QuantizedHostMessage] {
        &[]
    }
    /// Match a local submission to its frozen queue prefix. Only inputs frozen by
    /// the simulation can acknowledge pending host messages.
    fn same_local_sample(&self, other: &Self) -> bool {
        self.host_messages().is_empty() && self == other
    }
    /// Optional frame-bound `replay_buffer_clear` override.
    fn replay_buffer_clear(&self) -> Option<bool> {
        None
    }
}

pub(crate) fn validate_arena_actions(
    a: &RecordedActions,
    player: usize,
    players: usize,
) -> Result<(), NetError> {
    if player >= players
        || players > MAX_SEAT_ACTION_MAPS
        || a.seats().any(|s| s.get() as usize != player)
        || a.held()
            .len()
            .max(a.continuous().len())
            .max(a.progress().len())
            > MAX_FIXED_HELD_ACTIONS / players
        || a.edges().len() > MAX_FIXED_EDGES / players
        || a.buffer_discards().len() > MAX_SEAT_ACTION_MAPS / players
    {
        return Err(NetError::InvalidConfig(
            "arena seat or merged action capacity",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct FrameCapacity {
    held: usize,
    continuous: usize,
    edges: usize,
    progress: usize,
    discards: usize,
}

impl FrameCapacity {
    fn include(&mut self, input: &QuantizedInputFrame, predicted: bool) -> Result<(), NetError> {
        fn add(total: &mut usize, count: usize, limit: usize) -> Result<(), NetError> {
            *total = total
                .checked_add(count)
                .filter(|&n| n <= limit)
                .ok_or(nara_input::RecordedActionsError::InvalidSnapshot)?;
            Ok(())
        }
        let continuous = input.continuous.as_ref().unwrap_or(&input.held).len();
        add(
            &mut self.held,
            if predicted {
                continuous
            } else {
                input.held.len()
            },
            MAX_FIXED_HELD_ACTIONS,
        )?;
        add(&mut self.continuous, continuous, MAX_FIXED_HELD_ACTIONS)?;
        add(
            &mut self.progress,
            input.progress.len(),
            MAX_FIXED_HELD_ACTIONS,
        )?;
        if !predicted {
            add(&mut self.edges, input.edges.len(), MAX_FIXED_EDGES)?;
            add(
                &mut self.discards,
                input.buffer_discards.len(),
                MAX_SEAT_ACTION_MAPS,
            )?;
        }
        Ok(())
    }
}

impl QuantizedInputFrame {
    /// Quantizes a validated [`RecordedActions`] snapshot into canonical wire form.
    pub fn from_recorded_actions(
        actions: &RecordedActions,
        replay_buffer_clear: bool,
        host_messages: Vec<QuantizedHostMessage>,
    ) -> Result<Self, NetError> {
        actions.validate()?;
        if host_messages.len() > MAX_QUANTIZED_HOST_MESSAGES {
            return Err(NetError::BudgetExceeded {
                kind: "quantized host messages",
                actual: host_messages.len(),
                limit: MAX_QUANTIZED_HOST_MESSAGES,
            });
        }
        for msg in &host_messages {
            if msg.payload.len() > MAX_QUANTIZED_HOST_MESSAGE_BYTES {
                return Err(NetError::BudgetExceeded {
                    kind: "quantized host message payload",
                    actual: msg.payload.len(),
                    limit: MAX_QUANTIZED_HOST_MESSAGE_BYTES,
                });
            }
        }
        let held = quantize_held(actions.held())?;
        // RecordedActions aliases held when prediction needs no separate baseline.
        // Distinct floats can still collapse to the same lattice point.
        let continuous = if std::ptr::eq(actions.continuous(), actions.held()) {
            None
        } else {
            let baseline = quantize_held(actions.continuous())?;
            (baseline != held).then_some(baseline)
        };

        let mut edges = Vec::with_capacity(actions.edges().len());
        for edge in actions.edges() {
            edges.push(QuantizedActionEdge {
                seat: edge.seat.get(),
                action: edge.action.as_str().to_owned(),
                context: edge.context.as_str().to_owned(),
                phase: edge.phase,
                value: QuantizedActionValue::from_action_value(edge.value)?,
            });
        }

        let mut progress = Vec::with_capacity(actions.progress().len());
        for (seat, action, context, fraction) in actions.progress() {
            progress.push(QuantizedActionProgress {
                seat: seat.get(),
                action: action.as_str().to_owned(),
                context: context.as_str().to_owned(),
                progress: quantize_progress(*fraction)?,
            });
        }
        progress.sort_unstable();

        // validate() already requires strictly increasing discard seats.
        let buffer_discards = actions.buffer_discards().iter().map(|s| s.get()).collect();

        let frame = Self {
            layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
            held,
            continuous,
            edges,
            progress,
            buffer_discards,
            replay_buffer_clear,
            host_messages,
            receipt: None,
        };
        frame.validate()?;
        Ok(frame)
    }

    /// Validates layout version, counts, sorting, uniqueness, and identifier bounds.
    pub fn validate(&self) -> Result<(), NetError> {
        if self.layout_version != QUANTIZED_INPUT_LAYOUT_VERSION {
            return Err(NetError::QuantizationInvalid(
                "unsupported quantized input layout version",
            ));
        }
        if self.held.len() > MAX_FIXED_HELD_ACTIONS
            || self.edges.len() > MAX_FIXED_EDGES
            || self.progress.len() > MAX_FIXED_HELD_ACTIONS
            || self
                .continuous
                .as_ref()
                .is_some_and(|c| c.len() > MAX_FIXED_HELD_ACTIONS)
            || self.buffer_discards.len() > MAX_SEAT_ACTION_MAPS
            || self.host_messages.len() > MAX_QUANTIZED_HOST_MESSAGES
        {
            return Err(NetError::QuantizationInvalid(
                "quantized input collection exceeds limits",
            ));
        }
        validate_held_entries(&self.held)?;
        if let Some(cont) = &self.continuous {
            validate_held_entries(cont)?;
        }
        for edge in &self.edges {
            validate_ident(&edge.action)?;
            validate_ident(&edge.context)?;
            edge.value.to_action_value()?;
        }
        for pair in self.progress.windows(2) {
            if (pair[0].seat, &pair[0].action, &pair[0].context)
                >= (pair[1].seat, &pair[1].action, &pair[1].context)
            {
                return Err(NetError::QuantizationInvalid(
                    "quantized progress entries must be strictly sorted and unique",
                ));
            }
        }
        for entry in &self.progress {
            validate_ident(&entry.action)?;
            validate_ident(&entry.context)?;
        }
        if !self.buffer_discards.windows(2).all(|w| w[0] < w[1]) {
            return Err(NetError::QuantizationInvalid(
                "buffer_discards must be strictly ascending",
            ));
        }
        for msg in &self.host_messages {
            if msg.payload.len() > MAX_QUANTIZED_HOST_MESSAGE_BYTES {
                return Err(NetError::QuantizationInvalid(
                    "host message payload exceeds maximum size",
                ));
            }
        }
        Ok(())
    }

    /// Merges multiple disjoint player frames into one deterministic [`RecordedActions`] snapshot.
    pub fn merge_to_recorded_actions(frames: &[Self]) -> Result<RecordedActions, NetError> {
        let mut capacity = FrameCapacity::default();
        for frame in frames {
            capacity.include(frame, false)?;
        }
        let mut by_seat = BTreeMap::new();
        for frame in frames {
            frame.collect_seats(&mut by_seat)?;
        }
        Ok(RecordedActions::merge_seats(by_seat)?)
    }

    fn collect_seats(
        &self,
        by_seat: &mut BTreeMap<InputSeatId, RecordedActions>,
    ) -> Result<(), NetError> {
        for (seat, actions) in self.to_recorded_actions()?.split_by_seat() {
            if by_seat.insert(seat, actions).is_some() {
                return Err(NetError::InvalidConfig(
                    "duplicate input seat across player frames",
                ));
            }
        }
        Ok(())
    }

    /// Check merged action capacity before publishing any (player, frame, input) confirmations.
    /// Pass the inclusive end of the admitted input window, including sparse future confirmations.
    /// Reelback still owns queue admission, prediction records, and the actual insertions.
    pub fn preflight_input_batch(
        queues: &[reelback_core::InputQueue<Self>],
        batch: &[(usize, BeforeFrame, Self)],
        through: BeforeFrame,
    ) -> Result<(), NetError> {
        let mut pending: Vec<_> = batch.iter().collect();
        pending.sort_unstable_by_key(|(player, frame, _)| (*frame, *player));
        let Some(first) = pending.first().map(|entry| entry.1) else {
            return Ok(());
        };
        // A u16 span covers every Reelback session window and bounds the
        // scan even if a caller passes an untrusted far-future frame number.
        if u16::try_from(through.get().saturating_sub(first.get())).is_err()
            || queues.iter().any(|q| q.floor_frame() > first)
            || batch
                .iter()
                .any(|(player, frame, _)| *player >= queues.len() || *frame > through)
        {
            return Err(NetError::InvalidConfig(
                "input batch outside retained player window",
            ));
        }

        // Keep only a borrowed prediction source per player. A later confirmed input
        // supersedes it, including when both confirmations belong to this batch.
        let mut sources = vec![None; queues.len()];
        let default = Self::default();
        let mut pending = pending.into_iter().peekable();
        for raw in first.get()..=through.get() {
            let frame = BeforeFrame(raw);
            // In gaps only continuous values and progress carry over. Both counts
            // were already checked at the previous occupied frame.
            if pending.peek().is_none_or(|entry| entry.1 != frame)
                && queues.iter().all(|q| q.get_confirmed(frame).is_none())
            {
                continue;
            }
            while let Some((player, _, input)) = pending.next_if(|entry| entry.1 == frame) {
                let source = &mut sources[*player];
                if matches!(*source, Some((at, prior)) if at == frame && prior != input)
                    || queues[*player]
                        .get_confirmed(frame)
                        .is_some_and(|prior| prior != input)
                {
                    return Err(NetError::InvalidConfig("conflicting input confirmation"));
                }
                *source = Some((frame, input));
            }
            // Keep borrowed confirmations and prediction sources until the complete frame
            // fits. Only Reelback can resolve evicted predecessors and retired players.
            let mut capacity = FrameCapacity::default();
            let mut inputs = Vec::with_capacity(queues.len());
            for (player, queue) in queues.iter().enumerate() {
                use std::borrow::Cow;
                let (input, prediction) = if let Some(confirmed) = queue.get_confirmed(frame) {
                    sources[player] = None;
                    (Cow::Borrowed(confirmed), None)
                } else if let Some((at, proposed)) = sources[player] {
                    (Cow::Borrowed(proposed), (at != frame).then_some(at))
                } else {
                    let (input, _) = queue
                        .peek_for_sim(player, frame, &NaraInputPredictor, &default)
                        .map_err(|_| NetError::InvalidConfig("missing retained player input"))?;
                    (Cow::Owned(input), None)
                };
                capacity.include(&input, prediction.is_some())?;
                inputs.push((input, prediction));
            }
            let mut by_seat = BTreeMap::new();
            for (player, (input, prediction)) in inputs.into_iter().enumerate() {
                if let Some(at) = prediction {
                    NaraInputPredictor
                        .predict(
                            PredictionContext {
                                player,
                                target_frame: frame,
                                last_confirmed_frame: Some(at),
                            },
                            Some(&input),
                            &default,
                        )
                        .collect_seats(&mut by_seat)?;
                } else {
                    input.collect_seats(&mut by_seat)?;
                }
            }
            RecordedActions::merge_seats(by_seat)?;
        }
        Ok(())
    }

    /// Returns the deterministic wire size and validates against usable MTU limits BEFORE
    /// committing the frame to any transport or `ArenaRoom` send history (P1-16).
    pub fn validate_mtu(&self, usable_mtu: usize, mode_b_limit: bool) -> Result<Vec<u8>, NetError> {
        let mut bytes = Vec::new();
        Self::encode_input(self, &mut bytes)
            .map_err(|_| NetError::QuantizationInvalid("failed to encode quantized input"))?;
        validate_input_mtu(bytes.len(), usable_mtu, mode_b_limit)?;
        Ok(bytes)
    }
}

impl NetworkInput for QuantizedInputFrame {
    fn layout_version() -> u16 {
        QUANTIZED_INPUT_LAYOUT_VERSION
    }
    fn to_recorded_actions(&self) -> Result<RecordedActions, NetError> {
        self.validate()?;
        let mut held = Vec::with_capacity(self.held.len());
        for entry in &self.held {
            held.push((
                InputSeatId::new(entry.seat),
                ActionId::new(&entry.action)
                    .map_err(|_| NetError::QuantizationInvalid("invalid action id"))?,
                ActionContext::new(&entry.context)
                    .map_err(|_| NetError::QuantizationInvalid("invalid action context"))?,
                entry.value.to_action_value()?,
            ));
        }
        let mut edges = Vec::with_capacity(self.edges.len());
        for edge in &self.edges {
            edges.push(ActionEdge {
                seat: InputSeatId::new(edge.seat),
                action: ActionId::new(&edge.action)
                    .map_err(|_| NetError::QuantizationInvalid("invalid edge action id"))?,
                context: ActionContext::new(&edge.context)
                    .map_err(|_| NetError::QuantizationInvalid("invalid edge context"))?,
                phase: edge.phase,
                value: edge.value.to_action_value()?,
                binding: None,
            });
        }
        let mut progress = Vec::with_capacity(self.progress.len());
        for entry in &self.progress {
            progress.push((
                InputSeatId::new(entry.seat),
                ActionId::new(&entry.action)
                    .map_err(|_| NetError::QuantizationInvalid("invalid progress action id"))?,
                ActionContext::new(&entry.context)
                    .map_err(|_| NetError::QuantizationInvalid("invalid progress context"))?,
                dequantize_progress(entry.progress),
            ));
        }
        let mut recorded = RecordedActions::from_parts(held, edges, progress)?;
        if let Some(cont) = &self.continuous {
            let mut c_held = Vec::with_capacity(cont.len());
            for entry in cont {
                c_held.push((
                    InputSeatId::new(entry.seat),
                    ActionId::new(&entry.action)
                        .map_err(|_| NetError::QuantizationInvalid("invalid continuous id"))?,
                    ActionContext::new(&entry.context)
                        .map_err(|_| NetError::QuantizationInvalid("invalid continuous context"))?,
                    entry.value.to_action_value()?,
                ));
            }
            recorded = recorded.with_continuous(c_held)?;
        }
        if !self.buffer_discards.is_empty() {
            recorded = recorded
                .with_buffer_discards(self.buffer_discards.iter().copied().map(InputSeatId::new))?;
        }
        Ok(recorded)
    }

    fn same_local_sample(&self, other: &Self) -> bool {
        self == other
            && (self.host_messages.is_empty()
                || matches!((&self.receipt, &other.receipt), (Some(a), Some(b)) if std::sync::Arc::ptr_eq(&a.0,&b.0)))
    }
    fn host_messages(&self) -> &[QuantizedHostMessage] {
        &self.host_messages
    }
    fn replay_buffer_clear(&self) -> Option<bool> {
        Some(self.replay_buffer_clear)
    }
}

/// Validates encoded input length against Mode A / Mode B MTU and payload caps BEFORE
/// submitting to `ArenaRoom` or `ClientRoom` (P1-16).
pub fn validate_input_mtu(
    encoded_bytes: usize,
    usable_mtu: usize,
    mode_b_limit: bool,
) -> Result<(), NetError> {
    if encoded_bytes > usize::from(u16::MAX) {
        return Err(NetError::MtuExceeded {
            encoded_bytes,
            usable_mtu,
        });
    }
    if mode_b_limit {
        let cap = usable_mtu.min(MODE_B_MAX_INPUT_BYTES);
        if encoded_bytes > cap {
            return Err(NetError::MtuExceeded {
                encoded_bytes,
                usable_mtu: cap,
            });
        }
        return Ok(());
    }
    if usable_mtu < MODE_A_MIN_MTU
        || MODE_A_INPUT_HEADER_BYTES.saturating_add(encoded_bytes) > usable_mtu
    {
        return Err(NetError::MtuExceeded {
            encoded_bytes,
            usable_mtu,
        });
    }
    Ok(())
}

/// Custom Mode A / rollback input predictor that carries forward continuous held values and
/// hold progress while clearing one-shot edges, host messages, and buffer-clear discards (P1-14).
#[derive(Clone, Copy, Debug, Default)]
pub struct NaraInputPredictor;

impl InputPredictor<QuantizedInputFrame> for NaraInputPredictor {
    fn predict(
        &self,
        _ctx: PredictionContext,
        last_confirmed: Option<&QuantizedInputFrame>,
        default_input: &QuantizedInputFrame,
    ) -> QuantizedInputFrame {
        let prev = last_confirmed.unwrap_or(default_input);
        let carried_held = prev
            .continuous
            .as_ref()
            .cloned()
            .unwrap_or_else(|| prev.held.clone());
        QuantizedInputFrame {
            layout_version: prev.layout_version,
            held: carried_held,
            continuous: None,
            edges: Vec::new(),
            progress: prev.progress.clone(),
            buffer_discards: Vec::new(),
            replay_buffer_clear: false,
            host_messages: Vec::new(),
            receipt: None,
        }
    }
}

// --- Static binary InputCodec for QuantizedInputFrame (strictly consumes all bytes) ---

impl InputCodec for QuantizedInputFrame {
    fn encode_input(input: &Self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        if input.validate().is_err() {
            return Err(EncodeError::ValueOutOfRange);
        }
        out.extend_from_slice(&input.layout_version.to_le_bytes());
        let flags: u8 =
            u8::from(input.continuous.is_some()) | (u8::from(input.replay_buffer_clear) << 1);
        out.push(flags);
        encode_held_slice(&input.held, out)?;
        if let Some(cont) = &input.continuous {
            encode_held_slice(cont, out)?;
        }
        write_u16(input.edges.len(), out)?;
        for edge in &input.edges {
            out.extend_from_slice(&edge.seat.to_le_bytes());
            write_str(&edge.action, out)?;
            write_str(&edge.context, out)?;
            out.push(match edge.phase {
                ActionPhase::Started => 0,
                ActionPhase::Changed => 1,
                ActionPhase::Released => 2,
            });
            encode_value(edge.value, out);
        }
        write_u16(input.progress.len(), out)?;
        for entry in &input.progress {
            out.extend_from_slice(&entry.seat.to_le_bytes());
            write_str(&entry.action, out)?;
            write_str(&entry.context, out)?;
            out.extend_from_slice(&entry.progress.to_le_bytes());
        }
        write_u16(input.buffer_discards.len(), out)?;
        for seat in &input.buffer_discards {
            out.extend_from_slice(&seat.to_le_bytes());
        }
        write_u16(input.host_messages.len(), out)?;
        for msg in &input.host_messages {
            out.extend_from_slice(&msg.type_tag.to_le_bytes());
            write_u16(msg.payload.len(), out)?;
            out.extend_from_slice(&msg.payload);
        }
        Ok(())
    }

    fn decode_input(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut cursor = ByteCursor(bytes);
        let layout_version = cursor.read_u16()?;
        if layout_version != QUANTIZED_INPUT_LAYOUT_VERSION {
            return Err(DecodeError::ValueOutOfRange);
        }
        let flags = cursor.read_u8()?;
        if flags & !0b11 != 0 {
            return Err(DecodeError::ValueOutOfRange);
        }
        let has_continuous = (flags & 0b01) != 0;
        let replay_buffer_clear = (flags & 0b10) != 0;
        let held = decode_held_vec(&mut cursor)?;
        let continuous = if has_continuous {
            Some(decode_held_vec(&mut cursor)?)
        } else {
            None
        };
        let edge_count = usize::from(cursor.read_u16()?);
        if edge_count > MAX_FIXED_EDGES {
            return Err(DecodeError::ValueOutOfRange);
        }
        let mut edges = Vec::with_capacity(edge_count);
        for _ in 0..edge_count {
            let seat = cursor.read_u32()?;
            let action = cursor.read_str()?;
            let context = cursor.read_str()?;
            let phase = match cursor.read_u8()? {
                0 => ActionPhase::Started,
                1 => ActionPhase::Changed,
                2 => ActionPhase::Released,
                _ => return Err(DecodeError::ValueOutOfRange),
            };
            let value = decode_value(&mut cursor)?;
            edges.push(QuantizedActionEdge {
                seat,
                action,
                context,
                phase,
                value,
            });
        }
        let progress_count = usize::from(cursor.read_u16()?);
        if progress_count > MAX_FIXED_HELD_ACTIONS {
            return Err(DecodeError::ValueOutOfRange);
        }
        let mut progress = Vec::with_capacity(progress_count);
        for _ in 0..progress_count {
            let seat = cursor.read_u32()?;
            let action = cursor.read_str()?;
            let context = cursor.read_str()?;
            let raw = cursor.read_u16()?;
            progress.push(QuantizedActionProgress {
                seat,
                action,
                context,
                progress: raw,
            });
        }
        let discard_count = usize::from(cursor.read_u16()?);
        if discard_count > MAX_SEAT_ACTION_MAPS {
            return Err(DecodeError::ValueOutOfRange);
        }
        let mut buffer_discards = Vec::with_capacity(discard_count);
        for _ in 0..discard_count {
            buffer_discards.push(cursor.read_u32()?);
        }
        let msg_count = usize::from(cursor.read_u16()?);
        if msg_count > MAX_QUANTIZED_HOST_MESSAGES {
            return Err(DecodeError::ValueOutOfRange);
        }
        let mut host_messages = Vec::with_capacity(msg_count);
        for _ in 0..msg_count {
            let type_tag = cursor.read_u32()?;
            let len = usize::from(cursor.read_u16()?);
            if len > MAX_QUANTIZED_HOST_MESSAGE_BYTES {
                return Err(DecodeError::ValueOutOfRange);
            }
            let payload = cursor.read_bytes(len)?.to_vec();
            host_messages.push(QuantizedHostMessage { type_tag, payload });
        }
        if !cursor.0.is_empty() {
            return Err(DecodeError::ValueOutOfRange);
        }
        let frame = Self {
            layout_version,
            held,
            continuous,
            edges,
            progress,
            buffer_discards,
            replay_buffer_clear,
            host_messages,
            receipt: None,
        };
        frame.validate().map_err(|_| DecodeError::ValueOutOfRange)?;
        Ok(frame)
    }
}

fn validate_ident(s: &str) -> Result<(), NetError> {
    if s.is_empty() || s.len() > MAX_ACTION_IDENTIFIER_BYTES || s.chars().any(char::is_control) {
        return Err(NetError::QuantizationInvalid("invalid action identifier"));
    }
    Ok(())
}

fn quantize_held(
    rows: &[nara_input::RecordedHeldAction],
) -> Result<Vec<QuantizedHeldAction>, NetError> {
    let mut held = Vec::with_capacity(rows.len());
    for (seat, action, context, value) in rows {
        held.push(QuantizedHeldAction {
            seat: seat.get(),
            action: action.as_str().to_owned(),
            context: context.as_str().to_owned(),
            value: QuantizedActionValue::from_action_value(*value)?,
        });
    }
    // The wire orders unique keys by action before context, unlike RecordedActions.
    held.sort_unstable();
    Ok(held)
}

fn validate_held_entries(entries: &[QuantizedHeldAction]) -> Result<(), NetError> {
    for pair in entries.windows(2) {
        if (pair[0].seat, &pair[0].action, &pair[0].context)
            >= (pair[1].seat, &pair[1].action, &pair[1].context)
        {
            return Err(NetError::QuantizationInvalid(
                "quantized held entries must be strictly sorted and unique",
            ));
        }
    }
    for entry in entries {
        validate_ident(&entry.action)?;
        validate_ident(&entry.context)?;
        entry.value.to_action_value()?;
    }
    Ok(())
}

fn write_u16(len: usize, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    let val = u16::try_from(len).map_err(|_| EncodeError::ValueOutOfRange)?;
    out.extend_from_slice(&val.to_le_bytes());
    Ok(())
}

fn write_str(s: &str, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    write_u16(s.len(), out)?;
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn encode_value(value: QuantizedActionValue, out: &mut Vec<u8>) {
    match value {
        QuantizedActionValue::Button(b) => {
            out.push(0);
            out.push(u8::from(b));
        }
        QuantizedActionValue::Axis(v) => {
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        QuantizedActionValue::Axis2d(x, y) => {
            out.push(2);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
        }
    }
}

fn encode_held_slice(
    entries: &[QuantizedHeldAction],
    out: &mut Vec<u8>,
) -> Result<(), EncodeError> {
    write_u16(entries.len(), out)?;
    for entry in entries {
        out.extend_from_slice(&entry.seat.to_le_bytes());
        write_str(&entry.action, out)?;
        write_str(&entry.context, out)?;
        encode_value(entry.value, out);
    }
    Ok(())
}

struct ByteCursor<'a>(&'a [u8]);

impl<'a> ByteCursor<'a> {
    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        if self.0.len() < len {
            return Err(DecodeError::UnexpectedEof);
        }
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Ok(head)
    }

    fn read_u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, DecodeError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_i16(&mut self) -> Result<i16, DecodeError> {
        let b = self.read_bytes(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, DecodeError> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_str(&mut self) -> Result<String, DecodeError> {
        let len = usize::from(self.read_u16()?);
        if len == 0 || len > MAX_ACTION_IDENTIFIER_BYTES {
            return Err(DecodeError::ValueOutOfRange);
        }
        let raw = self.read_bytes(len)?;
        let s = core::str::from_utf8(raw).map_err(|_| DecodeError::ValueOutOfRange)?;
        Ok(s.to_owned())
    }
}

fn decode_value(cursor: &mut ByteCursor<'_>) -> Result<QuantizedActionValue, DecodeError> {
    match cursor.read_u8()? {
        0 => match cursor.read_u8()? {
            0 => Ok(QuantizedActionValue::Button(false)),
            1 => Ok(QuantizedActionValue::Button(true)),
            _ => Err(DecodeError::ValueOutOfRange),
        },
        1 => Ok(QuantizedActionValue::Axis(cursor.read_i16()?)),
        2 => Ok(QuantizedActionValue::Axis2d(
            cursor.read_i16()?,
            cursor.read_i16()?,
        )),
        _ => Err(DecodeError::ValueOutOfRange),
    }
}

fn decode_held_vec(cursor: &mut ByteCursor<'_>) -> Result<Vec<QuantizedHeldAction>, DecodeError> {
    let count = usize::from(cursor.read_u16()?);
    if count > MAX_FIXED_HELD_ACTIONS {
        return Err(DecodeError::ValueOutOfRange);
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let seat = cursor.read_u32()?;
        let action = cursor.read_str()?;
        let context = cursor.read_str()?;
        let value = decode_value(cursor)?;
        entries.push(QuantizedHeldAction {
            seat,
            action,
            context,
            value,
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis2d_quantization_handles_p1_15_counterexample_and_all_quadrants() {
        // P1-15 exact counterexample where independent rounding gives (3993, 32523) and
        // decoded len_sq = 1.00001228 > 1 + 4 * EPSILON.
        let counterexample = Vec2::new(0.12186934, 0.99254614);
        let (qx, qy) = quantize_axis2d(counterexample).unwrap();
        let decoded = dequantize_axis2d(qx, qy).unwrap();
        assert!(decoded.length_squared() <= UNIT_DISK_LIMIT_SQ);

        // Sweep all four quadrants on the unit circle.
        for deg in 0..3600 {
            let rad = (deg as f32).to_radians() / 10.0;
            let v = Vec2::new(rad.cos(), rad.sin());
            let (x, y) = quantize_axis2d(v).unwrap();
            let out = dequantize_axis2d(x, y).unwrap();
            assert!(
                out.length_squared() <= UNIT_DISK_LIMIT_SQ,
                "angle {deg}: decoded {out:?} exceeded unit disk"
            );
            let recorded = RecordedActions::from_parts(
                [(
                    InputSeatId::new(0),
                    ActionId::new("move").unwrap(),
                    ActionContext::gameplay(),
                    ActionValue::axis2d(out),
                )],
                [],
                [],
            );
            assert!(recorded.is_ok(), "angle {deg} rejected by RecordedActions");
        }
    }

    #[test]
    fn axis_quantization_rejects_invalid_and_normalizes_negative_zero() {
        assert_eq!(quantize_axis2d(Vec2::new(-0.0, -0.0)).unwrap(), (0, 0));
        assert!(quantize_axis2d(Vec2::new(f32::NAN, 0.0)).is_err());
        assert!(quantize_axis2d(Vec2::new(1.5, 0.0)).is_err());
        assert!(dequantize_axis1d(i16::MIN).is_err());
        assert!(dequantize_axis2d(i16::MIN, 0).is_err());
        assert!(dequantize_axis2d(32_767, 32_767).is_err());
    }

    #[test]
    fn wire_orders_by_action_and_omits_equivalent_continuous_values() {
        let row = |action: &str, context: &str, value| {
            (
                InputSeatId::PRIMARY,
                ActionId::new(action).unwrap(),
                ActionContext::new(context).unwrap(),
                ActionValue::Axis(AxisValue::new(value).unwrap()),
            )
        };
        let original =
            RecordedActions::from_parts([row("z", "a", 0.5), row("a", "z", 1.0)], [], []).unwrap();
        let encode = |actions: &RecordedActions| {
            QuantizedInputFrame::from_recorded_actions(actions, false, vec![]).unwrap()
        };
        let frame = encode(&original);
        assert_eq!(frame.held[0].action, "a");
        assert!(frame.continuous.is_none());
        let equivalent = original
            .with_continuous([row("z", "a", 0.500001), row("a", "z", 1.0)])
            .unwrap();
        assert_eq!(encode(&equivalent), frame);
        let different = equivalent.with_continuous([]).unwrap();
        assert_eq!(encode(&different).continuous, Some(vec![]));
    }

    #[test]
    fn predictor_strips_edges_discards_and_host_messages_while_keeping_continuous() {
        let base = RecordedActions::from_parts(
            [(
                InputSeatId::new(0),
                ActionId::new("move").unwrap(),
                ActionContext::gameplay(),
                ActionValue::axis2d(Vec2::new(1.0, 0.0)),
            )],
            [ActionEdge {
                seat: InputSeatId::new(0),
                action: ActionId::new("jump").unwrap(),
                context: ActionContext::gameplay(),
                phase: ActionPhase::Started,
                value: ActionValue::Button(true),
                binding: None,
            }],
            [(
                InputSeatId::new(0),
                ActionId::new("charge").unwrap(),
                ActionContext::gameplay(),
                0.5,
            )],
        )
        .unwrap()
        .with_buffer_discards([InputSeatId::new(0)])
        .unwrap();

        let frame = QuantizedInputFrame::from_recorded_actions(
            &base,
            true,
            vec![QuantizedHostMessage {
                type_tag: 7,
                payload: vec![1, 2, 3],
            }],
        )
        .unwrap();

        let mut wire = Vec::new();
        QuantizedInputFrame::encode_input(&frame, &mut wire).unwrap();
        let decoded = QuantizedInputFrame::decode_input(&wire).unwrap();
        assert_eq!(decoded, frame);

        // Trailing garbage must be rejected.
        wire.push(0xAA);
        assert!(QuantizedInputFrame::decode_input(&wire).is_err());

        let predicted = NaraInputPredictor.predict(
            PredictionContext {
                player: 0,
                target_frame: BeforeFrame(5),
                last_confirmed_frame: Some(BeforeFrame(4)),
            },
            Some(&frame),
            &QuantizedInputFrame::default(),
        );
        for tick in 0..3 {
            assert_eq!(
                NaraInputPredictor.predict(
                    PredictionContext {
                        player: 0,
                        target_frame: BeforeFrame(tick),
                        last_confirmed_frame: None
                    },
                    None,
                    &frame
                ),
                predicted
            );
        }
        assert!(frame.validate_arena_input(0, 2).is_ok());
        assert!(frame.validate_arena_input(1, 2).is_err());
        let mut huge = frame.clone();
        huge.edges
            .resize(MAX_FIXED_EDGES / 2 + 1, frame.edges[0].clone());
        assert!(huge.to_recorded_actions().is_ok());
        assert!(huge.validate_arena_input(0, 2).is_err());
        assert_eq!(predicted.held, frame.held);
        assert_eq!(predicted.progress, frame.progress);
        assert!(predicted.edges.is_empty());
        assert!(predicted.buffer_discards.is_empty());
        assert!(!predicted.replay_buffer_clear);
        assert!(predicted.host_messages.is_empty());
    }

    #[test]
    fn mtu_validation_enforces_mode_a_and_mode_b_bounds_before_commit() {
        assert!(validate_input_mtu(33, 50, false).is_ok());
        assert!(validate_input_mtu(34, 50, false).is_err());
        assert!(validate_input_mtu(10, 49, false).is_err());
        assert!(validate_input_mtu(1024, 1200, true).is_ok());
        assert!(validate_input_mtu(1025, 1200, true).is_err());
    }
}
