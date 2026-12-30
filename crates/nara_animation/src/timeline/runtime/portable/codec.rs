use super::*;
use crate::timeline::{MAX_TIMELINE_KEYS_PER_TRACK, MAX_TIMELINE_TRACKS, asset::MAX_TEXT_BYTES};
use events::Kind;
use nara_core::wire::{BoundedByteWriter as Writer, ByteReader as Reader};

const MAGIC: &[u8; 4] = b"TLPS";
const VERSION: u16 = 1;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ROWS: usize = 1 << 18;

fn check(valid: bool) -> Result<()> {
    valid.then_some(()).ok_or(Error::Invalid)
}
fn indices(track: u32, marker: u32) -> bool {
    if track == u32::MAX {
        return marker == 0;
    }
    (track as usize) < MAX_TIMELINE_TRACKS
        && (marker == u32::MAX || (marker as usize) < 2 * MAX_TIMELINE_KEYS_PER_TRACK)
}

impl TimelinePortableSnapshot {
    // Both constructors enforce these invariants. An ordinal is the NEXT occurrence,
    // while the first published occurrence itself is numbered zero. The counters
    // survive play() and may refer to a track from a previous asset.
    pub(super) fn validate(&self) -> Result<()> {
        let mut referenced = BTreeSet::new();
        let mut sources = BTreeSet::new();
        for p in self.players.values() {
            check(sources.insert(p.source))?;
            referenced.insert(p.timeline);
            referenced.extend(p.revision);
            check(
                p.speed.is_finite()
                    && p.time_secs.is_finite()
                    && p.seek.is_none_or(|s| s.time.is_finite()),
            )?;
            check(
                p.rate.is_none_or(|(_, d)| d != 0)
                    && p.cursor.is_some() == p.fixed.is_some()
                    && (p.revision.is_none() || p.fixed.is_some()),
            )?;
            if let (Some(c), Some(cursor)) = (p.fixed, p.cursor) {
                check(
                    c.step != 0
                        && c.remainder < c.denominator
                        && (c.remainder != 0 || !c.remainder_negative)
                        && cursor.time == Duration::from_nanos(c.nanos).as_secs_f64()
                        && cursor.correction == 0.,
                )?;
            }
            for (&(t, m), &next) in &p.ordinals {
                check(indices(t, m) && next != 0 && next <= u64::MAX - MAX_ROWS as u64)?;
            }
        }
        for (&key, &(asset, discarded)) in &self.runtime {
            check(discarded || self.players.contains_key(&key))?;
            check(!discarded || self.discarded.contains(&key))?;
            referenced.insert(asset);
        }
        for c in self.claims.values() {
            check(!c.owners.is_empty() && c.owners.keys().all(|k| self.runtime.contains_key(k)))?;
            if let Some(owner) = c.owner {
                check(c.disabled && c.owners.get(&owner).is_some_and(|a| !a.active))?;
            }
        }
        let mut last = BTreeMap::new();
        // Walk backwards so the first occurrence encountered for each key must end
        // exactly at the saved cursor, unless the player has since been replaced.
        for e in self.events.iter().rev() {
            referenced.insert(e.timeline);
            let id = e.id;
            let pair = (id.track_index, id.marker_index);
            check(indices(pair.0, pair.1) && id.repeat_crossing_ordinal != u64::MAX)?;
            check(matches!(e.kind, Kind::Finished(_)) == (pair.0 == u32::MAX))?;
            if let Kind::Finished(t) | Kind::Activation(_, t, _) = e.kind {
                check(t.is_finite() && t >= 0.)?;
            }
            let key = (id.source, id.incarnation, pair);
            if let Some(later) = last.insert(key, id.repeat_crossing_ordinal) {
                check(later == id.repeat_crossing_ordinal + 1)?;
            } else if let Some(p) = self.players.get(&e.player) {
                check(p.source == id.source)?;
                if p.incarnation == id.incarnation && !self.discarded.contains(&e.player) {
                    check(
                        p.ordinals
                            .get(&pair)
                            .is_some_and(|&next| next == id.repeat_crossing_ordinal + 1),
                    )?;
                }
            }
        }
        check(referenced.iter().eq(self.catalog.keys()))
    }

