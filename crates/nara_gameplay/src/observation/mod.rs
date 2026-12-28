#[derive(nara_ecs::Component, nara_reflect::Schema, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[schema(crate = "nara_reflect", id = "nara.gameplay.Status", version = 1)]
pub struct GameplayStatus {
    pub sim_tick: u64,
    pub actor_count: u32,
    pub active_effects: u32,
    pub pending_settled_effects: u32,
}
