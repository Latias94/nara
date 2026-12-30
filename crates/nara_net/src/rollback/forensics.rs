//! Local rollback diagnostics for comparing confirmed ticks across peers or replay runs.

use super::StepTick;
use crate::{NetError, input::NetworkInput};
use reelback_core::{BeforeFrame, CheckpointAnchor, ChecksumBasis, CompletedTick, DesyncReport};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::RangeInclusive,
};

type Hash = [u8; 32];

/// Exact identity of a leaf within its encoder. Registration kinds distinguish keys shared
/// by, for example, a game digest and a resource registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SubsystemRawKey {
    Builtin(&'static str),
    Participant(&'static str),
    FixedPlugin(&'static str),
    Registration {
        kind: &'static str,
        key: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestLeaf {
    pub subsystem: &'static str,
    pub raw_key: SubsystemRawKey,
    pub digest: Hash,
}

impl DigestLeaf {
    pub(super) fn participant(id: &'static str, digest: Hash) -> Self {
        Self {
            subsystem: match id {
                "navigation-2d" | "navigation-3d" => "nav",
                "physics-2d" | "physics-3d" | "baryx-2d" | "baryx-3d" => "physics",
                _ => plugin_subsystem(id),
            },
            raw_key: SubsystemRawKey::Participant(id),
            digest,
        }
    }

    pub(super) fn fixed_plugin(key: &'static str, bytes: &[u8]) -> Self {
        Self {
            subsystem: plugin_subsystem(key),
            raw_key: SubsystemRawKey::FixedPlugin(key),
            digest: *blake3::hash(bytes).as_bytes(),
        }
    }

    pub(super) fn registration(kind: &'static str, key: &'static str, digest: Hash) -> Self {
        Self {
            subsystem: match kind {
                "navigation" => "nav",
                "physics-event" => "physics",
                _ => "game",
            },
            raw_key: SubsystemRawKey::Registration { kind, key },
            digest,
        }
    }

    fn builtin(subsystem: &'static str, digest: Hash) -> Self {
        Self {
            subsystem,
            raw_key: SubsystemRawKey::Builtin(subsystem),
            digest,
        }
    }
}

fn plugin_subsystem(key: &str) -> &'static str {
    match key
        .strip_prefix("nara.")
        .and_then(|key| key.split_once('.'))
        .map(|(family, _)| family)
    {
        Some("ai") => "ai",
        Some("timeline") => "timeline",
        Some("despawn-after") => "ecs/spatial",
        Some("nav") => "nav",
        Some("physics") => "physics",
        Some(
            "physics-disable-policy-2d"
            | "compound-collider-2d"
            | "joint-motor-2d"
            | "character-posture"
            | "character-push",
        ) => "physics",
        Some("audio") => "audio",
        Some(
            "clip" | "graph" | "retarget" | "retarget-clock" | "sprite-animator" | "tweens"
            | "tween-sequence",
        ) => "animation",
        Some("narrative") => "narrative",
        _ => "game",
    }
}

/// Independently hashed domains of one canonical rollback digest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubsystemDigestBreakdown {
    pub root: Hash,
    pub clock_input: Hash,
    pub ecs_spatial: Hash,
    pub physics: Option<Hash>,
    pub participants: Vec<DigestLeaf>,
    pub fixed_plugins: Vec<DigestLeaf>,
    pub registrations: Vec<DigestLeaf>,
}

impl SubsystemDigestBreakdown {
    pub fn leaves(&self) -> impl Iterator<Item = DigestLeaf> + '_ {
        [
            DigestLeaf::builtin("clock/input", self.clock_input),
            DigestLeaf::builtin("ecs/spatial", self.ecs_spatial),
        ]
        .into_iter()
        .chain(
            self.physics
                .map(|digest| DigestLeaf::builtin("physics", digest)),
        )
        .chain(self.participants.iter().copied())
        .chain(self.fixed_plugins.iter().copied())
        .chain(self.registrations.iter().copied())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForensicsConfig {
    /// Latest installed ticks to retain, including unconfirmed ticks. Zero disables storage.
    pub max_ticks: usize,
    /// Shared budget for retained wire bytes. Full per-seat input hashes remain available.
    pub max_input_bytes_per_tick: usize,
    /// Sample when the completed tick is a multiple of this interval. Zero is treated as one.
    pub digest_interval: u64,
    pub context_radius: usize,
}

impl Default for ForensicsConfig {
    fn default() -> Self {
        Self {
            max_ticks: 36_256,
            max_input_bytes_per_tick: 4_096,
            digest_interval: 1,
            context_radius: 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForensicsEpoch {
    pub basis: ChecksumBasis,
    pub anchor: Option<CheckpointAnchor>,
}

/// One Reelback player slot's quantized wire input. The full digest and length let comparisons
/// include bytes beyond the retained payload budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForensicSeatInput {
    pub seat: usize,
    pub bytes: Box<[u8]>,
    pub encoded_len: Option<usize>,
    pub digest: Option<Hash>,
}

impl ForensicSeatInput {
    fn capture(seat: usize, encoded: Option<&[u8]>, budget: &mut usize) -> Self {
        let retained = encoded.unwrap_or_default();
        let retained = &retained[..retained.len().min(*budget)];
        *budget -= retained.len();
        Self {
            seat,
            bytes: retained.into(),
            encoded_len: encoded.map(<[u8]>::len),
            digest: encoded.map(|bytes| *blake3::hash(bytes).as_bytes()),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.digest.is_some()
            && self.digest == other.digest
            && self.encoded_len == other.encoded_len
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Prefix {
    hash: Hash,
    samples: u64,
}

impl Prefix {
    fn append(mut self, tick: CompletedTick, digest: Hash) -> Self {
        // Bind each BLAKE3 contribution to its absolute tick. XOR lets two recordings with
        // different retention or start points subtract the history before their common range.
        let mut hasher = blake3::Hasher::new();
        hasher.update(&tick.get().to_le_bytes());
        hasher.update(&digest);
        for (byte, contribution) in self.hash.iter_mut().zip(hasher.finalize().as_bytes()) {
            *byte ^= contribution;
        }
        self.samples += 1;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForensicsRecord {
    pub epoch: ForensicsEpoch,
    pub tick: StepTick,
    pub inputs: Vec<ForensicSeatInput>,
    /// Absent for unsampled ticks or when the diagnostic encoding failed.
    pub digest: Option<SubsystemDigestBreakdown>,
    prefix: Prefix,
}

impl ForensicsRecord {
    /// Cumulative hash of sampled roots on this branch. For a settled prefix, read records
    /// at or below the recorder's settled horizon.
    pub fn cumulative_prefix(&self) -> Hash {
        self.prefix.hash
    }
}

/// Bounded history of the last successfully installed simulation branch. Confirmed comparison
/// uses only ticks at or before the settled horizon.
#[derive(Debug, Clone)]
pub struct DesyncForensicsRecorder {
    config: ForensicsConfig,
    epoch: Option<ForensicsEpoch>,
    origin: Option<CompletedTick>,
    before_front: Prefix,
    records: VecDeque<ForensicsRecord>,
    settled_through: Option<CompletedTick>,
}

impl DesyncForensicsRecorder {
    pub fn new(config: ForensicsConfig) -> Self {
        Self {
            config,
            epoch: None,
            origin: None,
            before_front: Prefix::default(),
            records: VecDeque::new(),
            settled_through: None,
        }
    }

    pub fn config(&self) -> ForensicsConfig {
        self.config
    }

    pub fn epoch(&self) -> Option<ForensicsEpoch> {
        self.epoch
    }

    pub fn settled_through(&self) -> Option<CompletedTick> {
        self.settled_through
    }

    pub fn records(&self) -> impl ExactSizeIterator<Item = &ForensicsRecord> + DoubleEndedIterator {
        self.records.iter()
    }

    pub fn get(&self, tick: CompletedTick) -> Option<&ForensicsRecord> {
        self.records.get(self.index(tick)?)
    }

    /// Appends an already settled tick, for example when building a recorder from a replay trace.
    /// Provide each player's encoded input in player order, including empty inputs.
    pub fn record_settled(
        &mut self,
        epoch: ForensicsEpoch,
        tick: StepTick,
        inputs: &[&[u8]],
        digest: Option<SubsystemDigestBreakdown>,
    ) -> Result<(), NetError> {
        if epoch
            .anchor
            .is_some_and(|anchor| anchor.basis != epoch.basis)
            || tick.completed_tick.get() < epoch.basis.origin_frame.get()
            || crate::timeline::settled_to_nara_tick(tick.completed_tick)? != tick.nara_tick
            || self.epoch == Some(epoch)
                && self
                    .settled_through
                    .is_some_and(|t| t >= tick.completed_tick)
        {
            return Err(NetError::InvalidConfig("invalid settled forensic tick"));
        }
        self.set_epoch(epoch);
        let mut budget = self.config.max_input_bytes_per_tick;
        let inputs = inputs
            .iter()
            .enumerate()
            .map(|(seat, bytes)| ForensicSeatInput::capture(seat, Some(bytes), &mut budget))
            .collect();
        let digest = digest.filter(|_| self.samples(tick.completed_tick));
        self.append(tick, inputs, digest);
        self.settle(Some(tick.completed_tick));
        Ok(())
    }

    pub(super) fn set_epoch(&mut self, epoch: ForensicsEpoch) {
        if self.epoch != Some(epoch) {
            self.clear_history();
            self.epoch = Some(epoch);
            self.settled_through = None;
        }
    }

    pub(crate) fn settle(&mut self, through: Option<CompletedTick>) {
        self.settled_through = self.settled_through.max(through);
    }

    pub(super) fn samples(&self, tick: CompletedTick) -> bool {
        tick.get()
            .is_multiple_of(self.config.digest_interval.max(1))
    }

    pub(super) fn capture_inputs<I: NetworkInput>(
        &self,
        inputs: &[I],
        scratch: &mut Vec<u8>,
    ) -> Vec<ForensicSeatInput> {
        let mut budget = self.config.max_input_bytes_per_tick;
        inputs
            .iter()
            .enumerate()
            .map(|(seat, input)| {
                scratch.clear();
                let encoded = I::encode_input(input, scratch)
                    .ok()
                    .map(|()| scratch.as_slice());
                ForensicSeatInput::capture(seat, encoded, &mut budget)
            })
            .collect()
    }

    pub(super) fn replace_from(&mut self, frame: BeforeFrame) {
        self.settled_through = self.settled_through.and_then(|settled| {
            frame
                .checked_sub(1)
                .map(|prior| settled.min(prior.after_step()))
        });
        let tick = frame.after_step();
        if self
            .records
            .front()
            .is_some_and(|record| tick < record.tick.completed_tick)
        {
            self.clear_history();
        } else if let Some(index) = self.index(tick) {
            self.records.truncate(index);
        }
    }

    pub(super) fn append(
        &mut self,
        tick: StepTick,
        inputs: Vec<ForensicSeatInput>,
        digest: Option<SubsystemDigestBreakdown>,
    ) {
        if self.config.max_ticks == 0 {
            return;
        }
        if self.records.back().is_some_and(|prior| {
            prior.tick.completed_tick.next_before() != Some(BeforeFrame(tick.completed_tick.get()))
        }) {
            self.clear_history();
        }
        self.origin.get_or_insert(tick.completed_tick);
        let mut prefix = self
            .records
            .back()
            .map_or(self.before_front, |record| record.prefix);
        if let Some(digest) = &digest {
            prefix = prefix.append(tick.completed_tick, digest.root);
        }
        if self.records.len() == self.config.max_ticks {
            self.before_front = self.records.pop_front().expect("full recording").prefix;
        }
        self.records.push_back(ForensicsRecord {
            epoch: self.epoch.expect("recording epoch"),
            tick,
            inputs,
            digest,
            prefix,
        });
    }

    fn clear_history(&mut self) {
        self.records.clear();
        self.origin = None;
        self.before_front = Prefix::default();
    }

    fn index(&self, tick: CompletedTick) -> Option<usize> {
        usize::try_from(
            tick.get()
                .checked_sub(self.records.front()?.tick.completed_tick.get())?,
        )
        .ok()
    }

    fn prefix_before(&self, tick: CompletedTick) -> Prefix {
        let index = self.index(tick).expect("tick within recording");
        index
            .checked_sub(1)
            .map_or(self.before_front, |i| self.records[i].prefix)
    }

    fn settled_range(&self) -> Option<(CompletedTick, CompletedTick)> {
        let first = self.records.front()?.tick.completed_tick;
        let last = self
            .records
            .back()?
            .tick
            .completed_tick
            .min(self.settled_through?);
        (first <= last).then_some((first, last))
    }

    fn context(&self, tick: CompletedTick) -> Vec<ForensicsRecord> {
        let (first, last) = self.settled_range().expect("divergent tick is settled");
        let radius = self.config.context_radius as u64;
        let start = first.max(CompletedTick(tick.get().saturating_sub(radius)));
        let end = last.min(CompletedTick(tick.get().saturating_add(radius)));
        let start = self.index(start).expect("context start is retained");
        let end = self.index(end).expect("context end is retained");
        self.records.range(start..=end).cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DivergenceStatus {
    /// Every sampled root in the common settled range matched.
    Matched,
    /// The first divergent root has full tick coverage leading up to it.
    Diverged,
    /// A mismatch or loss of coverage is bounded by this range.
    EvictedOrIntervalGap {
        narrowest_range: RangeInclusive<CompletedTick>,
    },
    BasisMismatch,
    InsufficientOverlap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubsystemLeafDiff {
    pub subsystem: &'static str,
    pub raw_key: SubsystemRawKey,
    pub local: Option<Hash>,
    pub remote: Option<Hash>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatInputDiff {
    pub seat: usize,
    pub matched: bool,
    pub local: Option<ForensicSeatInput>,
    pub remote: Option<ForensicSeatInput>,
}

#[derive(Debug, Clone)]
pub struct DesyncForensicsReport {
    pub status: DivergenceStatus,
    pub compared_range: Option<RangeInclusive<CompletedTick>>,
    pub first_divergent_tick: Option<CompletedTick>,
    pub first_divergent_nara_tick: Option<u64>,
    pub last_matching_tick: Option<CompletedTick>,
    pub differing_leaves: Vec<SubsystemLeafDiff>,
    /// True when all inputs at an exact divergence were available and equal, including truncation.
    pub inputs_matched: bool,
    pub inputs: Vec<SeatInputDiff>,
    pub local_context: Vec<ForensicsRecord>,
    pub remote_context: Vec<ForensicsRecord>,
}

impl DesyncForensicsReport {
    pub fn compare(local: &DesyncForensicsRecorder, remote: &DesyncForensicsRecorder) -> Self {
        Self::compare_through(local, remote, None)
    }

    /// Restricts comparison to the horizon of a Reelback desync notice on this basis.
    pub fn compare_notice(
        local: &DesyncForensicsRecorder,
        remote: &DesyncForensicsRecorder,
        notice: &DesyncReport,
    ) -> Self {
        if [local.epoch, remote.epoch]
            .into_iter()
            .flatten()
            .any(|epoch| epoch.basis.token != notice.basis_token)
        {
            return Self::empty(DivergenceStatus::BasisMismatch);
        }
        let mut report = Self::compare_through(local, remote, Some(notice.detected_tick));
        if matches!(report.status, DivergenceStatus::Matched) {
            let epoch_first = local
                .epoch
                .expect("matched epoch")
                .basis
                .origin_frame
                .after_step();
            let cadence = local.config.digest_interval.max(1);
            let full_origin =
                local.origin == Some(epoch_first) && remote.origin == Some(epoch_first);
            if !(full_origin
                && cadence == 1
                && report.last_matching_tick == Some(notice.detected_tick))
            {
                let lower = if full_origin {
                    report
                        .last_matching_tick
                        .map_or(epoch_first, |last| CompletedTick(last.get() + 1))
                        .min(notice.detected_tick)
                } else {
                    epoch_first
                };
                let upper = notice
                    .first_divergent_tick
                    .filter(|&tick| tick >= lower && tick <= notice.detected_tick)
                    .unwrap_or(notice.detected_tick);
                report.gap(lower, upper);
            }
        }
        report
    }

    fn empty(status: DivergenceStatus) -> Self {
        Self {
            status,
            compared_range: None,
            first_divergent_tick: None,
            first_divergent_nara_tick: None,
            last_matching_tick: None,
            differing_leaves: Vec::new(),
            inputs_matched: false,
            inputs: Vec::new(),
            local_context: Vec::new(),
            remote_context: Vec::new(),
        }
    }

    fn compare_through(
        local: &DesyncForensicsRecorder,
        remote: &DesyncForensicsRecorder,
        through: Option<CompletedTick>,
    ) -> Self {
        let mut report = Self::empty(DivergenceStatus::InsufficientOverlap);
        if let (Some(local_epoch), Some(remote_epoch)) = (local.epoch, remote.epoch)
            && local_epoch != remote_epoch
        {
            report.status = DivergenceStatus::BasisMismatch;
            return report;
        }
        let (Some((local_first, local_last)), Some((remote_first, remote_last))) =
            (local.settled_range(), remote.settled_range())
        else {
            return report;
        };
        let start = local_first.max(remote_first);
        let end = local_last
            .min(remote_last)
            .min(through.unwrap_or(local_last));
        if start > end {
            return report;
        }
        report.compared_range = Some(start..=end);
        let cadence = local.config.digest_interval.max(1);
        if cadence != remote.config.digest_interval.max(1) {
            report.gap(start, end);
            return report;
        }
        let a = local.prefix_before(start);
        let b = remote.prefix_before(start);
        if let Some(origin) = local
            .origin
            .filter(|&origin| Some(origin) == remote.origin && origin < start)
        {
            let prior = CompletedTick(start.get() - 1);
            let expected = sample_count(origin, prior, cadence);
            if a != b || a.samples != expected {
                report.gap(origin, last_sample(prior, origin, cadence).unwrap_or(prior));
                return report;
            }
            report.last_matching_tick = last_sample(prior, origin, cadence);
        }
        // Each probe takes two ring lookups and one prefix comparison, even after eviction.
        let matches_through = |tick: CompletedTick| {
            let x = local.get(tick).expect("aligned local tick").prefix;
            let y = remote.get(tick).expect("aligned remote tick").prefix;
            let expected = sample_count(start, tick, cadence);
            x.samples - a.samples == expected
                && y.samples - b.samples == expected
                && (0..x.hash.len()).all(|i| x.hash[i] ^ a.hash[i] == y.hash[i] ^ b.hash[i])
        };
        if matches_through(end) {
            if let Some(last) = last_sample(end, start, cadence) {
                report.status = DivergenceStatus::Matched;
                report.last_matching_tick = Some(last);
            } else {
                report.gap(start, end);
            }
            return report;
        }
        let mut lo = start.get();
        let mut hi = end.get();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if matches_through(CompletedTick(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let tick = CompletedTick(lo);
        if tick > start {
            report.last_matching_tick =
                last_sample(CompletedTick(lo - 1), start, cadence).or(report.last_matching_tick);
        }
        let epoch_first = local
            .epoch
            .expect("aligned epoch")
            .basis
            .origin_frame
            .after_step();
        let first_possible = report
            .last_matching_tick
            .map_or(epoch_first, |last| CompletedTick(last.get() + 1));
        let local_record = local.get(tick).expect("aligned divergent tick");
        let remote_record = remote.get(tick).expect("aligned divergent tick");
        if let (Some(x), Some(y)) = (&local_record.digest, &remote_record.digest) {
            if first_possible < tick {
                report.gap(first_possible, tick);
            } else {
                report.status = DivergenceStatus::Diverged;
                report.first_divergent_tick = Some(tick);
                report.first_divergent_nara_tick = Some(local_record.tick.nara_tick);
                report.differing_leaves = differing_leaves(x, y);
                report.inputs = compare_inputs(&local_record.inputs, &remote_record.inputs);
                report.inputs_matched = report.inputs.iter().all(|input| input.matched);
                report.local_context = local.context(tick);
                report.remote_context = remote.context(tick);
            }
        } else {
            report.gap(first_possible, tick);
        }
        report
    }

    fn gap(&mut self, first: CompletedTick, last: CompletedTick) {
        self.status = DivergenceStatus::EvictedOrIntervalGap {
            narrowest_range: first..=last,
        };
    }
}

fn sample_count(first: CompletedTick, last: CompletedTick, cadence: u64) -> u64 {
    last.get() / cadence - first.get() / cadence + u64::from(first.get().is_multiple_of(cadence))
}

fn last_sample(tick: CompletedTick, first: CompletedTick, cadence: u64) -> Option<CompletedTick> {
    let last = CompletedTick(tick.get() - tick.get() % cadence);
    (last >= first).then_some(last)
}

fn differing_leaves(
    local: &SubsystemDigestBreakdown,
    remote: &SubsystemDigestBreakdown,
) -> Vec<SubsystemLeafDiff> {
    let mut leaves = BTreeMap::<_, (Option<Hash>, Option<Hash>)>::new();
    for leaf in local.leaves() {
        leaves.entry((leaf.subsystem, leaf.raw_key)).or_default().0 = Some(leaf.digest);
    }
    for leaf in remote.leaves() {
        leaves.entry((leaf.subsystem, leaf.raw_key)).or_default().1 = Some(leaf.digest);
    }
    leaves
        .into_iter()
        .filter_map(|((subsystem, raw_key), (local, remote))| {
            (local != remote).then_some(SubsystemLeafDiff {
                subsystem,
                raw_key,
                local,
                remote,
            })
        })
        .collect()
}

fn compare_inputs(local: &[ForensicSeatInput], remote: &[ForensicSeatInput]) -> Vec<SeatInputDiff> {
    (0..local.len().max(remote.len()))
        .map(|seat| {
            let x = local.get(seat);
            let y = remote.get(seat);
            SeatInputDiff {
                seat,
                matched: x.zip(y).is_some_and(|(x, y)| x.matches(y)),
                local: x.cloned(),
                remote: y.cloned(),
            }
        })
        .collect()
}
