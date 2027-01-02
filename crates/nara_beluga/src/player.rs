use crate::{BelugaAsset, BelugaError, BelugaRenderScratch, BelugaSocket2d};
use beluga_core::{
    AnimSnapshot, AnimationState, BlendMode, EventRecord, ExpressionMixer, ExpressionSnapshot,
    MixBlend, RigBounds, RigData, RigInstance, RigSnapshot, SpringRigState, StateMachineInstance,
    StateMachineSnapshot, TrackLifecycleEvent,
};
use nara_app::{
    App, CoreStage, FixedBytes, FixedCheckpoint, FixedTime, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginGroup, PluginGroupBuilder, PluginId, RealTime,
    RollbackCompatibility,
};
use nara_asset::{AssetLoadSet, AssetSlotRevision, Assets, Handle};
use nara_ecs::{
    Component, Entity, Local, Message, MessageWriter, Query, Res, Without, World,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_render_data::{DynamicGeometry2d, DynamicMesh2d};
use std::{collections::VecDeque, sync::Arc};

/// Plugin ID for the deterministic Tier 1 Beluga simulation plugin.
pub const BELUGA_SIM_PLUGIN_ID: PluginId = PluginId::new("nara.beluga.sim");

/// Plugin ID for the Tier 2 Beluga presentation (springs + `DynamicMesh2d` publication) plugin.
pub const BELUGA_PRESENTATION_PLUGIN_ID: PluginId = PluginId::new("nara.beluga.presentation");

/// System set running authoritative Beluga simulation in [`CoreStage::FixedUpdate`].
#[derive(SystemSet, Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct BelugaSimSet;

/// System set running Beluga visual springs and [`DynamicMesh2d`] publication in
/// [`CoreStage::PostUpdate`].
#[derive(SystemSet, Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct BelugaPresentationSet;

/// Deterministic Tier 1 command queued onto a [`BelugaSim`] component.
#[derive(Debug, Clone, PartialEq)]
pub enum BelugaCommand {
    SetClip {
        track: u16,
        clip: u16,
        looping: bool,
        mix_duration: f32,
        blend: MixBlend,
    },
    AddClip {
        track: u16,
        clip: u16,
        looping: bool,
        delay: f32,
        mix_duration: f32,
        blend: MixBlend,
    },
    SetEmpty {
        track: u16,
        mix_duration: f32,
    },
    SetParam {
        param: u16,
        value: f32,
    },
    SetSkin {
        skin: Option<u16>,
    },
    CombineSkins {
        skins: Vec<u16>,
    },
    SetClipInertial {
        track: u16,
        clip: u16,
        looped: bool,
        blend_duration: f32,
    },
    FireTrigger {
        machine: u16,
        trigger: u16,
    },
    SetExpression(u16),
    AddExpression(u16),
    ClearExpression(u16),
    ClearExpressions,
}

impl BelugaCommand {
    fn apply(self, sim: &mut BelugaSim) -> Result<(), BelugaError> {
        let data = &sim.rig.data;
        match self {
            Self::SetClip {
                track,
                clip,
                looping,
                mix_duration,
                blend,
            } => {
                if usize::from(clip) >= data.clips.len() {
                    return Err(BelugaError::InvalidClip(clip));
                }
                if !mix_duration.is_finite() || mix_duration < 0.0 {
                    return Err(BelugaError::InvalidMixDuration(mix_duration));
                }
                sim.anim
                    .set_animation(track, clip, looping, mix_duration, blend);
            }
            Self::AddClip {
                track,
                clip,
                looping,
                delay,
                mix_duration,
                blend,
            } => {
                if usize::from(clip) >= data.clips.len() {
                    return Err(BelugaError::InvalidClip(clip));
                }
                if !delay.is_finite() {
                    return Err(BelugaError::InvalidDelay(delay));
                }
                if !mix_duration.is_finite() || mix_duration < 0.0 {
                    return Err(BelugaError::InvalidMixDuration(mix_duration));
                }
                sim.anim
                    .add_animation(track, clip, looping, delay, mix_duration, blend);
            }
            Self::SetEmpty {
                track,
                mix_duration,
            } => {
                if !mix_duration.is_finite() || mix_duration < 0.0 {
                    return Err(BelugaError::InvalidMixDuration(mix_duration));
                }
                sim.anim.set_empty_animation(track, mix_duration);
            }
            Self::SetParam { param, value } => {
                let idx = usize::from(param);
                let Some(def) = data.params.get(idx) else {
                    return Err(BelugaError::InvalidParam(param));
                };
                if !value.is_finite() {
                    return Err(BelugaError::InvalidParamValue(value));
                }
                let clamped = def.clamp(value);
                sim.base_params[idx] = clamped;
                sim.rig.params[idx] = clamped;
            }
            Self::SetSkin { skin } => {
                if let Some(s) = skin
                    && usize::from(s) >= data.skins.len()
                {
                    return Err(BelugaError::InvalidSkin(s));
                }
                sim.rig.set_skin(skin);
            }
            Self::CombineSkins { skins } => {
                for &s in &skins {
                    if usize::from(s) >= data.skins.len() {
                        return Err(BelugaError::InvalidSkin(s));
                    }
                }
                sim.rig.combine_skins(&skins);
            }
            Self::SetClipInertial {
                track,
                clip,
                looped,
                blend_duration,
            } => {
                if usize::from(clip) >= data.clips.len() {
                    return Err(BelugaError::InvalidClip(clip));
                }
                if !blend_duration.is_finite() || blend_duration < 0.0 {
                    return Err(BelugaError::InvalidMixDuration(blend_duration));
                }
                let blend = if track == 0 {
                    MixBlend::First
                } else {
                    MixBlend::Replace
                };
                sim.anim
                    .set_animation_inertial(track, clip, looped, blend_duration, blend);
            }
            Self::FireTrigger { machine, trigger } => {
                let Some(sm) = sim.state_machines.get_mut(usize::from(machine)) else {
                    return Err(BelugaError::InvalidStateMachine(machine));
                };
                if usize::from(trigger) >= sm.triggers.len() {
                    return Err(BelugaError::InvalidTrigger { machine, trigger });
                }
                sm.fire_trigger(trigger);
            }
            Self::SetExpression(index) => {
                let len = data.expressions.len();
                if usize::from(index) >= len {
                    return Err(BelugaError::InvalidExpression { index, len });
                }
                sim.expressions.set_expression(index);
            }
            Self::AddExpression(index) => {
                let len = data.expressions.len();
                if usize::from(index) >= len {
                    return Err(BelugaError::InvalidExpression { index, len });
                }
                sim.expressions.add_expression(index);
            }
            Self::ClearExpression(index) => {
                let len = data.expressions.len();
                if usize::from(index) >= len {
                    return Err(BelugaError::InvalidExpression { index, len });
                }
                sim.expressions.clear_expression(index);
            }
            Self::ClearExpressions => {
                sim.expressions.clear_all();
            }
        }
        Ok(())
    }

    fn encode(&self, out: &mut FixedBytes<'_>) {
        match self {
            Self::SetClip {
                track,
                clip,
                looping,
                mix_duration,
                blend,
            } => {
                out.tag(0);
                out.u64(u64::from(*track));
                out.u64(u64::from(*clip));
                out.flag(*looping);
                out.f32(*mix_duration);
                out.tag(mix_blend_tag(*blend));
            }
            Self::AddClip {
                track,
                clip,
                looping,
                delay,
                mix_duration,
                blend,
            } => {
                out.tag(1);
                out.u64(u64::from(*track));
                out.u64(u64::from(*clip));
                out.flag(*looping);
                out.f32(*delay);
                out.f32(*mix_duration);
                out.tag(mix_blend_tag(*blend));
            }
            Self::SetEmpty {
                track,
                mix_duration,
            } => {
                out.tag(2);
                out.u64(u64::from(*track));
                out.f32(*mix_duration);
            }
            Self::SetParam { param, value } => {
                out.tag(3);
                out.u64(u64::from(*param));
                out.f32(*value);
            }
            Self::SetSkin { skin } => {
                out.tag(4);
                out.option(*skin, |o, s| o.u64(u64::from(s)));
            }
            Self::CombineSkins { skins } => {
                out.tag(5);
                out.len_prefix(skins.len());
                for &s in skins {
                    out.u64(u64::from(s));
                }
            }
            Self::SetClipInertial {
                track,
                clip,
                looped,
                blend_duration,
            } => {
                out.tag(6);
                out.u64(u64::from(*track));
                out.u64(u64::from(*clip));
                out.flag(*looped);
                out.f32(*blend_duration);
            }
            Self::FireTrigger { machine, trigger } => {
                out.tag(7);
                out.u64(u64::from(*machine));
                out.u64(u64::from(*trigger));
            }
            Self::SetExpression(index) => {
                out.tag(8);
                out.u64(u64::from(*index));
            }
            Self::AddExpression(index) => {
                out.tag(9);
                out.u64(u64::from(*index));
            }
            Self::ClearExpression(index) => {
                out.tag(10);
                out.u64(u64::from(*index));
            }
            Self::ClearExpressions => {
                out.tag(11);
            }
        }
    }

    fn same_fixed_state(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::SetClip {
                    track: t0,
                    clip: c0,
                    looping: l0,
                    mix_duration: m0,
                    blend: b0,
                },
                Self::SetClip {
                    track: t1,
                    clip: c1,
                    looping: l1,
                    mix_duration: m1,
                    blend: b1,
                },
            ) => t0 == t1 && c0 == c1 && l0 == l1 && same_f32(*m0, *m1) && b0 == b1,
            (
                Self::AddClip {
                    track: t0,
                    clip: c0,
                    looping: l0,
                    delay: d0,
                    mix_duration: m0,
                    blend: b0,
                },
                Self::AddClip {
                    track: t1,
                    clip: c1,
                    looping: l1,
                    delay: d1,
                    mix_duration: m1,
                    blend: b1,
                },
            ) => {
                t0 == t1
                    && c0 == c1
                    && l0 == l1
                    && same_f32(*d0, *d1)
                    && same_f32(*m0, *m1)
                    && b0 == b1
            }
            (
                Self::SetEmpty {
                    track: t0,
                    mix_duration: m0,
                },
                Self::SetEmpty {
                    track: t1,
                    mix_duration: m1,
                },
            ) => t0 == t1 && same_f32(*m0, *m1),
            (
                Self::SetParam {
                    param: p0,
                    value: v0,
                },
                Self::SetParam {
                    param: p1,
                    value: v1,
                },
            ) => p0 == p1 && same_f32(*v0, *v1),
            (Self::SetSkin { skin: s0 }, Self::SetSkin { skin: s1 }) => s0 == s1,
            (Self::CombineSkins { skins: s0 }, Self::CombineSkins { skins: s1 }) => s0 == s1,
            (
                Self::SetClipInertial {
                    track: t0,
                    clip: c0,
                    looped: l0,
                    blend_duration: b0,
                },
                Self::SetClipInertial {
                    track: t1,
                    clip: c1,
                    looped: l1,
                    blend_duration: b1,
                },
            ) => t0 == t1 && c0 == c1 && l0 == l1 && same_f32(*b0, *b1),
            (
                Self::FireTrigger {
                    machine: m0,
                    trigger: t0,
                },
                Self::FireTrigger {
                    machine: m1,
                    trigger: t1,
                },
            ) => m0 == m1 && t0 == t1,
            (Self::SetExpression(a), Self::SetExpression(b)) => a == b,
            (Self::AddExpression(a), Self::AddExpression(b)) => a == b,
            (Self::ClearExpression(a), Self::ClearExpression(b)) => a == b,
            (Self::ClearExpressions, Self::ClearExpressions) => true,
            _ => false,
        }
    }
}

