use std::collections::BTreeMap;

use crate::{
    BusEffectConfig, DistortionKind, EqBandKind, FilterMode, LookaheadLimiterSettings,
    MAX_AUDIO_BUSES, MAX_EFFECTS_PER_BUS, MAX_SEND_TRACKS, ReverbSendConfig,
};

use super::{
    AudioBusDef, AudioBusSnapshot, AudioMixAsset, AudioMixError, AudioMixSnapshot, AudioMixSource,
    BusDuckingDef, BusEffectSnapshot, MAX_AUDIO_MIX_COOKED_BYTES, MAX_NAME_BYTES, MAX_SNAPSHOTS,
    ReverbSendDef, VERSION, check_bytes, check_count,
};

use super::definitions::*;
use crate::MasteringProfile;
const MAGIC: &[u8; 4] = b"NAMX";

impl AudioMixAsset {
    /// Writes NAMX v1. Numbers, collection counts and UTF-8 byte lengths are little-endian.
    /// The master is followed by sends, buses and snapshots. Named collections are sorted by
    /// key. Inserts retain their signal order and use explicit one-byte variant tags.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, AudioMixError> {
        let source = self.source();
        let mut out = Encoder(MAGIC.to_vec());
        out.u16(VERSION);
        out.f32(source.master.volume);
        out.optional(source.master.profile, |o, p| match p {
            MasteringProfile::ProductionSafe => o.byte(0),
            MasteringProfile::LowLatency => o.byte(1),
            MasteringProfile::Measurement => o.byte(2),
            MasteringProfile::Custom(l) => {
                o.byte(3);
                o.limiter(l);
            }
        });
        out.effects(&source.master.effects);
        out.list(&source.reverb_sends, Encoder::send);
        out.list(&source.buses, Encoder::bus);
        out.list(&source.auxes, |o, a| {
            o.name(&a.name);
            o.name(&a.output);
            o.f32(a.volume);
            o.effects(&a.effects);
        });
        out.list(&source.sends, |o, s| {
            o.name(&s.source);
            o.name(&s.target_aux);
            o.byte(s.tap as u8);
            o.f32(s.gain);
        });
        out.list(&source.sidechains, |o, s| {
            o.name(&s.detector);
            o.name(&s.target);
            o.floats(&[s.threshold_db, s.reduction_db, s.attack_ms, s.release_ms]);
        });
        out.list(&source.groups, |o, g| {
            o.name(&g.name);
            o.u16(g.voice_limit);
            o.list(&g.buses, |o, n| o.name(n));
        });
        out.optional(source.music.as_ref(), Encoder::music);
        out.map(&source.snapshots, |out, name, snapshot| {
            out.name(name);
            out.snapshot(snapshot);
        });
        check_bytes(out.0.len(), MAX_AUDIO_MIX_COOKED_BYTES)?;
        Ok(out.0)
    }

    /// Reads canonical NAMX v1, validating all counts, discriminants, parameters and references.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, AudioMixError> {
        check_bytes(bytes.len(), MAX_AUDIO_MIX_COOKED_BYTES)?;
        let mut input = Decoder(bytes);
        if input.take::<4>()? != MAGIC {
            return Err(AudioMixError::InvalidCooked("incorrect magic"));
        }
        let version = input.u16()?;
        if version != VERSION {
            return Err(AudioMixError::UnsupportedVersion(version));
        }
        let source = AudioMixSource {
            version,
            master: MasterDef {
                volume: input.f32()?,
                profile: input.optional(|d| {
                    Ok(match d.byte()? {
                        0 => MasteringProfile::ProductionSafe,
                        1 => MasteringProfile::LowLatency,
                        2 => MasteringProfile::Measurement,
                        3 => MasteringProfile::Custom(d.limiter()?),
                        _ => return Err(AudioMixError::InvalidCooked("master profile")),
                    })
                })?,
                effects: input.effects()?,
            },
            reverb_sends: input.list("send tracks", MAX_SEND_TRACKS, Decoder::send)?,
            buses: input.list("buses", MAX_AUDIO_BUSES, Decoder::bus)?,
            auxes: input.list("auxes", 8, |d| {
                Ok(AudioAuxDef {
                    name: d.name()?,
                    output: d.name()?,
                    volume: d.f32()?,
                    effects: d.effects()?,
                })
            })?,
            sends: input.list("sends", 256, |d| {
                Ok(AudioSendDef {
                    source: d.name()?,
                    target_aux: d.name()?,
                    tap: match d.byte()? {
                        0 => SendTapPoint::PreFader,
                        1 => SendTapPoint::PostFader,
                        2 => SendTapPoint::PostPathGain,
                        _ => return Err(AudioMixError::InvalidCooked("send tap")),
                    },
                    gain: d.f32()?,
                })
            })?,
            sidechains: input.list("sidechains", 128, |d| {
                Ok(SidechainDef {
                    detector: d.name()?,
                    target: d.name()?,
                    threshold_db: d.f32()?,
                    reduction_db: d.f32()?,
                    attack_ms: d.f32()?,
                    release_ms: d.f32()?,
                })
            })?,
            groups: input.list("groups", 128, |d| {
                Ok(ConcurrencyGroupDef {
                    name: d.name()?,
                    voice_limit: d.u16()?,
                    buses: d.list("group buses", 128, Decoder::name)?,
                })
            })?,
            music: input.optional(Decoder::music)?,
            snapshots: input.map("snapshots", MAX_SNAPSHOTS, Decoder::name, Decoder::snapshot)?,
        };
        if !input.0.is_empty() {
            return Err(AudioMixError::InvalidCooked("trailing bytes"));
        }
        if !names_in_order(&source.reverb_sends, |send| &send.name)
            || !names_in_order(&source.buses, |bus| &bus.name)
        {
            return Err(AudioMixError::InvalidCooked(
                "bus or send names are out of order",
            ));
        }
        let asset = Self::from_document(source)?;
        if asset.encode_cooked()? != bytes {
            return Err(AudioMixError::InvalidCooked("noncanonical graph"));
        }
        Ok(asset)
    }
}