    /// Canonical little-endian encoding with sorted tables and a BLAKE3 integrity trailer.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new(MAX_BYTES);
        w.put_bytes(MAGIC)?;
        w.put_u16(VERSION)?;
        put_map(&mut w, &self.catalog, |w, id, d| {
            put_asset(w, *id)?;
            w.put_bytes(d)?;
            Ok(())
        })?;
        put_map(&mut w, &self.players, |w, k, p| {
            w.put_bytes(k)?;
            p.write(w)
        })?;
        put_map(&mut w, &self.bindings, |w, k, b| {
            w.put_bytes(k)?;
            b.write(w)
        })?;
        put_map(&mut w, &self.runtime, |w, k, &(asset, discarded)| {
            w.put_bytes(k)?;
            put_asset(w, asset)?;
            w.put_bool(discarded)?;
            Ok(())
        })?;
        check(self.discarded.len() <= MAX_ROWS)?;
        w.put_len_u32(self.discarded.len())?;
        for k in &self.discarded {
            w.put_bytes(k)?;
        }
        put_map(&mut w, &self.claims, |w, k, c| {
            w.put_bytes(k)?;
            w.put_bool(c.original)?;
            w.put_bool(c.disabled)?;
            put_key(w, c.owner)?;
            put_map(w, &c.owners, |w, key, a| {
                w.put_bytes(key)?;
                w.put_bool(a.active)?;
                w.put_bool(a.restore)?;
                Ok(())
            })
        })?;
        w.put_u64(self.tick)?;
        check(self.events.len() <= MAX_ROWS)?;
        w.put_len_u32(self.events.len())?;
        for e in &self.events {
            e.write(&mut w)?;
        }
        w.put_bytes(&content_digest(w.as_slice()))?;
        Ok(w.into_bytes())
    }

    /// Verify integrity, bounds, canonical table order and all world-independent invariants.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::bounded(bytes, MAX_BYTES)?;
        let payload = r.take(bytes.len().checked_sub(32).ok_or(Error::Invalid)?)?;
        check(content_digest(payload) == r.array::<32>()?)?;
        let mut r = Reader::new(payload);
        r.expect_header(MAGIC, VERSION)?;
        let catalog = map(&mut r, 48, |r| Ok((asset(r)?, r.array()?)))?;
        let players = map(&mut r, 48, |r| Ok((r.array()?, Player::read(r)?)))?;
        let bindings = map(&mut r, 25, |r| Ok((r.array()?, Bindings::read(r)?)))?;
        let runtime = map(&mut r, 34, |r| Ok((r.array()?, (asset(r)?, r.bool()?))))?;
        let mut discarded = BTreeSet::new();
        for _ in 0..r.checked_count(MAX_ROWS, 17)? {
            let k = r.array()?;
            check(discarded.last().is_none_or(|last| last < &k))?;
            discarded.insert(k);
        }
        let claims = map(&mut r, 24, |r| {
            let k = r.array()?;
            Ok((
                k,
                Claims {
                    original: r.bool()?,
                    disabled: r.bool()?,
                    owner: key(r)?,
                    owners: map(r, 19, |r| {
                        Ok((
                            r.array()?,
                            Activation {
                                active: r.bool()?,
                                restore: r.bool()?,
                            },
                        ))
                    })?,
                },
            ))
        })?;
        let tick = r.u64()?;
        let count = r.checked_count(MAX_ROWS, 70)?;
        let events = (0..count)
            .map(|_| Event::read(&mut r))
            .collect::<Result<_>>()?;
        r.finish()?;
        let snapshot = Self {
            catalog,
            players,
            bindings,
            runtime,
            discarded,
            claims,
            tick,
            events,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

fn put_map<K, V>(
    w: &mut Writer,
    rows: &BTreeMap<K, V>,
    write: impl Fn(&mut Writer, &K, &V) -> Result<()>,
) -> Result<()> {
    check(rows.len() <= MAX_ROWS)?;
    w.put_len_u32(rows.len())?;
    for (k, v) in rows {
        write(w, k, v)?;
    }
    Ok(())
}
fn map<K: Ord, V>(
    r: &mut Reader<'_>,
    min: usize,
    read: impl Fn(&mut Reader<'_>) -> Result<(K, V)>,
) -> Result<BTreeMap<K, V>> {
    let mut rows = BTreeMap::new();
    for _ in 0..r.checked_count(MAX_ROWS, min)? {
        let (k, v) = read(r)?;
        check(rows.last_key_value().is_none_or(|(last, _)| last < &k))?;
        rows.insert(k, v);
    }
    Ok(rows)
}
fn put_asset(w: &mut Writer, id: AssetId) -> Result<()> {
    w.put_bytes(id.as_uuid().as_bytes())?;
    Ok(())
}
fn asset(r: &mut Reader<'_>) -> Result<AssetId> {
    AssetId::try_from_bytes(r.array()?).map_err(|_| Error::Asset)
}
fn uuid(r: &mut Reader<'_>) -> Result<EntityUuid> {
    EntityUuid::try_from_bytes(r.array()?).map_err(|_| Error::Entity)
}
fn put_key(w: &mut Writer, k: Option<Key>) -> Result<()> {
    w.put_bool(k.is_some())?;
    if let Some(k) = k {
        w.put_bytes(&k)?;
    }
    Ok(())
}
fn key(r: &mut Reader<'_>) -> Result<Option<Key>> {
    Ok(r.bool()?.then(|| r.array()).transpose()?)
}

impl Event {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put_bytes(self.id.source.as_uuid().as_bytes())?;
        w.put_u32(self.id.incarnation)?;
        w.put_u32(self.id.track_index)?;
        w.put_u32(self.id.marker_index)?;
        w.put_u64(self.id.repeat_crossing_ordinal)?;
        w.put_bytes(&self.player)?;
        put_asset(w, self.timeline)?;
        match self.kind {
            Kind::Signal => w.put_u8(0)?,
            Kind::Audio(t) => {
                w.put_u8(1)?;
                put_key(w, t)?;
            }
            Kind::Camera(t) => {
                w.put_u8(2)?;
                put_key(w, t)?;
            }
            Kind::Activation(t, time, active) => {
                w.put_u8(3)?;
                w.put_bytes(&t)?;
                w.put_f64(time)?;
                w.put_bool(active)?;
            }
            Kind::Finished(time) => {
                w.put_u8(4)?;
                w.put_f64(time)?;
            }
        }
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            id: TimelineOccurrence {
                source: uuid(r)?,
                incarnation: r.u32()?,
                track_index: r.u32()?,
                marker_index: r.u32()?,
                repeat_crossing_ordinal: r.u64()?,
            },
            player: r.array()?,
            timeline: asset(r)?,
            kind: match r.u8()? {
                0 => Kind::Signal,
                1 => Kind::Audio(key(r)?),
                2 => Kind::Camera(key(r)?),
                3 => Kind::Activation(r.array()?, r.f64_finite()?, r.bool()?),
                4 => Kind::Finished(r.f64_finite()?),
                _ => return Err(Error::Invalid),
            },
        })
    }
}