/// Complete Tier 1 rollback snapshot for [`BelugaSim`], including rig identity, queued commands,
/// state machines, expression mixer, base parameters, and pose revision.
#[derive(Debug, Clone, PartialEq)]
pub struct BelugaSimSnapshot {
    pub rig_data: Arc<RigData>,
    pub rig: RigSnapshot,
    pub anim: AnimSnapshot,
    pub state_machines: Vec<StateMachineSnapshot>,
    pub expressions: ExpressionSnapshot,
    pub base_params: Vec<f32>,
    pub commands: VecDeque<BelugaCommand>,
    pub pose_revision: u64,
}

/// Authored clip event emitted during [`BelugaSimSet`].
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct BelugaEvent {
    pub entity: Entity,
    pub record: EventRecord,
}

/// Track lifecycle event emitted during [`BelugaSimSet`].
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct BelugaLifecycle {
    pub entity: Entity,
    pub event: TrackLifecycleEvent,
}

/// Failure emitted by Beluga simulation or presentation systems.
#[derive(Message, Debug, Clone, PartialEq)]
pub struct BelugaFailure {
    pub entity: Entity,
    pub error: BelugaError,
}

/// Tier 1 authoritative Beluga simulation component.
///
/// Stepped strictly in [`CoreStage::FixedUpdate`] using [`FixedTime`] with zero wall-clock reads.
#[derive(Component, Debug, Clone)]
pub struct BelugaSim {
    asset: BelugaAsset,
    source: Option<(Handle<BelugaAsset>, Option<AssetSlotRevision>)>,
    asset_revision: u64,
    rig: RigInstance,
    anim: AnimationState,
    state_machines: Vec<StateMachineInstance>,
    expressions: ExpressionMixer,
    bounds: RigBounds,
    base_params: Vec<f32>,
    commands: VecDeque<BelugaCommand>,
    events: Vec<EventRecord>,
    lifecycle: Vec<TrackLifecycleEvent>,
    pose_revision: u64,
}

