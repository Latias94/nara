/// Hard ceilings. A host can select a smaller budget for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameplayLimits {
    pub max_source_bytes: usize,
    pub max_cooked_bytes: usize,
    pub max_id_bytes: usize,
    pub max_tags: usize,
    pub max_tag_depth: usize,
    pub max_query_nodes: usize,
    pub max_mutations_per_tick: usize,
    pub max_reaction_depth: usize,
    pub max_buffer_per_seat: usize,
    pub max_interaction_candidates: usize,
    pub max_records: usize,
}

impl GameplayLimits {
    pub const MAX: Self = Self {
        max_source_bytes: 4 * 1024 * 1024,
        max_cooked_bytes: 16 * 1024 * 1024,
        max_id_bytes: 128,
        max_tags: 65_535,
        max_tag_depth: 16,
        max_query_nodes: 256,
        max_mutations_per_tick: 8_192,
        max_reaction_depth: 8,
        max_buffer_per_seat: 32,
        max_interaction_candidates: 4_096,
        max_records: 65_536,
    };
}

impl Default for GameplayLimits {
    fn default() -> Self {
        Self::MAX
    }
}