impl Player {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put_bytes(self.source.as_uuid().as_bytes())?;
        put_asset(w, self.timeline)?;
        w.put_u32(self.incarnation)?;
        w.put_f32_finite(self.time_secs)?;
        w.put_f32_finite(self.speed)?;
        w.put_u8(self.state as u8)?;
        w.put_u8(self.loop_mode as u8)?;
        w.put_bool(self.sampling)?;
        w.put_bool(self.fixed.is_some())?;
        if let Some(c) = self.fixed {
            w.put_u64(c.nanos)?;
            w.put_u64(c.step)?;
            w.put_u32(c.remainder)?;
            w.put_u32(c.denominator)?;
            w.put_bool(c.remainder_negative)?;
            w.put_bool(c.forward)?;
            w.put_u64(c.repeats)?;
        }
        w.put_bool(self.rate.is_some())?;
        if let Some((n, d)) = self.rate {
            w.put_i32(n)?;
            w.put_u32(d)?;
        }
        put_map(w, &self.ordinals, |w, &(t, m), &next| {
            w.put_u32(t)?;
            w.put_u32(m)?;
            w.put_u64(next)?;
            Ok(())
        })?;
        w.put_bool(self.revision.is_some())?;
        if let Some(id) = self.revision {
            put_asset(w, id)?;
        }
        w.put_bool(self.cursor.is_some())?;
        if let Some(c) = self.cursor {
            w.put_f64(c.time)?;
            w.put_bool(c.ping_forward)?;
            w.put_f64(c.correction)?;
        }
        w.put_bool(self.seek.is_some())?;
        if let Some(s) = self.seek {
            w.put_f64(s.time)?;
            w.put_bool(s.fire_events)?;
        }
        put_error(w, self.error.as_ref())?;
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        use TimelineLoopMode as Mode;
        use TimelinePlaybackState as State;
        Ok(Self {
            source: uuid(r)?,
            timeline: asset(r)?,
            incarnation: r.u32()?,
            time_secs: r.f32_finite()?,
            speed: r.f32_finite()?,
            state: match r.u8()? {
                0 => State::Stopped,
                1 => State::Playing,
                2 => State::Paused,
                3 => State::Finished,
                _ => return Err(Error::Invalid),
            },
            loop_mode: match r.u8()? {
                0 => Mode::Once,
                1 => Mode::Loop,
                2 => Mode::PingPong,
                _ => return Err(Error::Invalid),
            },
            sampling: r.bool()?,
            fixed: if r.bool()? {
                Some(FixedTimelineCursor {
                    nanos: r.u64()?,
                    step: r.u64()?,
                    remainder: r.u32()?,
                    denominator: r.u32()?,
                    remainder_negative: r.bool()?,
                    forward: r.bool()?,
                    repeats: r.u64()?,
                })
            } else {
                None
            },
            rate: if r.bool()? {
                Some((r.i32()?, r.u32()?))
            } else {
                None
            },
            ordinals: map(r, 16, |r| Ok(((r.u32()?, r.u32()?), r.u64()?)))?,
            revision: r.bool()?.then(|| asset(r)).transpose()?,
            cursor: if r.bool()? {
                Some(Cursor {
                    time: r.f64_finite()?,
                    ping_forward: r.bool()?,
                    correction: r.f64_finite()?,
                })
            } else {
                None
            },
            seek: if r.bool()? {
                Some(Seek {
                    time: r.f64_finite()?,
                    fire_events: r.bool()?,
                })
            } else {
                None
            },
            error: read_error(r)?,
        })
    }
}

