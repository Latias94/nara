//! Packet framing and numeric encodings for `nara.net.v1`.

use nara_core::Quat;
use serde::Deserialize;

use crate::{
    NET_PROTOCOL_DOMAIN, NET_PROTOCOL_VERSION, NetDecodeLimits, NetError, NetMessage, NetPacket,
    protocol::{cap, check_version},
    replication::{
        NetComponentPayload, NetComponentRemoval, NetDelta, NetEntityKey, NetEntitySnapshot,
        NetSnapshot,
    },
};

const VERSION_END: usize = NET_PROTOCOL_DOMAIN.len() + 2;
const CHECKSUM_BYTES: usize = 16;
const HEADER_BYTES: usize = VERSION_END + CHECKSUM_BYTES;

/// Domain bytes, LE version, 16 BLAKE3 checksum bytes, and one Postcard packet. The checksum
/// detects corruption. A host requiring authenticated peers supplies authentication separately.
pub fn encode_packet(packet: &NetPacket, limits: &NetDecodeLimits) -> Result<Vec<u8>, NetError> {
    check_message(packet, limits)?;
    let size = packet_size(packet)?;
    cap("packet bytes", size, limits.max_packet_bytes)?;
    let mut output = Vec::with_capacity(size);
    output.extend_from_slice(NET_PROTOCOL_DOMAIN.as_bytes());
    output.extend_from_slice(&NET_PROTOCOL_VERSION.to_le_bytes());
    output.resize(HEADER_BYTES, 0);
    postcard::to_io(packet, &mut output)?;
    let checksum = blake3::hash(&output[HEADER_BYTES..]);
    output[VERSION_END..HEADER_BYTES].copy_from_slice(&checksum.as_bytes()[..CHECKSUM_BYTES]);
    Ok(output)
}

/// Checks frame size and collection lengths before allocating each payload. Rejects trailing bytes.
pub fn decode_packet(bytes: &[u8], limits: &NetDecodeLimits) -> Result<NetPacket, NetError> {
    cap("packet bytes", bytes.len(), limits.max_packet_bytes)?;
    let Some((header, body)) = bytes.split_at_checked(HEADER_BYTES) else {
        return Err(NetError::Malformed("truncated packet header"));
    };
    if !header.starts_with(NET_PROTOCOL_DOMAIN.as_bytes()) {
        return Err(NetError::Malformed("invalid protocol domain"));
    }
    check_version(u16::from_le_bytes([
        header[VERSION_END - 2],
        header[VERSION_END - 1],
    ]))?;
    if header[VERSION_END..] != blake3::hash(body).as_bytes()[..CHECKSUM_BYTES] {
        return Err(NetError::Malformed("packet checksum mismatch"));
    }
    let mut reader = Reader(body);
    let session_id = reader.read()?;
    let message = match reader.read::<u32>()? {
        0 => NetMessage::Handshake(reader.read()?),
        1 => NetMessage::Snapshot(NetSnapshot {
            server_tick: reader.read()?,
            entities: reader.rows(limits)?,
        }),
        2 => NetMessage::Delta(NetDelta {
            server_tick: reader.read()?,
            baseline_tick: reader.read()?,
            spawns: reader.rows(limits)?,
            despawns: reader.sequence("despawns", limits.max_entities, Reader::entity)?,
            updates: reader.rows(limits)?,
            removals: reader.sequence(
                "component removals",
                limits
                    .max_entities
                    .saturating_mul(limits.max_components_per_entity),
                |reader| {
                    Ok(NetComponentRemoval {
                        entity: reader.entity()?,
                        component_id: reader.read()?,
                    })
                },
            )?,
        }),
        3 => NetMessage::Ack(reader.read()?),
        _ => return Err(NetError::Malformed("unknown packet type")),
    };
    if !reader.0.is_empty() {
        return Err(NetError::Malformed("trailing packet bytes"));
    }
    let packet = NetPacket {
        session_id,
        message,
    };
    check_message(&packet, limits)?;
    Ok(packet)
}

pub(crate) fn check_message(packet: &NetPacket, limits: &NetDecodeLimits) -> Result<(), NetError> {
    match &packet.message {
        NetMessage::Handshake(handshake) => {
            check_version(handshake.protocol_version)?;
            handshake.check_session(packet.session_id)
        }
        NetMessage::Snapshot(snapshot) => snapshot.check_limits(limits),
        NetMessage::Delta(delta) => delta.check_limits(limits),
        NetMessage::Ack(_) => Ok(()),
    }
}

pub(crate) fn check_packet_size(
    packet: &NetPacket,
    limits: &NetDecodeLimits,
) -> Result<(), NetError> {
    cap(
        "packet bytes",
        packet_size(packet)?,
        limits.max_packet_bytes,
    )
}