impl BelugaSim {
    /// Creates a new authoritative Beluga simulation instance initialized to its rest pose.
    pub fn new(asset: BelugaAsset) -> Self {
        let rig = RigInstance::new(asset.data().clone());
        let state_machines = rig
            .data
            .state_machines
            .iter()
            .map(StateMachineInstance::new)
            .collect();
        let expressions = ExpressionMixer::new(&rig.data);
        let base_params = rig.params.clone();
        let mut anim = AnimationState::with_capacity(8, 32);
        anim.prewarm_inertializers(rig.data.bones.len());
        anim.set_mix_table(rig.data.mix_table.clone());
        let mut bounds = RigBounds::new();
        bounds.update(&rig);
        Self {
            asset,
            source: None,
            asset_revision: 1,
            rig,
            anim,
            state_machines,
            expressions,
            bounds,
            base_params,
            commands: VecDeque::new(),
            events: Vec::new(),
            lifecycle: Vec::new(),
            pose_revision: 1,
        }
    }

    /// Creates a new authoritative Beluga simulation from a resident [`Handle<BelugaAsset>`]
    /// and automatically tracks hot-reloads published into [`Assets<BelugaAsset>`].
    pub fn with_handle(
        handle: Handle<BelugaAsset>,
        assets: &Assets<BelugaAsset>,
    ) -> Result<Self, BelugaError> {
        let asset = assets.get(handle).ok_or(BelugaError::MissingAsset)?.clone();
        let revision = assets.slot_revision(handle);
        let mut sim = Self::new(asset);
        sim.source = Some((handle, Some(revision)));
        Ok(sim)
    }

    /// Follows a [`Handle<BelugaAsset>`] slot in [`Assets<BelugaAsset>`] for automatic hot-reload.
    ///
    /// While the handle is pending or removed, the simulation continues playing its last loaded rig.
    /// Hot-reloads are polled in [`CoreStage::TaskUpdate`] on live frames only and never mutate
    /// state mid-rollback replay.
    pub fn with_source_handle(mut self, handle: Handle<BelugaAsset>) -> Self {
        self.source = Some((handle, None));
        self
    }

    /// Returns the tracked [`Handle<BelugaAsset>`], if this simulation follows an asset slot.
    pub fn source_handle(&self) -> Option<Handle<BelugaAsset>> {
        self.source.map(|(handle, _)| handle)
    }

    /// Returns the presentation-side asset revision, incremented whenever the bound [`BelugaAsset`]
    /// (rig data or page textures) is hot-reloaded. Excluded from Tier 1 rollback checkpoints.
    pub fn asset_revision(&self) -> u64 {
        self.asset_revision
    }

    fn apply_hot_reload(&mut self, updated: BelugaAsset) {
        let rig_changed = !self.asset.same_rig_data(&updated);
        self.asset = updated;
        self.asset_revision = self.asset_revision.wrapping_add(1);
        if rig_changed {
            self.rig = RigInstance::new(Arc::clone(self.asset.data()));
            self.anim = AnimationState::with_capacity(8, 32);
            self.anim.prewarm_inertializers(self.rig.data.bones.len());
            self.anim.set_mix_table(self.rig.data.mix_table.clone());
            self.state_machines = self
                .rig
                .data
                .state_machines
                .iter()
                .map(StateMachineInstance::new)
                .collect();
            self.expressions = ExpressionMixer::new(&self.rig.data);
            self.base_params = self.rig.params.clone();
            self.bounds = RigBounds::new();
            self.bounds.update(&self.rig);
            self.commands.clear();
            self.events.clear();
            self.lifecycle.clear();
            self.pose_revision = self.pose_revision.wrapping_add(1);
        }
    }

    pub fn asset(&self) -> &BelugaAsset {
        &self.asset
    }

    pub fn rig(&self) -> &RigInstance {
        &self.rig
    }

    pub fn rig_mut(&mut self) -> &mut RigInstance {
        self.pose_revision = self.pose_revision.wrapping_add(1);
        &mut self.rig
    }

    pub fn anim(&self) -> &AnimationState {
        &self.anim
    }

    pub fn anim_mut(&mut self) -> &mut AnimationState {
        self.pose_revision = self.pose_revision.wrapping_add(1);
        &mut self.anim
    }

    pub fn bounds(&self) -> &RigBounds {
        &self.bounds
    }

    pub fn pose_revision(&self) -> u64 {
        self.pose_revision
    }

    pub fn base_params(&self) -> &[f32] {
        &self.base_params
    }

    /// Returns the deterministic Tier 1 state machine instances owned by this simulation.
    pub fn state_machines(&self) -> &[StateMachineInstance] {
        &self.state_machines
    }

    /// Returns the deterministic Tier 1 expression mixer owned by this simulation.
    pub fn expressions(&self) -> &ExpressionMixer {
        &self.expressions
    }

    /// Extracts a bone socket pose in rig-local space.
    pub fn socket_pose(&self, bone: u16) -> Option<BelugaSocket2d> {
        BelugaSocket2d::from_bone(&self.rig, bone)
    }

    /// Extracts an active `Point` attachment socket pose in rig-local space.
    pub fn point_socket_pose(&self, slot: u16) -> Option<BelugaSocket2d> {
        BelugaSocket2d::from_point_attachment(&self.rig, slot)
    }