fn names_in_order<T>(values: &[T], name: impl Fn(&T) -> &str) -> bool {
    values.iter().map(name).is_sorted_by(|a, b| a < b)
}

struct Encoder(Vec<u8>);

impl Encoder {
    fn byte(&mut self, value: u8) {
        self.0.push(value);
    }

    fn bool(&mut self, value: bool) {
        self.byte(u8::from(value));
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn f32(&mut self, value: f32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn floats(&mut self, values: &[f32]) {
        for &value in values {
            self.f32(value);
        }
    }

    fn name(&mut self, name: &str) {
        self.u16(name.len() as u16);
        self.0.extend_from_slice(name.as_bytes());
    }

    fn optional<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.bool(value.is_some());
        if let Some(value) = value {
            write(self, value);
        }
    }

    fn list<T>(&mut self, values: &[T], write: impl Fn(&mut Self, &T)) {
        self.u16(values.len() as u16);
        for value in values {
            write(self, value);
        }
    }

    fn map<K, V>(&mut self, values: &BTreeMap<K, V>, write: impl Fn(&mut Self, &K, &V)) {
        self.u16(values.len() as u16);
        for (key, value) in values {
            write(self, key, value);
        }
    }

    fn levels(&mut self, levels: &BTreeMap<String, f32>) {
        self.map(levels, |out, name, &level| {
            out.name(name);
            out.f32(level);
        });
    }

    fn limiter(&mut self, settings: LookaheadLimiterSettings) {
        self.floats(&[
            settings.ceiling_db,
            settings.lookahead_ms,
            settings.attack_ms,
            settings.release_ms,
        ]);
        self.bool(settings.enabled);
    }

    fn send(&mut self, send: &ReverbSendDef) {
        self.name(&send.name);
        let config = send.config;
        self.floats(&[
            config.gain,
            config.feedback,
            config.damping,
            config.stereo_width,
        ]);
        self.optional(config.pre_filter_hz, Self::f32);
    }

    fn bus(&mut self, bus: &AudioBusDef) {
        self.name(&bus.name);
        self.name(&bus.parent);
        self.optional(bus.voice_limit, Self::u16);
        self.f32(bus.volume);
        self.effects(&bus.effects);
        self.levels(&bus.send_levels);
        self.optional(bus.ducking.as_ref(), |out, ducking| {
            out.name(&ducking.trigger);
            out.floats(&[
                ducking.threshold,
                ducking.duck_gain,
                ducking.attack_ms,
                ducking.release_ms,
            ]);
        });
    }

    fn snapshot(&mut self, snapshot: &AudioMixSnapshot) {
        self.optional(snapshot.master_limiter_enabled, Self::bool);
        self.map(&snapshot.buses, |out, name, bus| {
            out.name(name);
            out.optional(bus.volume, Self::f32);
            out.optional(bus.muted, Self::bool);
            out.map(&bus.effects, |out, &index, effect| {
                out.u16(index);
                out.optional(effect.cutoff_hz, Self::f32);
                out.optional(effect.mix, Self::f32);
                out.optional(effect.bypassed, Self::bool);
            });
            out.levels(&bus.send_levels);
        });
    }

    fn effects(&mut self, effects: &[BusEffectConfig]) {
        self.list(effects, |out, &effect| match effect {
            BusEffectConfig::Filter {
                mode,
                cutoff_hz,
                resonance,
                mix,
            } => {
                out.byte(1);
                out.byte(mode as u8);
                out.floats(&[cutoff_hz, resonance, mix]);
            }
            BusEffectConfig::EqBand {
                kind,
                frequency_hz,
                gain_db,
                q,
            } => {
                out.byte(2);
                out.byte(kind as u8);
                out.floats(&[frequency_hz, gain_db, q]);
            }
            BusEffectConfig::Compressor {
                threshold_db,
                ratio,
                attack_ms,
                release_ms,
                makeup_gain_db,
                mix,
            } => {
                out.byte(3);
                out.floats(&[
                    threshold_db,
                    ratio,
                    attack_ms,
                    release_ms,
                    makeup_gain_db,
                    mix,
                ]);
            }
            BusEffectConfig::Delay {
                delay_seconds,
                feedback,
                damping_hz,
                mix,
            } => {
                out.byte(4);
                out.floats(&[delay_seconds, feedback, mix]);
                out.optional(damping_hz, Self::f32);
            }
            BusEffectConfig::Distortion {
                kind,
                drive_db,
                mix,
            } => {
                out.byte(5);
                out.byte(kind as u8);
                out.floats(&[drive_db, mix]);
            }
            BusEffectConfig::Reverb {
                feedback,
                damping,
                stereo_width,
                mix,
            } => {
                out.byte(6);
                out.floats(&[feedback, damping, stereo_width, mix]);
            }
            BusEffectConfig::LookaheadLimiter(settings) => {
                out.byte(7);
                out.limiter(settings);
            }
        });
    }
}

struct Decoder<'a>(&'a [u8]);

