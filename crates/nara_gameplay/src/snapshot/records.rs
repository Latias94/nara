use crate::{ActorKey, CatalogDigest, EntityUuid, GameplayEntityKey, InteractionKey};
use nara_core::source::AssetProductRef;
use nara_reflect::SchemaValue;

#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SnapshotBinding {
    /// Optional stable locator supplied by the host. Admission always checks the content itself.
    pub asset_product_ref: Option<AssetProductRef>,
    pub catalog_id: String,
    pub rules_version: u32,
    pub catalog_digest: CatalogDigest,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub enum SavedEntity {
    #[schema(discriminant = 0)]
    Authored(EntityUuid),
    #[schema(discriminant = 1)]
    Spawned {
        spawner: EntityUuid,
        serial: u64,
        generation: u32,
    },
}
impl From<GameplayEntityKey> for SavedEntity {
    fn from(value: GameplayEntityKey) -> Self {
        match value {
            GameplayEntityKey::Authored(id) => Self::Authored(id),
            GameplayEntityKey::Spawned {
                spawner,
                serial,
                generation,
            } => Self::Spawned {
                spawner,
                serial,
                generation,
            },
        }
    }
}
impl From<SavedEntity> for GameplayEntityKey {
    fn from(value: SavedEntity) -> Self {
        match value {
            SavedEntity::Authored(id) => Self::Authored(id),
            SavedEntity::Spawned {
                spawner,
                serial,
                generation,
            } => Self::Spawned {
                spawner,
                serial,
                generation,
            },
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedActorKey {
    pub entity: SavedEntity,
    pub incarnation: u32,
}
impl From<ActorKey> for SavedActorKey {
    fn from(value: ActorKey) -> Self {
        Self {
            entity: value.entity.into(),
            incarnation: value.incarnation,
        }
    }
}
impl From<SavedActorKey> for ActorKey {
    fn from(value: SavedActorKey) -> Self {
        Self {
            entity: value.entity.into(),
            incarnation: value.incarnation,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub enum SavedSource {
    #[schema(discriminant = 0)]
    Actor(SavedActorKey),
    #[schema(discriminant = 1)]
    Effect(u64),
    #[schema(discriminant = 2)]
    External(u64),
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedGrant {
    pub tag: u16,
    pub source: SavedSource,
    pub count: u32,
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedAttribute {
    pub id: String,
    pub base_raw: i64,
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedEffect {
    pub instance_id: u64,
    pub effect_id: String,
    pub source: SavedActorKey,
    pub stacks: u32,
    pub target_local: bool,
    pub elapsed: u64,
    pub remaining: Option<u64>,
    pub until_period: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedActor {
    pub key: SavedActorKey,
    pub actor_tick: u64,
    pub grounded: bool,
    pub last_grounded: Option<u64>,
    pub coyote_consumed: bool,
    pub attributes: Vec<SavedAttribute>,
    pub grants: Vec<SavedGrant>,
    pub effects: Vec<SavedEffect>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedInteractionKey {
    pub target: SavedEntity,
    pub actor: Option<SavedActorKey>,
}
impl From<InteractionKey> for SavedInteractionKey {
    fn from(key: InteractionKey) -> Self {
        Self {
            target: key.target.into(),
            actor: key.actor.map(Into::into),
        }
    }
}
impl From<SavedInteractionKey> for InteractionKey {
    fn from(key: SavedInteractionKey) -> Self {
        Self {
            target: key.target.into(),
            actor: key.actor.map(Into::into),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedInside {
    pub actor: SavedActorKey,
    pub target: SavedEntity,
    pub template: String,
    pub entered: u64,
    pub next_trigger: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedHold {
    pub template_id: String,
    pub seat: u32,
    pub actor: SavedActorKey,
    pub target: SavedEntity,
    pub action_id: String,
    pub held_ticks: u32,
}
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct SavedCooldown {
    pub key: SavedInteractionKey,
    pub until: u64,
}