    /// Extracts the rig-local mount socket pose for authored sub-rig anchor `anchor_idx`.
    pub fn sub_rig_mount_pose(&self, anchor_idx: u16) -> Option<BelugaSocket2d> {
        let anchor = self.rig.data.sub_rig_anchors.get(usize::from(anchor_idx))?;
        BelugaSocket2d::from_bone(&self.rig, anchor.bone)
    }

    /// Queues a deterministic command to be applied on the next fixed simulation step.
    pub fn queue(&mut self, command: BelugaCommand) {
        self.commands.push_back(command);
    }

    pub fn set_clip(
        &mut self,
        track: u16,
        clip: u16,
        looping: bool,
        mix_duration: f32,
        blend: MixBlend,
    ) {
        self.queue(BelugaCommand::SetClip {
            track,
            clip,
            looping,
            mix_duration,
            blend,
        });
    }

    pub fn add_clip(
        &mut self,
        track: u16,
        clip: u16,
        looping: bool,
        delay: f32,
        mix_duration: f32,
        blend: MixBlend,
    ) {
        self.queue(BelugaCommand::AddClip {
            track,
            clip,
            looping,
            delay,
            mix_duration,
            blend,
        });
    }

    pub fn set_empty(&mut self, track: u16, mix_duration: f32) {
        self.queue(BelugaCommand::SetEmpty {
            track,
            mix_duration,
        });
    }

    pub fn set_param(&mut self, param: u16, value: f32) {
        self.queue(BelugaCommand::SetParam { param, value });
    }

    pub fn set_skin(&mut self, skin: Option<u16>) {
        self.queue(BelugaCommand::SetSkin { skin });
    }

    pub fn combine_skins(&mut self, skins: impl Into<Vec<u16>>) {
        self.queue(BelugaCommand::CombineSkins {
            skins: skins.into(),
        });
    }

    pub fn set_clip_inertial(&mut self, track: u16, clip: u16, looped: bool, blend_duration: f32) {
        self.queue(BelugaCommand::SetClipInertial {
            track,
            clip,
            looped,
            blend_duration,
        });
    }

    pub fn fire_trigger(&mut self, machine: u16, trigger: u16) {
        self.queue(BelugaCommand::FireTrigger { machine, trigger });
    }

    pub fn set_expression(&mut self, index: u16) {
        self.queue(BelugaCommand::SetExpression(index));
    }

    pub fn add_expression(&mut self, index: u16) {
        self.queue(BelugaCommand::AddExpression(index));
    }

    pub fn clear_expression(&mut self, index: u16) {
        self.queue(BelugaCommand::ClearExpression(index));
    }

    pub fn clear_expressions(&mut self) {
        self.queue(BelugaCommand::ClearExpressions);
    }

    /// Captures authoritative Tier 1 state into a fresh [`BelugaSimSnapshot`].
    pub fn capture_tier1(&self) -> BelugaSimSnapshot {
        let mut rig = RigSnapshot::default();
        let mut anim = AnimSnapshot::default();
        self.rig.capture_snapshot(&mut rig);
        self.anim.capture_snapshot(&mut anim);
        let state_machines = self
            .state_machines
            .iter()
            .map(|sm| {
                let mut snap = StateMachineSnapshot::default();
                sm.capture_snapshot(&mut snap);
                snap
            })
            .collect();
        let mut expressions = ExpressionSnapshot::default();
        self.expressions.capture_snapshot(&mut expressions);
        BelugaSimSnapshot {
            rig_data: Arc::clone(&self.rig.data),
            rig,
            anim,
            state_machines,
            expressions,
            base_params: self.base_params.clone(),
            commands: self.commands.clone(),
            pose_revision: self.pose_revision,
        }
    }

    /// Captures authoritative Tier 1 state into an existing [`BelugaSimSnapshot`], reusing buffer
    /// capacities when possible.
    pub fn capture_tier1_into(&self, dst: &mut BelugaSimSnapshot) {
        dst.rig_data = Arc::clone(&self.rig.data);
        self.rig.capture_snapshot(&mut dst.rig);
        self.anim.capture_snapshot(&mut dst.anim);
        if dst.state_machines.len() != self.state_machines.len() {
            dst.state_machines
                .resize_with(self.state_machines.len(), StateMachineSnapshot::default);
        }
        for (sm, dst_sm) in self.state_machines.iter().zip(&mut dst.state_machines) {
            sm.capture_snapshot(dst_sm);
        }
        self.expressions.capture_snapshot(&mut dst.expressions);
        dst.base_params.clear();
        dst.base_params.extend_from_slice(&self.base_params);
        dst.commands.clear();
        dst.commands.extend(self.commands.iter().cloned());
        dst.pose_revision = self.pose_revision;
    }

    /// Restores authoritative Tier 1 state from `snap` after validating [`RigData`] identity.
    ///
    /// Returns `false` without mutating any state if `snap` belongs to a different rig or fails
    /// structural validation.
    pub fn restore_tier1(&mut self, snap: &BelugaSimSnapshot) -> bool {
        let expr_len = self.rig.data.expressions.len();
        if !Arc::ptr_eq(&self.rig.data, &snap.rig_data)
            || snap.base_params.len() != self.base_params.len()
            || snap.state_machines.len() != self.state_machines.len()
            || snap.expressions.weights.len() != expr_len
            || snap.expressions.targets.len() != expr_len
            || snap
                .expressions
                .weights
                .iter()
                .any(|&w| !w.is_finite() || !(0.0..=1.0).contains(&w))
            || self
                .state_machines
                .iter()
                .zip(&snap.state_machines)
                .zip(&self.rig.data.state_machines)
                .any(|((sm, src), sm_data)| {
                    let valid_state = if sm_data.states.is_empty() {
                        src.current_state == 0
                    } else {
                        usize::from(src.current_state) < sm_data.states.len()
                    };
                    sm.triggers.len() != src.triggers.len()
                        || !valid_state
                        || !src.state_time.is_finite()
                        || src.state_time < 0.0
                })
        {
            return false;
        }
        if !self.rig.restore_snapshot(&snap.rig) {
            return false;
        }
        self.anim.restore_snapshot(&snap.anim);
        for (sm, src) in self.state_machines.iter_mut().zip(&snap.state_machines) {
            let ok = sm.restore_snapshot(src);
            debug_assert!(ok);
        }
        let expr_ok = self.expressions.restore_snapshot(&snap.expressions);
        debug_assert!(expr_ok);
        self.base_params.clear();
        self.base_params.extend_from_slice(&snap.base_params);
        self.commands.clear();
        self.commands.extend(snap.commands.iter().cloned());
        self.events.clear();
        self.lifecycle.clear();
        self.pose_revision = snap.pose_revision;
        self.bounds.update(&self.rig);
        true
    }