impl Decoder<'_> {
    fn take<const N: usize>(&mut self) -> Result<&[u8; N], AudioMixError> {
        let (head, tail) = self
            .0
            .split_first_chunk()
            .ok_or(AudioMixError::InvalidCooked("truncated field"))?;
        self.0 = tail;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, AudioMixError> {
        let &[value] = self.take()?;
        Ok(value)
    }

    fn bool(&mut self) -> Result<bool, AudioMixError> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(AudioMixError::InvalidCooked("invalid boolean")),
        }
    }

    fn u16(&mut self) -> Result<u16, AudioMixError> {
        Ok(u16::from_le_bytes(*self.take()?))
    }

    fn f32(&mut self) -> Result<f32, AudioMixError> {
        Ok(f32::from_le_bytes(*self.take()?))
    }

    fn floats<const N: usize>(&mut self) -> Result<[f32; N], AudioMixError> {
        let mut values = [0.0; N];
        for value in &mut values {
            *value = self.f32()?;
        }
        Ok(values)
    }

    fn name(&mut self) -> Result<String, AudioMixError> {
        let len = self.count("bytes per name", MAX_NAME_BYTES)?;
        let (data, tail) = self
            .0
            .split_at_checked(len)
            .ok_or(AudioMixError::InvalidCooked("truncated name"))?;
        let name = std::str::from_utf8(data)
            .map_err(|_| AudioMixError::InvalidCooked("invalid UTF-8 name"))?;
        self.0 = tail;
        Ok(name.to_owned())
    }

    fn count(&mut self, collection: &'static str, max: usize) -> Result<usize, AudioMixError> {
        let count = usize::from(self.u16()?);
        check_count(collection, count, max)?;
        if count > self.0.len() {
            return Err(AudioMixError::InvalidCooked("truncated collection"));
        }
        Ok(count)
    }

    fn optional<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, AudioMixError>,
    ) -> Result<Option<T>, AudioMixError> {
        self.bool()?.then(|| read(self)).transpose()
    }

    fn list<T>(
        &mut self,
        collection: &'static str,
        limit: usize,
        read: impl Fn(&mut Self) -> Result<T, AudioMixError>,
    ) -> Result<Vec<T>, AudioMixError> {
        let count = self.count(collection, limit)?;
        let mut values = Vec::new();
        values.try_reserve_exact(count)?;
        for _ in 0..count {
            values.push(read(self)?);
        }
        Ok(values)
    }

    fn map<K: Ord, V>(
        &mut self,
        collection: &'static str,
        limit: usize,
        key: impl Fn(&mut Self) -> Result<K, AudioMixError>,
        value: impl Fn(&mut Self) -> Result<V, AudioMixError>,
    ) -> Result<BTreeMap<K, V>, AudioMixError> {
        let count = self.count(collection, limit)?;
        let mut values = BTreeMap::new();
        for _ in 0..count {
            let next = key(self)?;
            if values
                .last_key_value()
                .is_some_and(|(previous, _)| previous >= &next)
            {
                return Err(AudioMixError::InvalidCooked("map keys are out of order"));
            }
            values.insert(next, value(self)?);
        }
        Ok(values)
    }

    fn levels(&mut self) -> Result<BTreeMap<String, f32>, AudioMixError> {
        self.map(
            "send levels per bus",
            MAX_SEND_TRACKS,
            Self::name,
            Self::f32,
        )
    }

    fn limiter(&mut self) -> Result<LookaheadLimiterSettings, AudioMixError> {
        let [ceiling_db, lookahead_ms, attack_ms, release_ms] = self.floats()?;
        Ok(LookaheadLimiterSettings {
            ceiling_db,
            lookahead_ms,
            attack_ms,
            release_ms,
            enabled: self.bool()?,
        })
    }

    fn send(&mut self) -> Result<ReverbSendDef, AudioMixError> {
        let name = self.name()?;
        let [gain, feedback, damping, stereo_width] = self.floats()?;
        let pre_filter_hz = self.optional(Self::f32)?;
        Ok(ReverbSendDef {
            name,
            config: ReverbSendConfig {
                gain,
                feedback,
                damping,
                stereo_width,
                pre_filter_hz,
            },
        })
    }

    fn bus(&mut self) -> Result<AudioBusDef, AudioMixError> {
        Ok(AudioBusDef {
            name: self.name()?,
            parent: self.name()?,
            voice_limit: self.optional(Self::u16)?,
            volume: self.f32()?,
            effects: self.effects()?,
            send_levels: self.levels()?,
            ducking: self.optional(|input| {
                let trigger = input.name()?;
                let [threshold, duck_gain, attack_ms, release_ms] = input.floats()?;
                Ok(BusDuckingDef {
                    trigger,
                    threshold,
                    duck_gain,
                    attack_ms,
                    release_ms,
                })
            })?,
        })
    }

    fn snapshot(&mut self) -> Result<AudioMixSnapshot, AudioMixError> {
        Ok(AudioMixSnapshot {
            master_limiter_enabled: self.optional(Self::bool)?,
            buses: self.map(
                "snapshot bus overrides",
                MAX_AUDIO_BUSES + 9,
                Self::name,
                |input| {
                    Ok(AudioBusSnapshot {
                        volume: input.optional(Self::f32)?,
                        muted: input.optional(Self::bool)?,
                        effects: input.map(
                            "snapshot insert overrides",
                            MAX_EFFECTS_PER_BUS,
                            Self::u16,
                            |input| {
                                Ok(BusEffectSnapshot {
                                    cutoff_hz: input.optional(Self::f32)?,
                                    mix: input.optional(Self::f32)?,
                                    bypassed: input.optional(Self::bool)?,
                                })
                            },
                        )?,
                        send_levels: input.levels()?,
                    })
                },
            )?,
        })
    }

    fn effects(&mut self) -> Result<Vec<BusEffectConfig>, AudioMixError> {
        self.list("DSP inserts per bus", MAX_EFFECTS_PER_BUS, Self::effect)
    }

    fn effect(&mut self) -> Result<BusEffectConfig, AudioMixError> {
        let effect = match self.byte()? {
            1 => {
                let mode = match self.byte()? {
                    0 => FilterMode::LowPass,
                    1 => FilterMode::BandPass,
                    2 => FilterMode::HighPass,
                    _ => return Err(AudioMixError::InvalidCooked("unknown filter mode")),
                };
                let [cutoff_hz, resonance, mix] = self.floats()?;
                BusEffectConfig::Filter {
                    mode,
                    cutoff_hz,
                    resonance,
                    mix,
                }
            }
            2 => {
                let kind = match self.byte()? {
                    0 => EqBandKind::Bell,
                    1 => EqBandKind::LowShelf,
                    2 => EqBandKind::HighShelf,
                    _ => return Err(AudioMixError::InvalidCooked("unknown EQ band kind")),
                };
                let [frequency_hz, gain_db, q] = self.floats()?;
                BusEffectConfig::EqBand {
                    kind,
                    frequency_hz,
                    gain_db,
                    q,
                }
            }
            3 => {
                let [
                    threshold_db,
                    ratio,
                    attack_ms,
                    release_ms,
                    makeup_gain_db,
                    mix,
                ] = self.floats()?;
                BusEffectConfig::Compressor {
                    threshold_db,
                    ratio,
                    attack_ms,
                    release_ms,
                    makeup_gain_db,
                    mix,
                }
            }
            4 => {
                let [delay_seconds, feedback, mix] = self.floats()?;
                BusEffectConfig::Delay {
                    delay_seconds,
                    feedback,
                    damping_hz: self.optional(Self::f32)?,
                    mix,
                }
            }
            5 => {
                let kind = match self.byte()? {
                    0 => DistortionKind::HardClip,
                    1 => DistortionKind::SoftClip,
                    _ => return Err(AudioMixError::InvalidCooked("unknown distortion kind")),
                };
                let [drive_db, mix] = self.floats()?;
                BusEffectConfig::Distortion {
                    kind,
                    drive_db,
                    mix,
                }
            }
            6 => {
                let [feedback, damping, stereo_width, mix] = self.floats()?;
                BusEffectConfig::Reverb {
                    feedback,
                    damping,
                    stereo_width,
                    mix,
                }
            }
            7 => BusEffectConfig::LookaheadLimiter(self.limiter()?),
            _ => return Err(AudioMixError::InvalidCooked("unknown DSP insert tag")),
        };
        Ok(effect)
    }
}