pub(crate) fn packet_size(packet: &NetPacket) -> Result<usize, NetError> {
    let bytes = postcard::experimental::serialized_size(packet)?;
    Ok(HEADER_BYTES.saturating_add(bytes))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn read<T: Deserialize<'a>>(&mut self) -> Result<T, NetError> {
        let (value, rest) = postcard::take_from_bytes(self.0)?;
        self.0 = rest;
        Ok(value)
    }

    fn count(&mut self, kind: &'static str, limit: usize) -> Result<usize, NetError> {
        let count = self.read::<u32>()? as usize;
        cap(kind, count, limit)?;
        if count > self.0.len() {
            return Err(NetError::Malformed(
                "collection exceeds remaining packet bytes",
            ));
        }
        Ok(count)
    }

    fn sequence<T>(
        &mut self,
        kind: &'static str,
        limit: usize,
        mut read: impl FnMut(&mut Self) -> Result<T, NetError>,
    ) -> Result<Vec<T>, NetError> {
        let count = self.count(kind, limit)?;
        let mut result = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            result.push(read(self)?);
        }
        Ok(result)
    }

    fn entity(&mut self) -> Result<NetEntityKey, NetError> {
        Ok(NetEntityKey {
            id: self.read()?,
            generation: self.read()?,
        })
    }

    fn rows(&mut self, limits: &NetDecodeLimits) -> Result<Vec<NetEntitySnapshot>, NetError> {
        self.sequence("entity rows", limits.max_entities, |reader| {
            let entity = reader.entity()?;
            let components = reader.sequence(
                "components per entity",
                limits.max_components_per_entity,
                |reader| {
                    let component_id = reader.read()?;
                    let count = reader.count("component bytes", limits.max_component_bytes)?;
                    let (bytes, rest) = reader.0.split_at(count);
                    reader.0 = rest;
                    Ok(NetComponentPayload {
                        component_id,
                        bytes: bytes.to_vec(),
                    })
                },
            )?;
            Ok(NetEntitySnapshot { entity, components })
        })
    }
}

pub fn normalize_f32(value: f32) -> Result<f32, NetError> {
    if !value.is_finite() {
        return Err(NetError::NonFinite);
    }
    Ok(value + 0.0)
}

/// Maps the closed interval `[min, max]` to `0..=steps`, rounding to the nearest grid point.
pub fn quantize_f32(value: f32, min: f32, max: f32, steps: u16) -> Result<u16, NetError> {
    let (min, max) = quantization_range(min, max, steps)?;
    let value = f64::from(normalize_f32(value)?);
    if value < min || value > max {
        return Err(NetError::Malformed("value outside quantization range"));
    }
    Ok(((value - min) / (max - min) * f64::from(steps)).round() as u16)
}

pub fn dequantize_f32(code: u16, min: f32, max: f32, steps: u16) -> Result<f32, NetError> {
    let (min, max) = quantization_range(min, max, steps)?;
    if code > steps {
        return Err(NetError::Malformed("code outside quantization range"));
    }
    if code == 0 {
        return Ok(min as f32);
    }
    if code == steps {
        return Ok(max as f32);
    }
    let factor = f64::from(code) / f64::from(steps);
    normalize_f32(((1.0 - factor) * min + factor * max) as f32)
}

fn quantization_range(min: f32, max: f32, steps: u16) -> Result<(f64, f64), NetError> {
    let min = f64::from(normalize_f32(min)?);
    let max = f64::from(normalize_f32(max)?);
    if max <= min || steps == 0 {
        return Err(NetError::InvalidConfig(
            "quantization requires min < max and positive steps",
        ));
    }
    Ok((min, max))
}

/// Smallest-three encoding. The largest-magnitude component is reconstructed with positive sign.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuantizedUnitQuat {
    pub omitted: u8,
    pub components: [i16; 3],
}

use serde::Serialize;
const QUAT_SCALE: f64 = std::f64::consts::SQRT_2 * i16::MAX as f64;

pub fn quantize_unit_quat(value: Quat) -> Result<QuantizedUnitQuat, NetError> {
    if !value.is_finite() {
        return Err(NetError::NonFinite);
    }
    let values = value.to_array().map(f64::from);
    let length_squared: f64 = values.iter().map(|value| value * value).sum();
    if (length_squared - 1.0).abs() > 1.0e-4 {
        return Err(NetError::Malformed("quaternion must have unit length"));
    }
    let mut omitted = 0;
    for i in 1..4 {
        if values[i].abs() > values[omitted].abs() {
            omitted = i;
        }
    }
    let scale = QUAT_SCALE * values[omitted].signum() / length_squared.sqrt();
    let mut encoded = values
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| i != omitted)
        .map(|(_, value)| {
            (value * scale)
                .round()
                .clamp(-(i16::MAX as f64), i16::MAX as f64) as i16
        });
    Ok(QuantizedUnitQuat {
        omitted: omitted as u8,
        components: std::array::from_fn(|_| encoded.next().unwrap()),
    })
}

pub fn dequantize_unit_quat(value: QuantizedUnitQuat) -> Result<Quat, NetError> {
    if value.omitted >= 4 || value.components.contains(&i16::MIN) {
        return Err(NetError::Malformed("invalid smallest-three quaternion"));
    }
    let components = value.components.map(|value| f64::from(value) / QUAT_SCALE);
    let remaining = 1.0 - components.iter().map(|value| value * value).sum::<f64>();
    if remaining < 0.0 {
        return Err(NetError::Malformed(
            "invalid smallest-three quaternion length",
        ));
    }
    let omitted_value = remaining.sqrt();
    if components
        .iter()
        .any(|value| value.abs() > omitted_value + 2.0 / QUAT_SCALE)
    {
        return Err(NetError::Malformed(
            "omitted quaternion component is not the largest",
        ));
    }
    let mut components = components.into_iter();
    Ok(Quat::from_array(std::array::from_fn(|i| {
        if i == usize::from(value.omitted) {
            omitted_value as f32
        } else {
            components.next().unwrap() as f32
        }
    })))
}