    /// Steps authoritative commands, base-pose reset, animation, constraints, and spatial bounds
    /// by `dt` seconds. Invalid queued commands are reported via `on_error` without aborting the
    /// simulation tick.
    pub fn step(
        &mut self,
        dt: f32,
        mut on_event: impl FnMut(EventRecord),
        mut on_lifecycle: impl FnMut(TrackLifecycleEvent),
        mut on_error: impl FnMut(BelugaError),
    ) -> Result<(), BelugaError> {
        if !dt.is_finite() || dt < 0.0 {
            return Err(BelugaError::InvalidDelta(dt));
        }

        while let Some(cmd) = self.commands.pop_front() {
            if let Err(err) = cmd.apply(self) {
                on_error(err);
            }
        }

        // Reset mutable channels to skin-applied setup pose + base_params so MixBlend::Add does
        // not accumulate across ticks and SetEmpty / track switches cleanly return to setup pose.
        self.rig.reset_to_rest();
        for (dst, &val) in self.rig.params.iter_mut().zip(&self.base_params) {
            *dst = val;
        }

        // Ensure any uninitialized state machine enters its initial state before advancing tracks.
        for (sm, sm_data) in self
            .state_machines
            .iter_mut()
            .zip(&self.asset.data().state_machines)
        {
            if !sm.initialized {
                sm.step(
                    sm_data,
                    &self.asset.data().clips,
                    &self.rig.params,
                    0.0,
                    &mut self.anim,
                );
            }
        }

        self.events.clear();
        self.lifecycle.clear();
        self.anim.update_with_lifecycle(
            self.asset.data(),
            dt,
            &mut self.events,
            &mut self.lifecycle,
        );

        // Advance deterministic Tier 1 state machines after track update so outgoing clip-end
        // events and Complete lifecycle signals fire through [t, t + dt], while ExitTime, Trigger,
        // and Param transitions still take effect in anim.apply(&mut self.rig) on this same tick.
        for (sm, sm_data) in self
            .state_machines
            .iter_mut()
            .zip(&self.asset.data().state_machines)
        {
            sm.step(
                sm_data,
                &self.asset.data().clips,
                &self.rig.params,
                dt,
                &mut self.anim,
            );
        }

        self.anim.apply(&mut self.rig);
        self.expressions.step(dt);
        self.expressions.apply(&mut self.rig);
        self.rig.update_world_transforms();
        self.bounds.update(&self.rig);
        self.pose_revision = self.pose_revision.wrapping_add(1);

        for record in self.events.drain(..) {
            on_event(record);
        }
        for event in self.lifecycle.drain(..) {
            on_lifecycle(event);
        }
        Ok(())
    }
}

impl FixedCheckpoint for BelugaSim {
    const KEY: &'static str = "nara.beluga.sim.v1";

    fn encode(&self, _world: &World, _owner: Entity, out: &mut FixedBytes<'_>) {
        out.u64(self.pose_revision);

        out.len_prefix(self.base_params.len());
        out.floats(self.base_params.iter().copied());

        out.len_prefix(self.rig.local_bones.len());
        for b in &self.rig.local_bones {
            out.f32(b.x);
            out.f32(b.y);
            out.f32(b.rotation_rad);
            out.f32(b.scale_x);
            out.f32(b.scale_y);
            out.f32(b.shear_x_rad);
            out.f32(b.shear_y_rad);
        }

        out.len_prefix(self.rig.slots.len());
        for s in &self.rig.slots {
            out.option(s.attachment, |o, a| o.u64(u64::from(a)));
            out.floats(s.color);
            out.floats(s.dark_color);
            out.tag(blend_mode_tag(s.blend));
        }

        out.len_prefix(self.rig.draw_order.len());
        for &slot in &self.rig.draw_order {
            out.u64(u64::from(slot));
        }

        out.len_prefix(self.rig.params.len());
        out.floats(self.rig.params.iter().copied());

        out.len_prefix(self.rig.warp_states.len());
        for cage in &self.rig.warp_states {
            out.len_prefix(cage.points.len());
            for &[x, y] in &cage.points {
                out.f32(x);
                out.f32(y);
            }
        }

        out.len_prefix(self.rig.active_skin_attachments.len());
        for att in &self.rig.active_skin_attachments {
            out.option(*att, |o, a| o.u64(u64::from(a)));
        }

        out.len_prefix(self.rig.active_bones.len());
        for &active in &self.rig.active_bones {
            out.flag(active);
        }

        out.len_prefix(self.rig.active_constraints.len());
        for &active in &self.rig.active_constraints {
            out.flag(active);
        }

        out.len_prefix(self.commands.len());
        for cmd in &self.commands {
            cmd.encode(out);
        }

        out.len_prefix(self.state_machines.len());
        for sm in &self.state_machines {
            out.u64(u64::from(sm.current_state));
            out.f32(sm.state_time);
            out.flag(sm.initialized);
            out.len_prefix(sm.triggers.len());
            for &trigger in &sm.triggers {
                out.flag(trigger);
            }
        }

        let mut expr_snap = ExpressionSnapshot::default();
        self.expressions.capture_snapshot(&mut expr_snap);
        out.len_prefix(expr_snap.weights.len());
        out.floats(expr_snap.weights.iter().copied());
        out.len_prefix(expr_snap.targets.len());
        for &target in &expr_snap.targets {
            out.flag(target);
        }

        out.text(&format!("{:?}", self.anim));
    }