impl Encoder {
    fn frame(&mut self, n: u64) {
        self.0.extend(n.to_le_bytes())
    }
    fn stem(&mut self, s: &MusicStemDef) {
        self.name(&s.name);
        self.0.extend(s.clip.as_uuid().as_bytes());
        self.byte(s.mode as u8);
    }
    fn music(&mut self, m: &MusicDirectorDef) {
        self.0.extend(m.tempo.bpm_numerator.to_le_bytes());
        self.0.extend(m.tempo.bpm_denominator.to_le_bytes());
        self.u16(m.tempo.beats_per_bar);
        self.name(&m.initial_state);
        self.list(&m.stems, Self::stem);
        self.list(&m.stingers, Self::stem);
        self.list(&m.segments, |o, s| {
            o.name(&s.name);
            o.frame(s.start_frame);
            o.frame(s.end_frame);
            o.optional(s.loop_start, Self::frame);
            o.optional(s.loop_end, Self::frame);
            o.list(&s.markers, |o, m| {
                o.name(&m.name);
                o.frame(m.frame);
            });
        });
        self.list(&m.states, |o, s| {
            o.name(&s.name);
            o.name(&s.segment);
            o.map(&s.weights, |o, n, &w| {
                o.name(n);
                o.f32(w);
            });
        });
        self.list(&m.transitions, |o, t| {
            o.name(&t.from);
            o.name(&t.to);
            o.f32(t.fade_ms);
        });
    }
}
impl Decoder<'_> {
    fn frame(&mut self) -> Result<u64, AudioMixError> {
        Ok(u64::from_le_bytes(*self.take()?))
    }
    fn stem(&mut self) -> Result<MusicStemDef, AudioMixError> {
        Ok(MusicStemDef {
            name: self.name()?,
            clip: nara_core::AssetId::try_from_bytes(*self.take()?)
                .map_err(|_| AudioMixError::InvalidCooked("clip ID"))?,
            mode: match self.byte()? {
                0 => MusicSourceMode::Resident,
                1 => MusicSourceMode::Streaming,
                _ => return Err(AudioMixError::InvalidCooked("music source mode")),
            },
        })
    }
    fn music(&mut self) -> Result<MusicDirectorDef, AudioMixError> {
        Ok(MusicDirectorDef {
            tempo: TempoDef {
                bpm_numerator: u32::from_le_bytes(*self.take()?),
                bpm_denominator: u32::from_le_bytes(*self.take()?),
                beats_per_bar: self.u16()?,
            },
            initial_state: self.name()?,
            stems: self.list("stems", 32, Self::stem)?,
            stingers: self.list("stingers", 64, Self::stem)?,
            segments: self.list("segments", 128, |d| {
                Ok(MusicSegmentDef {
                    name: d.name()?,
                    start_frame: d.frame()?,
                    end_frame: d.frame()?,
                    loop_start: d.optional(Self::frame)?,
                    loop_end: d.optional(Self::frame)?,
                    markers: d.list("markers", 64, |d| {
                        Ok(MusicMarkerDef {
                            name: d.name()?,
                            frame: d.frame()?,
                        })
                    })?,
                })
            })?,
            states: self.list("states", 64, |d| {
                Ok(MusicStateDef {
                    name: d.name()?,
                    segment: d.name()?,
                    weights: d.map("weights", 32, Self::name, Self::f32)?,
                })
            })?,
            transitions: self.list("transitions", 256, |d| {
                Ok(MusicTransitionDef {
                    from: d.name()?,
                    to: d.name()?,
                    fade_ms: d.f32()?,
                })
            })?,
        })
    }
}
