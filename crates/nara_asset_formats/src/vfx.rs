//! Bounded, little-endian NVFX v1. No runtime graph or GPU types.
#![forbid(unsafe_code)]
use crate::{AssetProductRef, NpakEntryKind};
use nara_core::{
    Vec2, Vec3, Vec4,
    wire::{BoundedByteWriter, ByteReader, WireError},
};
use std::collections::BTreeSet;

pub const MAX_VFX_EFFECT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CPU_VFX_EMITTER_CAPACITY: u32 = 4_096;
pub const VFX_EFFECT_ABI: u16 = 1;
const MAX_EMITTERS: usize = 256;
const MAX_PARAMETERS: usize = 256;
const MAX_BURSTS: usize = 4096;
const MAX_NAME: usize = 255;

#[derive(Debug, thiserror::Error)]
pub enum VfxEffect3dError {
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error("invalid NVFX {0}")]
    Invalid(&'static str),
    #[error("NVFX payload digest mismatch")]
    DigestMismatch,
}
use VfxEffect3dError::Invalid;

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "reflect", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum VfxParameterValue3d {
    #[cfg_attr(feature = "reflect", schema(discriminant = 0))]
    Float { value: f32 },
    #[cfg_attr(feature = "reflect", schema(discriminant = 1))]
    Vec2 { value: Vec2 },
    #[cfg_attr(feature = "reflect", schema(discriminant = 2))]
    Vec3 { value: Vec3 },
    #[cfg_attr(feature = "reflect", schema(discriminant = 3))]
    Vec4 { value: Vec4 },
    #[cfg_attr(feature = "reflect", schema(discriminant = 4))]
    Uint { value: u32 },
    #[cfg_attr(feature = "reflect", schema(discriminant = 5))]
    Bool { value: bool },
    #[cfg_attr(feature = "reflect", schema(discriminant = 6))]
    Int { value: i32 },
}
impl VfxParameterValue3d {
    pub fn is_finite(self) -> bool {
        match self {
            Self::Float { value } => value.is_finite(),
            Self::Vec2 { value } => value.is_finite(),
            Self::Vec3 { value } => value.is_finite(),
            Self::Vec4 { value } => value.is_finite(),
            _ => true,
        }
    }
    fn write(self, w: &mut BoundedByteWriter) -> Result<(), WireError> {
        if !self.is_finite() {
            return Err(WireError::NonFiniteFloat);
        }
        match self {
            Self::Float { value } => {
                w.put_u8(0)?;
                w.put_f32(value)
            }
            Self::Vec2 { value } => {
                w.put_u8(1)?;
                w.put_floats(value.to_array())
            }
            Self::Vec3 { value } => {
                w.put_u8(2)?;
                w.put_floats(value.to_array())
            }
            Self::Vec4 { value } => {
                w.put_u8(3)?;
                w.put_floats(value.to_array())
            }
            Self::Uint { value } => {
                w.put_u8(4)?;
                w.put_u32(value)
            }
            Self::Bool { value } => {
                w.put_u8(5)?;
                w.put_bool(value)
            }
            Self::Int { value } => {
                w.put_u8(6)?;
                w.put_i32(value)
            }
        }
    }
    fn read(r: &mut ByteReader<'_>) -> Result<Self, VfxEffect3dError> {
        Ok(match r.u8()? {
            0 => Self::Float {
                value: r.f32_finite()?,
            },
            1 => Self::Vec2 {
                value: Vec2::from_array(r.floats_finite()?),
            },
            2 => Self::Vec3 {
                value: Vec3::from_array(r.floats_finite()?),
            },
            3 => Self::Vec4 {
                value: Vec4::from_array(r.floats_finite()?),
            },
            4 => Self::Uint { value: r.u32()? },
            5 => Self::Bool { value: r.bool()? },
            6 => Self::Int { value: r.i32()? },
            _ => return Err(Invalid("parameter type")),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VfxParameterDecl3d {
    pub name: String,
    pub default: VfxParameterValue3d,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VfxEffectBudgets3d {
    pub max_particles: u32,
    pub events_per_tick: u32,
    pub max_event_depth: u32,
    pub max_sub_emitter_rules: u32,
    pub trail_samples: u32,
}
impl VfxEffectBudgets3d {
    pub const MAX: Self = Self {
        max_particles: 131_072,
        events_per_tick: 4_096,
        max_event_depth: 4,
        max_sub_emitter_rules: 16,
        trail_samples: 65_536,
    };
    pub fn validate(self) -> Result<(), VfxEffect3dError> {
        if self.max_particles == 0
            || self.max_particles > Self::MAX.max_particles
            || self.events_per_tick > Self::MAX.events_per_tick
            || self.max_event_depth > Self::MAX.max_event_depth
            || self.max_sub_emitter_rules > Self::MAX.max_sub_emitter_rules
            || self.trail_samples > Self::MAX.trail_samples
        {
            return Err(Invalid("budgets"));
        }
        Ok(())
    }
}
impl Default for VfxEffectBudgets3d {
    fn default() -> Self {
        Self::MAX
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum VfxSimulationPolicy3d {
    #[default]
    GpuVisual = 0,
    CpuFixedDeterministic = 1,
}
impl VfxSimulationPolicy3d {
    fn read(r: &mut ByteReader<'_>) -> Result<Self, VfxEffect3dError> {
        Ok(match r.u8()? {
            0 => Self::GpuVisual,
            1 => Self::CpuFixedDeterministic,
            _ => return Err(Invalid("SimulationPolicy tag")),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum VfxRendererKind3d {
    #[default]
    Billboard = 0,
    Atlas = 1,
    Mesh = 2,
    Ribbon = 3,
}
impl VfxRendererKind3d {
    fn read(r: &mut ByteReader<'_>) -> Result<Self, VfxEffect3dError> {
        Ok(match r.u8()? {
            0 => Self::Billboard,
            1 => Self::Atlas,
            2 => Self::Mesh,
            3 => Self::Ribbon,
            _ => return Err(Invalid("RendererKind tag")),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum VfxBlend3d {
    #[default]
    Alpha = 0,
    Additive = 1,
}
impl VfxBlend3d {
    fn read(r: &mut ByteReader<'_>) -> Result<Self, VfxEffect3dError> {
        Ok(match r.u8()? {
            0 => Self::Alpha,
            1 => Self::Additive,
            _ => return Err(Invalid("Blend tag")),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum VfxSubEmitterTrigger3d {
    #[default]
    OnCollision = 0,
    OnDeath = 1,
}
impl VfxSubEmitterTrigger3d {
    fn read(r: &mut ByteReader<'_>) -> Result<Self, VfxEffect3dError> {
        Ok(match r.u8()? {
            0 => Self::OnCollision,
            1 => Self::OnDeath,
            _ => return Err(Invalid("SubEmitterTrigger tag")),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum VfxShape3d {
    #[default]
    Point = 0,
    Sphere = 1,
    Box = 2,
    Ring = 3,
    Cone = 4,
}
impl VfxShape3d {
    fn read(r: &mut ByteReader<'_>) -> Result<Self, VfxEffect3dError> {
        Ok(match r.u8()? {
            0 => Self::Point,
            1 => Self::Sphere,
            2 => Self::Box,
            3 => Self::Ring,
            4 => Self::Cone,
            _ => return Err(Invalid("Shape tag")),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VfxBurst3d {
    pub time: f32,
    pub count: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VfxCollision3d {
    pub depth: bool,
    pub terrain: bool,
    pub analytical: bool,
    pub radius: f32,
    pub restitution: f32,
    pub friction: f32,
}
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VfxTrail3d {
    pub max_trails: u32,
    pub samples_per_trail: u32,
    pub lifetime: f32,
    pub width: f32,
}
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VfxSubEmitterRule3d {
    pub trigger: VfxSubEmitterTrigger3d,
    pub emitter: u32,
    pub spawn_count: u32,
    pub cooldown: f32,
}
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct VfxEmitterDef3d {
    pub name: String,
    pub capacity: u32,
    pub spawn_rate: f32,
    pub bursts: Vec<VfxBurst3d>,
    pub shape: VfxShape3d,
    pub shape_extents: [f32; 3],
    pub lifetime: [f32; 2],
    pub speed: [f32; 2],
    pub gravity: [f32; 3],
    pub drag: f32,
    pub wind: [f32; 3],
    pub collision: VfxCollision3d,
    pub trail: Option<VfxTrail3d>,
    pub sub_emitters: Vec<VfxSubEmitterRule3d>,
    pub renderer: VfxRendererKind3d,
    pub atlas_grid: [u32; 2],
    pub blend: VfxBlend3d,
    pub lit: bool,
    pub soft_depth: f32,
    pub texture: Option<AssetProductRef>,
    pub mesh: Option<AssetProductRef>,
    pub shader: Option<AssetProductRef>,
}
impl Default for VfxEmitterDef3d {
    fn default() -> Self {
        Self {
            name: "Emitter".into(),
            capacity: 256,
            spawn_rate: 12.,
            bursts: vec![],
            shape: VfxShape3d::Point,
            shape_extents: [1.; 3],
            lifetime: [1.; 2],
            speed: [1.; 2],
            gravity: [0.; 3],
            drag: 0.,
            wind: [0.; 3],
            collision: VfxCollision3d::default(),
            trail: None,
            sub_emitters: vec![],
            renderer: VfxRendererKind3d::Billboard,
            atlas_grid: [1, 1],
            blend: VfxBlend3d::Alpha,
            lit: false,
            soft_depth: 0.,
            texture: None,
            mesh: None,
            shader: None,
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct VfxEffect3dDescriptor {
    pub policy: VfxSimulationPolicy3d,
    pub budgets: VfxEffectBudgets3d,
    pub parameters: Vec<VfxParameterDecl3d>,
    pub emitters: Vec<VfxEmitterDef3d>,
    pub semantic_digest: [u8; 32],
    pub interface_digest: [u8; 32],
}

impl VfxEffect3dDescriptor {
    pub fn validate(&self) -> Result<(), VfxEffect3dError> {
        let b = self.budgets;
        b.validate()?;
        if self.emitters.is_empty()
            || self.emitters.len() > MAX_EMITTERS
            || self.parameters.len() > MAX_PARAMETERS
        {
            return Err(Invalid("table count"));
        }
        let valid_name = |s: &str| !s.trim().is_empty() && s.len() <= MAX_NAME;
        let mut names = BTreeSet::new();
        for p in &self.parameters {
            if !valid_name(&p.name) || !names.insert(&p.name) || !p.default.is_finite() {
                return Err(Invalid("parameter"));
            }
        }
        names.clear();
        let mut particles = b.max_particles;
        let mut rules = b.max_sub_emitter_rules;
        let mut samples = b.trail_samples;
        let positive = |x: f32| x.is_finite() && x >= 0.;
        for e in &self.emitters {
            if !valid_name(&e.name)
                || !names.insert(&e.name)
                || e.capacity == 0
                || e.bursts.len() > MAX_BURSTS
                || e.sub_emitters.len() > rules as usize
            {
                return Err(Invalid("emitter"));
            }
            match e.renderer {
                VfxRendererKind3d::Mesh if e.mesh.is_none() => {
                    return Err(Invalid("mesh renderer requires a mesh"));
                }
                VfxRendererKind3d::Atlas if e.texture.is_none() => {
                    return Err(Invalid("atlas renderer requires a texture"));
                }
                VfxRendererKind3d::Ribbon
                    if e.trail.is_none() || self.policy != VfxSimulationPolicy3d::GpuVisual =>
                {
                    return Err(Invalid(
                        "ribbon renderer requires a trail and GpuVisual simulation",
                    ));
                }
                _ => {}
            }
            let c = e.collision;
            if self.policy == VfxSimulationPolicy3d::CpuFixedDeterministic {
                if e.capacity > MAX_CPU_VFX_EMITTER_CAPACITY {
                    return Err(Invalid("CPU emitter capacity exceeds 4096"));
                }
                if !e.sub_emitters.is_empty() {
                    return Err(Invalid("CPU simulation does not support sub-emitters"));
                }
                if e.trail.is_some() {
                    return Err(Invalid("CPU simulation does not support trails"));
                }
                if c.depth || c.terrain || c.analytical {
                    return Err(Invalid("CPU simulation does not support collisions"));
                }
            }
            particles = particles
                .checked_sub(e.capacity)
                .ok_or(Invalid("particle capacity"))?;
            rules -= e.sub_emitters.len() as u32;
            if ![e.spawn_rate, e.drag, e.soft_depth, c.radius]
                .into_iter()
                .chain(e.shape_extents)
                .chain(e.lifetime)
                .chain(e.speed)
                .all(positive)
                || e.lifetime[0] <= 0.
                || e.lifetime[0] > e.lifetime[1]
                || e.speed[0] > e.speed[1]
                || !e.gravity.into_iter().chain(e.wind).all(f32::is_finite)
                || !(0.0..=1.).contains(&c.friction)
                || !(0.0..=1.).contains(&c.restitution)
                || e.atlas_grid[0]
                    .checked_mul(e.atlas_grid[1])
                    .is_none_or(|n| n == 0)
            {
                return Err(Invalid("emitter parameters"));
            }
            for burst in &e.bursts {
                if !positive(burst.time) || burst.count == 0 || burst.count > e.capacity {
                    return Err(Invalid("burst"));
                }
            }
            let mut collision_cooldown = None;
            for rule in &e.sub_emitters {
                if rule.emitter as usize >= self.emitters.len()
                    || rule.spawn_count == 0
                    || rule.spawn_count > b.max_particles
                    || !positive(rule.cooldown)
                {
                    return Err(Invalid("sub-emitter"));
                }
                // A particle owns a single timer shared by all collision rules.
                if rule.trigger == VfxSubEmitterTrigger3d::OnCollision
                    && *collision_cooldown.get_or_insert(rule.cooldown) != rule.cooldown
                {
                    return Err(Invalid(
                        "OnCollision rules must share one cooldown per emitter",
                    ));
                }
            }
            if let Some(t) = e.trail {
                if t.max_trails == 0
                    || t.max_trails > e.capacity
                    || t.samples_per_trail < 2
                    || !positive(t.lifetime)
                    || !positive(t.width)
                {
                    return Err(Invalid("trail"));
                }
                samples = t
                    .max_trails
                    .checked_mul(t.samples_per_trail)
                    .and_then(|n| samples.checked_sub(n))
                    .ok_or(Invalid("trail capacity"))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VfxEffect3dAsset {
    descriptor: VfxEffect3dDescriptor,
    payload_digest: [u8; 32],
}
impl VfxEffect3dAsset {
    pub fn new(descriptor: VfxEffect3dDescriptor) -> Result<Self, VfxEffect3dError> {
        let payload_digest = blake3::hash(encode_body(&descriptor)?.as_slice()).into();
        Ok(Self {
            descriptor,
            payload_digest,
        })
    }
    pub fn descriptor(&self) -> &VfxEffect3dDescriptor {
        &self.descriptor
    }
    pub fn payload_digest(&self) -> [u8; 32] {
        self.payload_digest
    }
    pub fn semantic_digest(&self) -> [u8; 32] {
        self.descriptor.semantic_digest
    }
    pub fn interface_digest(&self) -> [u8; 32] {
        self.descriptor.interface_digest
    }
    pub fn dependencies(&self) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind)> + '_ {
        self.descriptor
            .emitters
            .iter()
            .flat_map(|e| {
                [
                    (e.texture, NpakEntryKind::Image),
                    (e.mesh, NpakEntryKind::Mesh),
                    (e.shader, NpakEntryKind::Shader3d),
                ]
            })
            .filter_map(|(p, k)| Some((p?, k)))
    }
    /// The trailing checksum covers the complete header, both identities and all records.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, VfxEffect3dError> {
        let mut w = encode_body(&self.descriptor)?;
        w.put_bytes(&self.payload_digest)?;
        Ok(w.into_bytes())
    }
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, VfxEffect3dError> {
        let mut r = ByteReader::bounded(bytes, MAX_VFX_EFFECT_BYTES)?;
        r.expect_header(b"NVFX", 1)?;
        if r.u16()? != VFX_EFFECT_ABI {
            return Err(Invalid("ABI"));
        }
        r.expect_remaining(32)?;
        let (body, sum) = bytes.split_at(bytes.len() - 32);
        let payload_digest = *blake3::hash(body).as_bytes();
        if sum != payload_digest {
            return Err(VfxEffect3dError::DigestMismatch);
        }
        let mut r = ByteReader::new(&body[8..]);
        let semantic_digest = r.array()?;
        let interface_digest = r.array()?;
        let policy = VfxSimulationPolicy3d::read(&mut r)?;
        let budgets = VfxEffectBudgets3d {
            max_particles: r.u32()?,
            events_per_tick: r.u32()?,
            max_event_depth: r.u32()?,
            max_sub_emitter_rules: r.u32()?,
            trail_samples: r.u32()?,
        };
        budgets.validate()?;
        let mut parameters = Vec::new();
        for _ in 0..r.checked_count(MAX_PARAMETERS, 4)? {
            parameters.push(VfxParameterDecl3d {
                name: r.str_u16(MAX_NAME)?.into(),
                default: VfxParameterValue3d::read(&mut r)?,
            })
        }
        let mut emitters = Vec::new();
        for _ in 0..r.checked_count(MAX_EMITTERS, 4)? {
            emitters.push(read_emitter(&mut r)?)
        }
        r.finish()?;
        let descriptor = VfxEffect3dDescriptor {
            semantic_digest,
            interface_digest,
            policy,
            budgets,
            parameters,
            emitters,
        };
        descriptor.validate()?;
        Ok(Self {
            descriptor,
            payload_digest,
        })
    }
}
fn encode_body(d: &VfxEffect3dDescriptor) -> Result<BoundedByteWriter, VfxEffect3dError> {
    d.validate()?;
    let mut w = BoundedByteWriter::new(MAX_VFX_EFFECT_BYTES);
    w.put_bytes(b"NVFX")?;
    w.put_u16(1)?;
    w.put_u16(VFX_EFFECT_ABI)?;
    w.put_bytes(&d.semantic_digest)?;
    w.put_bytes(&d.interface_digest)?;
    w.put_u8(d.policy as u8)?;
    let b = d.budgets;
    for n in [
        b.max_particles,
        b.events_per_tick,
        b.max_event_depth,
        b.max_sub_emitter_rules,
        b.trail_samples,
    ] {
        w.put_u32(n)?
    }
    w.put_len_u32(d.parameters.len())?;
    for p in &d.parameters {
        w.put_str_u16(&p.name, MAX_NAME)?;
        p.default.write(&mut w)?;
    }
    w.put_len_u32(d.emitters.len())?;
    for e in &d.emitters {
        w.put_str_u16(&e.name, MAX_NAME)?;
        w.put_u32(e.capacity)?;
        w.put_f32(e.spawn_rate)?;
        w.put_len_u32(e.bursts.len())?;
        for b in &e.bursts {
            w.put_f32(b.time)?;
            w.put_u32(b.count)?
        }
        w.put_u8(e.shape as u8)?;
        w.put_floats(e.shape_extents)?;
        w.put_floats(e.lifetime)?;
        w.put_floats(e.speed)?;
        w.put_floats(e.gravity)?;
        w.put_f32(e.drag)?;
        w.put_floats(e.wind)?;
        let c = e.collision;
        w.put_bool(c.depth)?;
        w.put_bool(c.terrain)?;
        w.put_bool(c.analytical)?;
        w.put_floats([c.radius, c.restitution, c.friction])?;
        w.put_bool(e.trail.is_some())?;
        if let Some(t) = e.trail {
            w.put_u32(t.max_trails)?;
            w.put_u32(t.samples_per_trail)?;
            w.put_floats([t.lifetime, t.width])?;
        }
        w.put_len_u32(e.sub_emitters.len())?;
        for rule in &e.sub_emitters {
            w.put_u8(rule.trigger as u8)?;
            w.put_u32(rule.emitter)?;
            w.put_u32(rule.spawn_count)?;
            w.put_f32(rule.cooldown)?;
        }
        w.put_u8(e.renderer as u8)?;
        w.put_u32(e.atlas_grid[0])?;
        w.put_u32(e.atlas_grid[1])?;
        w.put_u8(e.blend as u8)?;
        w.put_bool(e.lit)?;
        w.put_f32(e.soft_depth)?;
        for product in [e.texture, e.mesh, e.shader] {
            w.put_bool(product.is_some())?;
            if let Some(p) = product {
                w.put_bytes(&p.to_bytes())?
            }
        }
    }
    w.check_additional(32)?;
    Ok(w)
}
fn read_emitter(r: &mut ByteReader<'_>) -> Result<VfxEmitterDef3d, VfxEffect3dError> {
    let name = r.str_u16(MAX_NAME)?.into();
    let capacity = r.u32()?;
    let spawn_rate = r.f32_finite()?;
    let mut bursts = Vec::new();
    for _ in 0..r.checked_count(MAX_BURSTS, 8)? {
        bursts.push(VfxBurst3d {
            time: r.f32_finite()?,
            count: r.u32()?,
        })
    }
    let shape = VfxShape3d::read(r)?;
    let shape_extents = r.floats_finite()?;
    let lifetime = r.floats_finite()?;
    let speed = r.floats_finite()?;
    let gravity = r.floats_finite()?;
    let drag = r.f32_finite()?;
    let wind = r.floats_finite()?;
    let collision = VfxCollision3d {
        depth: r.bool()?,
        terrain: r.bool()?,
        analytical: r.bool()?,
        radius: r.f32_finite()?,
        restitution: r.f32_finite()?,
        friction: r.f32_finite()?,
    };
    let trail = if r.bool()? {
        Some(VfxTrail3d {
            max_trails: r.u32()?,
            samples_per_trail: r.u32()?,
            lifetime: r.f32_finite()?,
            width: r.f32_finite()?,
        })
    } else {
        None
    };
    let mut sub_emitters = Vec::new();
    for _ in 0..r.checked_count(VfxEffectBudgets3d::MAX.max_sub_emitter_rules as usize, 13)? {
        sub_emitters.push(VfxSubEmitterRule3d {
            trigger: VfxSubEmitterTrigger3d::read(r)?,
            emitter: r.u32()?,
            spawn_count: r.u32()?,
            cooldown: r.f32_finite()?,
        })
    }
    let renderer = VfxRendererKind3d::read(r)?;
    let atlas_grid = [r.u32()?, r.u32()?];
    let blend = VfxBlend3d::read(r)?;
    let lit = r.bool()?;
    let soft_depth = r.f32_finite()?;
    let mut product = || -> Result<_, VfxEffect3dError> {
        if r.bool()? {
            Ok(Some(
                AssetProductRef::from_bytes(r.array()?).map_err(|_| Invalid("product"))?,
            ))
        } else {
            Ok(None)
        }
    };
    Ok(VfxEmitterDef3d {
        name,
        capacity,
        spawn_rate,
        bursts,
        shape,
        shape_extents,
        lifetime,
        speed,
        gravity,
        drag,
        wind,
        collision,
        trail,
        sub_emitters,
        renderer,
        atlas_grid,
        blend,
        lit,
        soft_depth,
        texture: product()?,
        mesh: product()?,
        shader: product()?,
    })
}
#[cfg(test)]
#[path = "../tests/unit/vfx.rs"]
mod tests;