    fn same_fixed_state(&self, saved: &Self) -> bool {
        Arc::ptr_eq(&self.rig.data, &saved.rig.data)
            && self.pose_revision == saved.pose_revision
            && self.anim == saved.anim
            && same_f32_slice(&self.base_params, &saved.base_params)
            && same_f32_slice(&self.rig.params, &saved.rig.params)
            && self.rig.draw_order == saved.rig.draw_order
            && self.rig.active_skin_attachments == saved.rig.active_skin_attachments
            && self.rig.active_bones == saved.rig.active_bones
            && self.rig.active_constraints == saved.rig.active_constraints
            && self.rig.local_bones.len() == saved.rig.local_bones.len()
            && self
                .rig
                .local_bones
                .iter()
                .zip(&saved.rig.local_bones)
                .all(|(a, b)| {
                    same_f32(a.x, b.x)
                        && same_f32(a.y, b.y)
                        && same_f32(a.rotation_rad, b.rotation_rad)
                        && same_f32(a.scale_x, b.scale_x)
                        && same_f32(a.scale_y, b.scale_y)
                        && same_f32(a.shear_x_rad, b.shear_x_rad)
                        && same_f32(a.shear_y_rad, b.shear_y_rad)
                })
            && self.rig.slots.len() == saved.rig.slots.len()
            && self.rig.slots.iter().zip(&saved.rig.slots).all(|(a, b)| {
                a.attachment == b.attachment
                    && a.blend == b.blend
                    && same_f32_slice(&a.color, &b.color)
                    && same_f32_slice(&a.dark_color, &b.dark_color)
            })
            && self.rig.warp_states.len() == saved.rig.warp_states.len()
            && self
                .rig
                .warp_states
                .iter()
                .zip(&saved.rig.warp_states)
                .all(|(a, b)| {
                    a.points.len() == b.points.len()
                        && a.points
                            .iter()
                            .zip(&b.points)
                            .all(|(p0, p1)| same_f32(p0[0], p1[0]) && same_f32(p0[1], p1[1]))
                })
            && self.commands.len() == saved.commands.len()
            && self
                .commands
                .iter()
                .zip(&saved.commands)
                .all(|(a, b)| a.same_fixed_state(b))
            && self.state_machines.len() == saved.state_machines.len()
            && self
                .state_machines
                .iter()
                .zip(&saved.state_machines)
                .all(|(a, b)| {
                    a.current_state == b.current_state
                        && same_f32(a.state_time, b.state_time)
                        && a.initialized == b.initialized
                        && a.triggers == b.triggers
                })
            && {
                let mut a_expr = ExpressionSnapshot::default();
                let mut b_expr = ExpressionSnapshot::default();
                self.expressions.capture_snapshot(&mut a_expr);
                saved.expressions.capture_snapshot(&mut b_expr);
                same_f32_slice(&a_expr.weights, &b_expr.weights) && a_expr.targets == b_expr.targets
            }
    }

    fn restore(&mut self, saved: &Self) {
        let snap = saved.capture_tier1();
        if self.restore_tier1(&snap) {
            // Exact timeline restore must match `saved.anim` (including `next_generation`)
            // so `same_fixed_state` and canonical `FixedBytes` digests match on replay.
            self.anim.clone_from(&saved.anim);
            if self.source.map(|(h, _)| h) != saved.source.map(|(h, _)| h) {
                self.source = saved.source;
            }
        } else {
            let live_asset_revision = self.asset_revision;
            self.clone_from(saved);
            self.asset_revision = live_asset_revision.wrapping_add(1);
            self.bounds.update(&self.rig);
        }
    }
}

#[derive(Debug, Clone)]
struct MeshPublication {
    previous: DynamicMesh2d,
    published: Arc<DynamicGeometry2d>,
}

impl MeshPublication {
    fn owns(&self, mesh: &DynamicMesh2d) -> bool {
        std::ptr::eq(self.published.as_ref(), &**mesh)
    }
}

fn restore_mesh(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(publication) = world
        .get_mut::<BelugaPresentation>(context.entity)
        .and_then(|mut pres| pres.publication.take())
        && let Some(mut mesh) = world.get_mut::<DynamicMesh2d>(context.entity)
        && publication.owns(&mesh)
    {
        *mesh = publication.previous;
    }
}

fn restore_mask_mesh(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(publication) = world
        .get_mut::<BelugaMaskSource>(context.entity)
        .and_then(|mut source| source.publication.take())
        && let Some(mut mesh) = world.get_mut::<DynamicMesh2d>(context.entity)
        && publication.owns(&mesh)
    {
        *mesh = publication.previous;
    }
}

/// Tier 2 presentation entity component that automatically publishes the deformed `source_slots`
/// of an owner rig's Tier C [`beluga_core::ClipMaskData`] into its own [`DynamicMesh2d`] every
/// frame.
///
/// Spawn this on a dedicated entity with a mask [`nara_render_data::RenderLayers`] targeted by an
/// offscreen mask [`nara_render_data::Camera`], then bind the rendered
/// [`nara_asset::RenderImage2d`] back onto the owner's [`BelugaAsset`] via
/// [`BelugaAsset::bind_dynamic_mask_rt`] or [`BelugaAsset::with_mask_texture_bounds`].
#[derive(Component, Debug, Clone)]
#[require(DynamicMesh2d)]
#[component(on_discard = restore_mask_mesh)]
pub struct BelugaMaskSource {
    pub owner: Entity,
    pub mask_id: u16,
    last_bounds: Option<[f32; 4]>,
    published_owner: Option<Entity>,
    published_mask_id: Option<u16>,
    published_seq: u64,
    publication: Option<MeshPublication>,
}

impl BelugaMaskSource {
    /// Creates a dynamic mask-source publisher targeting `mask_id` on `owner`.
    pub fn new(owner: Entity, mask_id: u16) -> Self {
        Self {
            owner,
            mask_id,
            last_bounds: None,
            published_owner: None,
            published_mask_id: None,
            published_seq: 0,
            publication: None,
        }
    }

    /// Returns the owner rig entity whose presentation pose drives this mask source.
    pub fn owner(&self) -> Entity {
        self.owner
    }

    /// Returns the Tier C clip mask ID published by this entity.
    pub fn mask_id(&self) -> u16 {
        self.mask_id
    }

    /// Returns the tight rig-local AABB `[min_x, min_y, max_x, max_y]` of the last published mask
    /// geometry, or `None` when empty or not yet published.
    pub fn last_bounds(&self) -> Option<[f32; 4]> {
        self.last_bounds
    }
}

/// Tier 2 visual presentation component owning secondary springs and a presentation [`RigInstance`].
///
/// Automatically requires [`DynamicMesh2d`] on the same entity. Removing or replacing this component
/// restores the previous mesh snapshot unless the host has since written its own geometry.
/// Visual springs never feed back into Tier 1 [`BelugaSim`] state.
#[derive(Component, Debug, Clone)]
#[require(DynamicMesh2d)]
#[component(on_discard = restore_mesh)]
pub struct BelugaPresentation {
    springs: SpringRigState,
    pres_rig: RigInstance,
    published_revision: u64,
    published_asset_revision: u64,
    publish_seq: u64,
    last_publish_ok: bool,
    publication: Option<MeshPublication>,
    pub wind: [f32; 2],
    pub gravity: [f32; 2],
}