impl Bindings {
    fn write(&self, w: &mut Writer) -> Result<()> {
        put_map(w, &self.entities, |w, id, key| {
            w.put_bytes(id.as_uuid().as_bytes())?;
            w.put_bytes(key)?;
            Ok(())
        })?;
        put_map(w, &self.named, |w, name, key| {
            w.put_str_u32(name, MAX_TEXT_BYTES)?;
            w.put_bytes(key)?;
            Ok(())
        })?;
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            entities: map(r, 33, |r| Ok((uuid(r)?, r.array()?)))?,
            named: map(r, 21, |r| {
                Ok((r.str_u32(MAX_TEXT_BYTES)?.to_owned(), r.array()?))
            })?,
        })
    }
}

// Strict playback records typed simulation errors. Asset loader and clip construction
// errors cannot arise in the immutable strict catalog.
fn put_error(w: &mut Writer, error: Option<&TimelinePlaybackError>) -> Result<()> {
    use TimelinePlaybackError as E;
    let Some(e) = error else {
        w.put_u8(0)?;
        return Ok(());
    };
    match e {
        E::NonFiniteClock => w.put_u8(1)?,
        E::FixedClockOverflow => w.put_u8(2)?,
        E::CollapsedDuration => w.put_u8(3)?,
        E::CollapsedTrack { track } => {
            w.put_u8(4)?;
            w.put_len_u32(*track)?;
        }
        E::NonFixedClock => w.put_u8(5)?,
        E::UncoveredProperty { track } => {
            w.put_u8(6)?;
            w.put_len_u32(*track)?;
        }
        E::MissingIdentity => w.put_u8(7)?,
        E::MissingTimeline => w.put_u8(8)?,
        E::MissingTarget(t) => {
            w.put_u8(9)?;
            match t {
                TimelineTarget::SelfEntity => w.put_u8(0)?,
                TimelineTarget::EntityUuid(id) => {
                    w.put_u8(1)?;
                    w.put_bytes(id.as_uuid().as_bytes())?;
                }
                TimelineTarget::Named(name) => {
                    w.put_u8(2)?;
                    w.put_str_u32(name, MAX_TEXT_BYTES)?;
                }
            }
        }
        E::CrossingLimit => w.put_u8(10)?,
        E::MessageByteLimit => w.put_u8(11)?,
        E::PoseRejected => w.put_u8(12)?,
        E::PropertyWrite(message) => {
            w.put_u8(13)?;
            w.put_str_u32(message, MAX_BYTES)?;
        }
        E::Clip(_) | E::Asset(_) => return Err(Error::NotStrict),
    }
    Ok(())
}
fn read_error(r: &mut Reader<'_>) -> Result<Option<TimelinePlaybackError>> {
    use TimelinePlaybackError as E;
    let track = |r: &mut Reader<'_>| -> Result<usize> {
        let index = r.u32()? as usize;
        check(index < MAX_TIMELINE_TRACKS)?;
        Ok(index)
    };
    Ok(Some(match r.u8()? {
        0 => return Ok(None),
        1 => E::NonFiniteClock,
        2 => E::FixedClockOverflow,
        3 => E::CollapsedDuration,
        4 => E::CollapsedTrack { track: track(r)? },
        5 => E::NonFixedClock,
        6 => E::UncoveredProperty { track: track(r)? },
        7 => E::MissingIdentity,
        8 => E::MissingTimeline,
        9 => E::MissingTarget(match r.u8()? {
            0 => TimelineTarget::SelfEntity,
            1 => TimelineTarget::EntityUuid(uuid(r)?),
            2 => TimelineTarget::Named(r.str_u32(MAX_TEXT_BYTES)?.to_owned()),
            _ => return Err(Error::Invalid),
        }),
        10 => E::CrossingLimit,
        11 => E::MessageByteLimit,
        12 => E::PoseRejected,
        13 => E::PropertyWrite(r.str_u32(MAX_BYTES)?.to_owned()),
        _ => return Err(Error::Invalid),
    }))
}
