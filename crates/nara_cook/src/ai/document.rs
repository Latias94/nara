//! References are zero-based declaration indices. The first scope is the root.
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiAuthoringDocument {
    pub schema: u32,
    pub channels: u8,
    pub cadence: u32,
    pub scopes: Vec<Scope>,
    pub actions: Vec<Action>,
    #[serde(default)]
    pub quota_pools: Vec<Pool>,
    #[serde(default)]
    pub optimize_scope_action_order: bool,
    pub spatial: Option<Grid>,
    pub htn: Option<Domain>,
    pub crowd: Option<Crowd>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub name: String,
    pub parent: Option<u16>,
    pub actions: Vec<u16>,
    #[serde(default)]
    pub transitions: Vec<EventTransition>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventTransition {
    pub event: u32,
    pub to: u16,
    #[serde(default)]
    pub tier: u8,
    #[serde(default)]
    pub priority: u16,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub name: String,
    pub capacity: u32,
    #[serde(default)]
    pub keyed_by_target_slot: bool,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quota {
    pub pool: u16,
    pub lease_ticks: u32,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub name: String,
    pub channel: u8,
    #[serde(default)]
    pub targeted: bool,
    #[serde(default)]
    pub priority: u16,
    pub weight: Option<f32>,
    #[serde(default)]
    pub aggregation: Aggregation,
    #[serde(default)]
    pub considerations: Vec<Consideration>,
    #[serde(default)]
    pub resource_mask: u32,
    #[serde(default)]
    pub delivery: Delivery,
    pub quota: Option<Quota>,
}
#[derive(Debug, Deserialize, Default)]
pub enum Aggregation {
    #[default]
    Product,
    CompensatedProduct,
    Minimum,
}
#[derive(Debug, Deserialize, Default)]
pub enum Delivery {
    #[default]
    Continuous,
    DeduplicatedEdge,
    DeferredUntilSettlement,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consideration {
    pub input: u16,
    #[serde(default)]
    pub paired: bool,
    #[serde(default)]
    pub curve: Curve,
}
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub enum Curve {
    #[default]
    Identity,
    Linear {
        y0: f32,
        y1: f32,
    },
    Step {
        threshold: f32,
        below: f32,
        above: f32,
    },
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grid {
    pub chunk_size: u16,
    pub chunks_x: u16,
    pub chunks_y: u16,
    pub floors: u16,
    pub layers: u8,
    #[serde(default)]
    pub origin_chunk_x: i32,
    #[serde(default)]
    pub origin_chunk_y: i32,
    #[serde(default)]
    pub update_policy: Policy,
    #[serde(default)]
    pub diffusion: f32,
    #[serde(default)]
    pub decay: f32,
    #[serde(default)]
    pub max_portals: usize,
}
#[derive(Debug, Deserialize, Default)]
pub enum Policy {
    #[default]
    EveryTick,
    DirtyEvent,
    Periodic(u32),
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domain {
    pub facts: Vec<Fact>,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub methods: Vec<Method>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
    pub name: String,
    pub initial: Value,
}
#[derive(Debug, Deserialize, Clone, Copy)]
pub enum Value {
    Bool(bool),
    Integer(i32),
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub fact: u16,
    pub value: Value,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Task {
    Compound(String),
    Pause(String),
    Primitive {
        name: String,
        action: u16,
        target_entity: Option<u64>,
        #[serde(default)]
        preconditions: Vec<Assignment>,
        #[serde(default)]
        effects: Vec<Assignment>,
    },
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Method {
    pub task: u16,
    #[serde(default)]
    pub preconditions: Vec<Assignment>,
    pub subtasks: Vec<u16>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crowd {
    /// Authoring budgets for groups and their action lists. Physical population is host-owned.
    pub group_limit: usize,
    pub actions_per_group: usize,
    pub archetypes: Vec<Archetype>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Archetype {
    pub name: String,
    pub actions: Vec<CrowdAction>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdAction {
    pub name: String,
    #[serde(default)]
    pub priority: u16,
    #[serde(default)]
    pub inputs: Vec<u16>,
}
