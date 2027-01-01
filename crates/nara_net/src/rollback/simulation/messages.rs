use super::{NaraSimulation, NetError, NetworkInput, QuantizedHostMessage, RollbackWorldRunner};
use nara_app::FixedEventLog;
use nara_ecs::{DetectChangesMut, Message, Messages, World};
use std::{
    any::{TypeId, type_name},
    collections::BTreeMap,
    marker::PhantomData,
};
type StagedMessage = Box<dyn FnOnce(&mut World)>;
type StagedWrite = Box<dyn Fn(&mut World)>;
type Decode = fn(&World, &[u8]) -> Result<StagedWrite, NetError>;
pub(in crate::rollback) struct MessageCodec {
    id: TypeId,
    pub(in crate::rollback) key: &'static str,
    pub(in crate::rollback) install:
        fn(&mut RollbackWorldRunner, u32, &'static str) -> Result<(), NetError>,
    decode: Decode,
    stage_scratch: fn(&mut World) -> StagedMessage,
    stage_buffer: fn(&mut World) -> StagedMessage,
}
struct MessageSection<M>(&'static str, PhantomData<M>);
impl<M: Message + Clone + serde::Serialize + serde::de::DeserializeOwned>
    crate::participant::PortableParticipant for MessageSection<M>
{
    fn section_id(&self) -> &'static str {
        self.0
    }
    fn export(&self, w: &World) -> Result<Vec<u8>, NetError> {
        let log = w
            .get_resource::<FixedEventLog<M>>()
            .ok_or_else(unregistered::<M>)?;
        let pending = w
            .get_resource::<Messages<M>>()
            .ok_or_else(unregistered::<M>)?
            .iter_current_update_messages()
            .collect::<Vec<_>>();
        let tick = w.resource::<nara_app::FixedTime>().tick();
        Ok(postcard::to_stdvec(&(log.at(tick), pending))?)
    }
    fn import(&self, w: &mut World, b: &[u8]) -> Result<(), NetError> {
        let ((events, pending), tail) = postcard::take_from_bytes::<(Vec<M>, Vec<M>)>(b)?;
        if !tail.is_empty() {
            return Err(NetError::Malformed("trailing message bytes"));
        }
        FixedEventLog::<M>::install(
            w,
            w.resource::<nara_app::FixedTime>().tick(),
            events,
            pending,
        )?;
        Ok(())
    }
}
fn install_message<M: Message + Clone + serde::Serialize + serde::de::DeserializeOwned>(
    runner: &mut RollbackWorldRunner,
    tag: u32,
    key: &'static str,
) -> Result<(), NetError> {
    let id = TypeId::of::<M>();
    let section = MessageSection::<M>(key, PhantomData);
    runner.validate_portable_section(&section)?;
    if runner.messages.contains(&id) {
        return Err(NetError::InvalidConfig("duplicate fixed message owner"));
    }
    if !runner.app().rollback_message_types().any(|(t, _)| t == id) {
        return Err(unregistered::<M>());
    }
    runner.add_digest("fixed message", key, move |app, _, digest| {
        let world = app.world();
        let tick = app.capture_fixed_clock()?.time().tick();
        let log = world
            .get_resource::<FixedEventLog<M>>()
            .ok_or_else(unregistered::<M>)?;
        let messages = world
            .get_resource::<Messages<M>>()
            .ok_or_else(unregistered::<M>)?;
        digest.push_u32(tag);
        digest.push_bytes(&postcard::to_stdvec(log.at(tick))?);
        for m in messages.iter_current_update_messages() {
            digest.push_bytes(&postcard::to_stdvec(m)?)
        }
        Ok(())
    })?;
    runner.messages.insert(id);
    runner.portable_keys.insert(key);
    runner.portable.insert(key, Box::new(section));
    Ok(())
}
fn unregistered<M>() -> NetError {
    NetError::UnregisteredHostFixedMessage {
        message: type_name::<M>(),
    }
}
impl<I: NetworkInput> NaraSimulation<I> {
    pub fn register_message<M: Message + Clone + serde::Serialize + serde::de::DeserializeOwned>(
        &mut self,
        tag: u32,
        key: &'static str,
    ) -> Result<(), NetError> {
        self.ensure_mutable_registration()?;
        let id = TypeId::of::<M>();
        if self.codecs.contains_key(&tag) || self.codecs.values().any(|codec| codec.id == id) {
            return Err(NetError::InvalidConfig("duplicate fixed message codec"));
        }
        install_message::<M>(&mut self.runner, tag, key)?;
        self.codecs.insert(
            tag,
            MessageCodec {
                id,
                key,
                install: install_message::<M>,
                stage_scratch: |world| {
                    let mut scratch = Messages::<M>::default();
                    let mut live = world.resource_mut::<Messages<M>>();
                    let current = live
                        .iter_current_update_messages()
                        .cloned()
                        .collect::<Vec<_>>();
                    let previous = live
                        .get_cursor()
                        .read(&live)
                        .take(live.len() - current.len())
                        .cloned()
                        .collect::<Vec<_>>();
                    scratch.write_batch(previous);
                    scratch.update();
                    scratch.write_batch(current);
                    std::mem::swap(live.bypass_change_detection(), &mut scratch);
                    Box::new(move |world| {
                        if let Some(mut live) = world.get_resource_mut::<Messages<M>>() {
                            std::mem::swap(live.bypass_change_detection(), &mut scratch);
                        }
                    })
                },
                stage_buffer: |world| {
                    // Fallback rollback if a mid-tick runtime failure aborts after admission.
                    let messages = world.resource::<Messages<M>>();
                    let current = messages
                        .iter_current_update_messages()
                        .cloned()
                        .collect::<Vec<_>>();
                    let previous = messages
                        .get_cursor()
                        .read(messages)
                        .take(messages.len() - current.len())
                        .cloned()
                        .collect::<Vec<_>>();
                    Box::new(move |world| {
                        if let Some(mut messages) = world.get_resource_mut::<Messages<M>>() {
                            messages.clear();
                            messages.write_batch(previous);
                            messages.update();
                            messages.write_batch(current);
                        }
                    })
                },
                decode: |world, b| {
                    let (m, rest) = postcard::take_from_bytes::<M>(b)?;
                    if !rest.is_empty() {
                        return Err(NetError::Malformed("trailing fixed message"));
                    }
                    world
                        .get_resource::<Messages<M>>()
                        .ok_or_else(unregistered::<M>)?;
                    Ok(Box::new(move |w| {
                        w.resource_mut::<Messages<M>>().write(m.clone());
                    }))
                },
            },
        );
        Ok(())
    }
    pub fn queue_fixed_message<M: Message + serde::Serialize>(
        &mut self,
        message: M,
    ) -> Result<(), NetError> {
        let (&type_tag, _) = self
            .codecs
            .iter()
            .find(|(_, codec)| codec.id == TypeId::of::<M>())
            .ok_or_else(unregistered::<M>)?;
        if !self.runner.app().world().contains_resource::<Messages<M>>() {
            return Err(unregistered::<M>());
        }
        let payload = postcard::to_stdvec(&message)?;
        if self.pending.len() >= crate::input::MAX_QUANTIZED_HOST_MESSAGES
            || payload.len() > crate::input::MAX_QUANTIZED_HOST_MESSAGE_BYTES
        {
            return Err(NetError::InvalidConfig("host message capacity"));
        }
        self.pending
            .push(QuantizedHostMessage { type_tag, payload });
        Ok(())
    }

