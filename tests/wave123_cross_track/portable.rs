use nara_ai::{AiAgent, AiRuntime, AiSnapshot};
use nara_animation::timeline::{
    TimelineAsset, TimelinePlayer, TimelinePortableError, TimelinePortableSnapshot,
};
use nara_app::{FixedCheckpoint, FixedResourceCheckpoint};
use nara_asset::Handle;
use nara_core::AssetId;
use nara_ecs::World;
use nara_net::{NetError, participant::PortableParticipant, rollback::PortableSetup};

pub fn failure(error: impl std::fmt::Display) -> NetError {
    NetError::PortableCheckpoint(error.to_string())
}

pub struct Timeline(pub [Handle<TimelineAsset>; 2]);

fn timeline_id(index: usize) -> AssetId {
    AssetId::try_from_bytes([index as u8 + 10; 16]).unwrap()
}

impl PortableParticipant for Timeline {
    fn section_id(&self) -> &'static str {
        "timeline"
    }
    fn covered_checkpoint_keys(&self) -> &'static [&'static str] {
        &[TimelinePlayer::KEY]
    }

    fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
        TimelinePortableSnapshot::capture_world(
            world,
            |world, entity| {
                PortableSetup::entity_key(world, entity).map_err(|_| TimelinePortableError::Entity)
            },
            |_, handle| {
                self.0
                    .iter()
                    .position(|&local| local == handle)
                    .map(timeline_id)
                    .ok_or(TimelinePortableError::Asset)
            },
        )
        .and_then(|snapshot| snapshot.encode())
        .map_err(failure)
    }

    fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
        let entities = PortableSetup::entity_map(world)?;
        TimelinePortableSnapshot::decode(bytes)
            .and_then(|snapshot| {
                snapshot.restore_world(
                    world,
                    |_, key| {
                        entities
                            .get(&key)
                            .copied()
                            .ok_or(TimelinePortableError::Entity)
                    },
                    |_, id| {
                        self.0
                            .iter()
                            .enumerate()
                            .find_map(|(index, &handle)| {
                                (timeline_id(index) == id).then_some(handle)
                            })
                            .ok_or(TimelinePortableError::Asset)
                    },
                )
            })
            .map_err(failure)
    }
}

pub struct Ai;

impl PortableParticipant for Ai {
    fn section_id(&self) -> &'static str {
        AiAgent::KEY
    }
    fn covered_checkpoint_keys(&self) -> &'static [&'static str] {
        &[AiRuntime::KEY]
    }

    fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
        AiSnapshot::capture(world.resource::<AiRuntime>())
            .and_then(|snapshot| snapshot.bytes())
            .map_err(failure)
    }

    fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
        AiSnapshot::from_bytes(bytes)
            .and_then(|snapshot| snapshot.restore_world(world))
            .map_err(failure)
    }
}