impl BelugaPresentation {
    /// Creates presentation state for a Beluga asset with zero initial wind and gravity.
    pub fn new(asset: &BelugaAsset) -> Self {
        let pres_rig = RigInstance::new(asset.data().clone());
        let springs = SpringRigState::new(&pres_rig);
        Self {
            springs,
            pres_rig,
            published_revision: 0,
            published_asset_revision: 0,
            publish_seq: 0,
            last_publish_ok: false,
            publication: None,
            wind: [0.0, 0.0],
            gravity: [0.0, 0.0],
        }
    }

    /// Creates presentation state matching an existing [`BelugaSim`] component.
    pub fn from_sim(sim: &BelugaSim) -> Self {
        Self::new(sim.asset())
    }

    pub fn with_wind(mut self, wind: [f32; 2]) -> Self {
        self.wind = wind;
        self
    }

    pub fn with_gravity(mut self, gravity: [f32; 2]) -> Self {
        self.gravity = gravity;
        self
    }

    pub fn springs(&self) -> &SpringRigState {
        &self.springs
    }

    pub fn springs_mut(&mut self) -> &mut SpringRigState {
        &mut self.springs
    }

    /// Returns the presentation-only [`RigInstance`] (including deflected Tier 2 spring bones).
    pub fn pres_rig(&self) -> &RigInstance {
        &self.pres_rig
    }

    /// Returns the last [`BelugaSim::pose_revision`] published into [`DynamicMesh2d`].
    pub fn published_revision(&self) -> u64 {
        self.published_revision
    }

    /// Extracts a bone socket pose from the visual presentation rig (including Tier 2 springs).
    pub fn socket_pose(&self, bone: u16) -> Option<BelugaSocket2d> {
        BelugaSocket2d::from_bone(&self.pres_rig, bone)
    }

    /// Extracts an active `Point` attachment socket pose from the visual presentation rig.
    pub fn point_socket_pose(&self, slot: u16) -> Option<BelugaSocket2d> {
        BelugaSocket2d::from_point_attachment(&self.pres_rig, slot)
    }

    /// Extracts the visual presentation mount socket pose for authored sub-rig anchor `anchor_idx`.
    pub fn sub_rig_mount_pose(&self, anchor_idx: u16) -> Option<BelugaSocket2d> {
        let anchor = self
            .pres_rig
            .data
            .sub_rig_anchors
            .get(usize::from(anchor_idx))?;
        BelugaSocket2d::from_bone(&self.pres_rig, anchor.bone)
    }

    /// Resets secondary springs so the next presentation step snaps cleanly to the Tier 1 pose.
    pub fn reset_springs(&mut self) {
        self.springs.reset();
    }

    /// Absorbs a rollback root shift without injecting artificial spring velocity spikes.
    pub fn compensate_rollback_shift(&mut self, delta: [f32; 2]) {
        self.springs.compensate_rollback_shift(delta);
    }
}

/// Deterministic Tier 1 simulation plugin (`RollbackCompatibility::Checkpointable`).
#[derive(Default, Clone, Copy, Debug)]
pub struct BelugaSimPlugin;

impl Plugin for BelugaSimPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECL: PluginDeclaration =
            PluginDeclaration::new(BELUGA_SIM_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
        &DECL
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Assets<BelugaAsset>>()?
            .add_rollback_message::<BelugaEvent>()?
            .add_rollback_message::<BelugaLifecycle>()?
            .add_rollback_message::<BelugaFailure>()?
            .register_fixed_checkpoint_for_plugin::<BelugaSim>(BELUGA_SIM_PLUGIN_ID)
            .map_err(|error| PluginError::SetupFailed {
                plugin: BELUGA_SIM_PLUGIN_ID,
                message: error.to_string(),
            })?
            .add_systems(
                CoreStage::TaskUpdate,
                sync_beluga_sources.after(AssetLoadSet::Publish),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                advance_beluga_sim.in_set(BelugaSimSet),
            )?;
        Ok(())
    }
}

/// Tier 2 visual presentation plugin (`RollbackCompatibility::PresentationOnly`).
#[derive(Default, Clone, Copy, Debug)]
pub struct BelugaPresentationPlugin;

impl Plugin for BelugaPresentationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECL: PluginDeclaration =
            PluginDeclaration::new(BELUGA_PRESENTATION_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[BELUGA_SIM_PLUGIN_ID])
                .with_rollback_compatibility(RollbackCompatibility::PresentationOnly);
        &DECL
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_systems(
            CoreStage::PostUpdate,
            (
                sync_beluga_presentation,
                sync_beluga_mask_sources.after(sync_beluga_presentation),
            )
                .in_set(BelugaPresentationSet),
        )?;
        Ok(())
    }
}

/// Plugin group installing both [`BelugaSimPlugin`] and [`BelugaPresentationPlugin`].
#[derive(Default, Clone, Copy, Debug)]
pub struct BelugaPlugins;

impl PluginGroup for BelugaPlugins {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::new()
            .add(BelugaSimPlugin)
            .add(BelugaPresentationPlugin)
    }
}

fn sync_beluga_sources(assets: Res<Assets<BelugaAsset>>, mut sims: Query<&mut BelugaSim>) {
    for mut sim in &mut sims {
        let Some((handle, previous)) = sim.source else {
            continue;
        };
        let revision = assets.slot_revision(handle);
        if previous == Some(revision) {
            continue;
        }
        let Some(updated) = assets.get(handle).cloned() else {
            continue;
        };
        sim.apply_hot_reload(updated);
        sim.source = Some((handle, Some(revision)));
    }
}

fn advance_beluga_sim(
    fixed: Res<FixedTime>,
    mut sims: Query<(Entity, &mut BelugaSim)>,
    mut events: MessageWriter<BelugaEvent>,
    mut lifecycle: MessageWriter<BelugaLifecycle>,
    mut failures: MessageWriter<BelugaFailure>,
) {
    let dt = fixed.delta_seconds();
    for (entity, mut sim) in &mut sims {
        let result = sim.step(
            dt,
            |record| {
                events.write(BelugaEvent { entity, record });
            },
            |event| {
                lifecycle.write(BelugaLifecycle { entity, event });
            },
            |error| {
                failures.write(BelugaFailure { entity, error });
            },
        );
        if let Err(error) = result {
            failures.write(BelugaFailure { entity, error });
        }
    }
}