    pub(super) fn prepare_messages(&self, inputs: &[I]) -> Result<PreparedMessages, NetError> {
        let w = self.runner.app().world();
        let mut writes = Vec::new();
        let mut scratch = BTreeMap::new();
        let mut buffers = BTreeMap::new();
        for msg in inputs.iter().flat_map(NetworkInput::host_messages) {
            let codec = self
                .codecs
                .get(&msg.type_tag)
                .ok_or(NetError::Malformed("unknown host message tag"))?;
            scratch.insert(msg.type_tag, codec.stage_scratch);
            buffers.insert(msg.type_tag, codec.stage_buffer);
            writes.push((codec.decode)(w, &msg.payload)?);
        }
        Ok(PreparedMessages {
            writes,
            scratch,
            buffers,
        })
    }
}

pub(super) struct PreparedMessages {
    writes: Vec<StagedWrite>,
    scratch: BTreeMap<u32, fn(&mut World) -> StagedMessage>,
    buffers: BTreeMap<u32, fn(&mut World) -> StagedMessage>,
}
impl PreparedMessages {
    /// Temporarily replaces live `Messages<M>` with scratch clones containing the staged
    /// writes so fixed-tick gates inspect the exact candidate state without mutating live IDs.
    pub(super) fn preflight(&self, world: &mut World) -> impl FnOnce(&mut World) + use<> {
        let restore: Vec<_> = self.scratch.values().map(|stage| stage(world)).collect();
        for write in &self.writes {
            write(world);
        }
        move |world| {
            for swap_back in restore {
                swap_back(world);
            }
        }
    }

    pub(super) fn publish(&self, world: &mut World) -> impl FnOnce(&mut World) + use<> {
        let restore: Vec<_> = self.buffers.values().map(|stage| stage(world)).collect();
        for write in &self.writes {
            write(world);
        }
        move |world| {
            for rollback in restore {
                rollback(world);
            }
        }
    }
}