fn sync_beluga_presentation(
    real: Res<RealTime>,
    mut rigs: Query<(
        Entity,
        &BelugaSim,
        &mut BelugaPresentation,
        Option<&mut DynamicMesh2d>,
    )>,
    mut scratch: Local<BelugaRenderScratch>,
    mut failures: MessageWriter<BelugaFailure>,
) {
    let dt = real.delta_seconds();
    for (entity, sim, mut pres, mesh) in &mut rigs {
        let pres = pres.as_mut();
        let asset_swapped = !Arc::ptr_eq(&sim.rig.data, &pres.pres_rig.data);
        if asset_swapped {
            pres.pres_rig = RigInstance::new(Arc::clone(&sim.rig.data));
            pres.springs = SpringRigState::new(&pres.pres_rig);
            pres.published_revision = 0;
            pres.published_asset_revision = 0;
            pres.last_publish_ok = false;
        }

        let has_springs = !sim.rig.data.spring_chains.is_empty();
        let mesh_replaced = pres
            .publication
            .as_ref()
            .is_some_and(|p| mesh.as_deref().is_some_and(|m| !p.owns(m)));
        let needs_sync = asset_swapped
            || has_springs
            || pres.published_revision != sim.pose_revision
            || pres.published_asset_revision != sim.asset_revision
            || mesh_replaced;
        if !needs_sync {
            continue;
        }

        let wind = pres.wind;
        let gravity = pres.gravity;
        pres.springs
            .step_presentation(&sim.rig, &mut pres.pres_rig, dt, wind, gravity, &[]);

        let Some(mut mesh) = mesh else {
            pres.publication = None;
            pres.last_publish_ok = false;
            failures.write(BelugaFailure {
                entity,
                error: BelugaError::MissingMesh,
            });
            continue;
        };

        if pres.publication.as_ref().is_some_and(|p| !p.owns(&mesh)) {
            pres.publication = None;
        }
        let previous = pres.publication.is_none().then(|| mesh.clone());

        match scratch.sync(&pres.pres_rig, sim.asset(), &mut mesh) {
            Ok(()) => {
                pres.published_revision = sim.pose_revision;
                pres.published_asset_revision = sim.asset_revision;
                pres.publish_seq = pres.publish_seq.wrapping_add(1).max(1);
                pres.last_publish_ok = true;
                let published = mesh.snapshot();
                if let Some(previous) = previous {
                    pres.publication = Some(MeshPublication {
                        previous,
                        published,
                    });
                } else if let Some(publication) = &mut pres.publication {
                    publication.published = published;
                }
            }
            Err(error) => {
                pres.last_publish_ok = false;
                failures.write(BelugaFailure { entity, error });
            }
        }
    }
}

fn sync_beluga_mask_sources(
    owners: Query<(&BelugaSim, &BelugaPresentation)>,
    mut sources: Query<
        (Entity, &mut BelugaMaskSource, Option<&mut DynamicMesh2d>),
        Without<BelugaPresentation>,
    >,
    mut scratch: Local<BelugaRenderScratch>,
    mut failures: MessageWriter<BelugaFailure>,
) {
    for (entity, mut source, mesh) in &mut sources {
        let Some(mut mesh) = mesh else {
            if source.publication.is_some()
                || source.last_bounds.is_some()
                || source.published_seq != 0
            {
                let src = source.as_mut();
                src.publication = None;
                src.last_bounds = None;
                src.published_owner = None;
                src.published_mask_id = None;
                src.published_seq = 0;
            }
            failures.write(BelugaFailure {
                entity,
                error: BelugaError::MissingMesh,
            });
            continue;
        };

        let Ok((sim, pres)) = owners.get(source.owner) else {
            if source.published_owner.is_some() {
                let src = source.as_mut();
                if src.publication.as_ref().is_some_and(|p| p.owns(&mesh)) {
                    mesh.begin_write();
                    if mesh.finish_write().is_ok()
                        && let Some(publication) = &mut src.publication
                    {
                        publication.published = mesh.snapshot();
                    }
                } else {
                    src.publication = None;
                }
                src.last_bounds = None;
                src.published_owner = None;
                src.published_mask_id = None;
                src.published_seq = 0;
            }
            continue;
        };

        if !pres.last_publish_ok {
            continue;
        }

        let mesh_replaced = source.publication.as_ref().is_some_and(|p| !p.owns(&mesh));
        let needs_sync = source.published_owner != Some(source.owner)
            || source.published_mask_id != Some(source.mask_id)
            || source.published_seq != pres.publish_seq
            || mesh_replaced;
        if !needs_sync {
            continue;
        }

        let src = source.as_mut();
        if src.publication.as_ref().is_some_and(|p| !p.owns(&mesh)) {
            src.publication = None;
        }
        let previous = src.publication.is_none().then(|| mesh.clone());

        match scratch.sync_mask_source(&pres.pres_rig, src.mask_id, sim.asset(), &mut mesh) {
            Ok(bounds) => {
                src.last_bounds = bounds;
                src.published_owner = Some(src.owner);
                src.published_mask_id = Some(src.mask_id);
                src.published_seq = pres.publish_seq;
                let published = mesh.snapshot();
                if let Some(previous) = previous {
                    src.publication = Some(MeshPublication {
                        previous,
                        published,
                    });
                } else if let Some(publication) = &mut src.publication {
                    publication.published = published;
                }
            }
            Err(error) => {
                failures.write(BelugaFailure { entity, error });
            }
        }
    }
}

#[inline]
fn same_f32(a: f32, b: f32) -> bool {
    (a + 0.0).to_bits() == (b + 0.0).to_bits()
}

fn same_f32_slice(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| same_f32(x, y))
}

#[inline]
fn blend_mode_tag(mode: BlendMode) -> u8 {
    match mode {
        BlendMode::Normal => 0,
        BlendMode::Additive => 1,
        BlendMode::Multiply => 2,
        BlendMode::Screen => 3,
    }
}

#[inline]
fn mix_blend_tag(blend: MixBlend) -> u8 {
    match blend {
        MixBlend::First => 0,
        MixBlend::Replace => 1,
        MixBlend::Add => 2,
    }
}
