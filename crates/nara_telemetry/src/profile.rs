//! Portable, submission-aligned renderer profiles. Times are integer nanoseconds.
use crate::{Measurement, SubmissionTicket, VramLedgerSnapshot};
use std::collections::{BTreeMap, VecDeque};

pub const PROFILE_SCHEMA_VERSION: u32 = 1;

#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileTicketAlignment {
    Matched,
    /// The last observed GPU ticket is diagnostic only. Its times are withheld.
    Lagging {
        ticket_delta: u64,
    },
    Pending,
    Unavailable,
}

/// One inclusive scope, in GPU recording preorder. Labels can repeat.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilePassTiming {
    pub path: Vec<(String, usize)>,
    pub name: String,
    pub parent: Option<String>,
    pub depth: u32,
    pub gpu_ns: u64,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProfileBindlessStats {
    pub admitted: u64,
    pub active_textures: u32,
    pub texture_capacity: u32,
    pub active_samplers: u32,
    pub sampler_capacity: u32,
    pub fallback_unsupported_device: u64,
    pub fallback_non_lean: u64,
    pub fallback_render_target: u64,
    pub fallback_texture_overflow: u64,
    pub fallback_sampler_overflow: u64,
}

impl ProfileBindlessStats {
    pub fn fallback_count(&self) -> u64 {
        self.fallback_unsupported_device
            .saturating_add(self.fallback_non_lean)
            .saturating_add(self.fallback_render_target)
            .saturating_add(self.fallback_texture_overflow)
            .saturating_add(self.fallback_sampler_overflow)
    }
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProfileSubmissionStats {
    pub direct_draw_calls: u64,
    pub indirect_draw_calls: u64,
    pub indirect_slot_binds: u64,
    pub native_mdi_calls: u64,
    pub pipeline_binds: u64,
    pub material_group_binds: u64,
    pub custom_group_binds: u64,
    pub mesh_page_binds: u64,
    pub draw_batches: u64,
    pub surface_upload_bytes: u64,
    pub bindless: ProfileBindlessStats,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileThreadingSnapshot {
    pub requested: String,
    pub effective: String,
    pub fallback_reason: Option<String>,
    pub parallel_encoders: u32,
    pub pipelined_depth: u32,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSnapshotV1 {
    pub schema_version: u32,
    pub label: Option<String>,
    pub cpu_ticket: SubmissionTicket,
    pub gpu_ticket: Option<SubmissionTicket>,
    pub alignment: ProfileTicketAlignment,
    pub cpu_total_ns: Measurement<u64>,
    pub gpu_total_ns: Measurement<u64>,
    pub passes: Vec<ProfilePassTiming>,
    pub submission: ProfileSubmissionStats,
    pub threading: ProfileThreadingSnapshot,
    pub vram: VramLedgerSnapshot,
}

impl ProfileSnapshotV1 {
    pub fn new(cpu_ticket: SubmissionTicket) -> Self {
        Self {
            schema_version: PROFILE_SCHEMA_VERSION,
            label: None,
            cpu_ticket,
            gpu_ticket: None,
            alignment: ProfileTicketAlignment::Pending,
            cpu_total_ns: Measurement::default(),
            gpu_total_ns: Measurement::Pending,
            passes: Vec::new(),
            submission: Default::default(),
            threading: Default::default(),
            vram: Default::default(),
        }
    }

    fn matched(&self) -> bool {
        self.alignment == ProfileTicketAlignment::Matched
            && self.gpu_ticket == Some(self.cpu_ticket)
    }

    #[cfg(feature = "chrome")]
    pub fn to_json_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }

    #[cfg(feature = "chrome")]
    pub fn from_json_str(json: &str) -> serde_json::Result<Self> {
        use serde::de::Error;
        let snapshot: Self = serde_json::from_str(json)?;
        if snapshot.schema_version != PROFILE_SCHEMA_VERSION {
            return Err(serde_json::Error::custom(
                "unsupported profile schema version",
            ));
        }
        let valid = match snapshot.alignment {
            ProfileTicketAlignment::Matched => {
                snapshot.matched() && snapshot.gpu_total_ns.value().is_some()
            }
            ProfileTicketAlignment::Lagging { ticket_delta } => {
                snapshot.gpu_ticket.is_some_and(|gpu| {
                    gpu.epoch == snapshot.cpu_ticket.epoch
                        && ticket_delta != 0
                        && snapshot.cpu_ticket.serial.checked_sub(gpu.serial) == Some(ticket_delta)
                }) && snapshot.gpu_total_ns.is_pending()
            }
            ProfileTicketAlignment::Pending => {
                snapshot.gpu_ticket.is_none() && snapshot.gpu_total_ns.is_pending()
            }
            ProfileTicketAlignment::Unavailable => {
                snapshot.gpu_ticket.is_none()
                    && !snapshot.gpu_total_ns.is_pending()
                    && snapshot.gpu_total_ns.value().is_none()
            }
        };
        if !valid || (!snapshot.matched() && !snapshot.passes.is_empty()) {
            return Err(serde_json::Error::custom(
                "inconsistent profile ticket alignment",
            ));
        }
        Ok(snapshot)
    }
}

#[derive(Debug)]
struct Entry {
    ticket: SubmissionTicket,
    cpu: Option<ProfileSnapshotV1>,
    gpu: Option<(Measurement<u64>, Vec<ProfilePassTiming>)>,
}

impl Entry {
    fn matched(&self) -> Option<ProfileSnapshotV1> {
        let (duration, passes) = self.gpu.as_ref()?;
        duration.value()?;
        let mut snapshot = self.cpu.clone()?;
        snapshot.gpu_ticket = Some(self.ticket);
        snapshot.alignment = ProfileTicketAlignment::Matched;
        snapshot.gpu_total_ns = *duration;
        snapshot.passes.clone_from(passes);
        Some(snapshot)
    }
}

/// Bounded ring in ticket order, independent of callback order. Either half may arrive first.
#[derive(Debug)]
pub struct ProfileTicketCorrelator {
    capacity: usize,
    entries: VecDeque<Entry>,
}

impl Default for ProfileTicketCorrelator {
    fn default() -> Self {
        Self::new(16)
    }
}

impl ProfileTicketCorrelator {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: VecDeque::new(),
        }
    }

    // Appending a new submission normally just rotates the ring. Late readbacks
    // for evicted tickets cannot displace newer CPU records.
    fn entry(&mut self, ticket: SubmissionTicket) -> Option<&mut Entry> {
        let mut index = match self.entries.binary_search_by_key(&ticket, |e| e.ticket) {
            Ok(index) => return self.entries.get_mut(index),
            Err(index) => index,
        };
        if self.entries.len() == self.capacity {
            index = index.checked_sub(1)?;
            self.entries.pop_front();
        }
        self.entries.insert(
            index,
            Entry {
                ticket,
                cpu: None,
                gpu: None,
            },
        );
        self.entries.get_mut(index)
    }

    /// Reject conflicting identities or evicted tickets. Ignore embedded GPU data,
    /// as only an explicitly ticketed readback can complete a frame.
    pub fn record_cpu(&mut self, ticket: SubmissionTicket, mut cpu: ProfileSnapshotV1) -> bool {
        if cpu.cpu_ticket != ticket {
            return false;
        }
        let Some(entry) = self.entry(ticket) else {
            return false;
        };
        cpu.gpu_ticket = None;
        cpu.passes.clear();
        if cpu.gpu_total_ns.value().is_some() {
            cpu.gpu_total_ns = Measurement::Pending;
        }
        cpu.alignment = if cpu.gpu_total_ns.is_pending() {
            ProfileTicketAlignment::Pending
        } else {
            ProfileTicketAlignment::Unavailable
        };
        entry.cpu = Some(cpu);
        true
    }

    pub fn record_gpu(
        &mut self,
        ticket: SubmissionTicket,
        gpu_total_ns: u64,
        passes: Vec<ProfilePassTiming>,
    ) {
        self.record_gpu_status(ticket, Measurement::Measured(gpu_total_ns), passes);
    }

    pub fn record_gpu_status(
        &mut self,
        ticket: SubmissionTicket,
        status: Measurement<u64>,
        mut passes: Vec<ProfilePassTiming>,
    ) {
        if status.is_pending() {
            return;
        }
        let Some(entry) = self.entry(ticket) else {
            return;
        };
        if status.value().is_none() {
            if entry
                .gpu
                .as_ref()
                .is_some_and(|(ns, _)| ns.value().is_some())
            {
                return;
            }
            passes.clear();
        }
        entry.gpu = Some((status, passes));
    }

    pub fn pending_tickets(&self) -> impl Iterator<Item = SubmissionTicket> + '_ {
        self.entries.iter().filter_map(|entry| {
            (entry.gpu.is_none() && entry.cpu.as_ref()?.gpu_total_ns.is_pending())
                .then_some(entry.ticket)
        })
    }

    fn latest_cpu(&self) -> Option<&Entry> {
        self.entries.iter().rev().find(|e| e.cpu.is_some())
    }

    /// Never fall back across device epochs, even when a previous device completes late.
    pub fn latest_matched(&self) -> Option<ProfileSnapshotV1> {
        let epoch = self.latest_cpu()?.ticket.epoch;
        self.entries
            .iter()
            .rev()
            .filter(|e| e.ticket.epoch == epoch)
            .find_map(Entry::matched)
    }

    pub fn latest_with_status(&self) -> Option<ProfileSnapshotV1> {
        let latest = self.latest_cpu()?;
        if let Some(snapshot) = latest.matched() {
            return Some(snapshot);
        }
        let mut cpu = latest.cpu.clone()?;
        let ticket = latest.ticket;
        if let Some((status, _)) = &latest.gpu {
            cpu.gpu_total_ns = *status;
            cpu.alignment = ProfileTicketAlignment::Unavailable;
        } else if cpu.gpu_total_ns.is_pending()
            && let Some(gpu) = self.entries.iter().rev().find(|entry| {
                entry.ticket.epoch == ticket.epoch
                    && entry.ticket < ticket
                    && entry
                        .gpu
                        .as_ref()
                        .is_some_and(|(ns, _)| ns.value().is_some())
            })
        {
            cpu.gpu_ticket = Some(gpu.ticket);
            cpu.alignment = ProfileTicketAlignment::Lagging {
                ticket_delta: ticket.serial - gpu.ticket.serial,
            };
        }
        Some(cpu)
    }
}

/// Signed candidate minus baseline and baseline/candidate. A zero denominator
/// or an unavailable operand has no finite speedup.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProfileDelta {
    pub baseline: Option<u64>,
    pub candidate: Option<u64>,
    pub delta: Option<i128>,
    pub speedup: Option<f64>,
}

impl ProfileDelta {
    fn new(baseline: Option<u64>, candidate: Option<u64>) -> Self {
        let pair = baseline.zip(candidate);
        Self {
            baseline,
            candidate,
            delta: pair.map(|(a, b)| i128::from(b) - i128::from(a)),
            speedup: pair
                .filter(|(_, b)| *b != 0)
                .map(|(a, b)| a as f64 / b as f64),
        }
    }

    /// For nanosecond metrics only.
    pub fn delta_ms(&self) -> Option<f64> {
        self.delta.map(|ns| ns as f64 / 1_000_000.0)
    }
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProfilePassDelta {
    pub path: Vec<(String, usize)>,
    pub name: String,
    pub parent: Option<String>,
    pub depth: u32,
    pub occurrence: usize,
    /// Missing baseline means added, missing candidate means removed.
    pub gpu_ns: ProfileDelta,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileDiffV1 {
    pub schema_version: u32,
    pub baseline_label: Option<String>,
    pub candidate_label: Option<String>,
    pub cpu_total_ns: ProfileDelta,
    pub gpu_total_ns: ProfileDelta,
    pub draw_calls: ProfileDelta,
    pub pipeline_binds: ProfileDelta,
    pub material_group_binds: ProfileDelta,
    pub bindless_admitted: ProfileDelta,
    pub bindless_fallbacks: ProfileDelta,
    pub fallback_unsupported_device: ProfileDelta,
    pub fallback_non_lean: ProfileDelta,
    pub fallback_render_target: ProfileDelta,
    pub fallback_texture_overflow: ProfileDelta,
    pub fallback_sampler_overflow: ProfileDelta,
    pub nara_tracked_bytes: ProfileDelta,
    pub passes: Vec<ProfilePassDelta>,
}

#[cfg(feature = "chrome")]
impl ProfileDiffV1 {
    pub fn to_json_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
}

fn pass_deltas(a: &[ProfilePassTiming], b: &[ProfilePassTiming]) -> Vec<ProfilePassDelta> {
    let mut pairs = BTreeMap::new();
    for (side, passes) in [a, b].into_iter().enumerate() {
        for pass in passes {
            if pass.path.is_empty()
                || u32::try_from(pass.path.len().saturating_sub(1)) != Ok(pass.depth)
            {
                continue;
            }
            let Some((leaf, _)) = pass.path.last() else {
                continue;
            };
            if leaf != &pass.name
                || pass.path.iter().rev().nth(1).map(|p| &p.0) != pass.parent.as_ref()
            {
                continue;
            }
            pairs.entry(&pass.path).or_insert([None; 2])[side] = Some(pass.gpu_ns);
        }
    }
    pairs
        .into_iter()
        .map(|(path, [old, new])| {
            let (name, occurrence) = path.last().unwrap();
            let parent = path.iter().rev().nth(1).map(|p| p.0.clone());
            let depth = u32::try_from(path.len() - 1).expect("validated depth fits in u32");
            let mut gpu_ns = ProfileDelta::new(old, new);
            // Both frames were measured. Added/removed scopes contribute their entire cost.
            gpu_ns.delta = Some(i128::from(new.unwrap_or(0)) - i128::from(old.unwrap_or(0)));
            ProfilePassDelta {
                name: name.clone(),
                path: path.clone(),
                parent,
                depth,
                occurrence: *occurrence,
                gpu_ns,
            }
        })
        .collect()
}

pub fn diff_profile_snapshots(
    baseline: &ProfileSnapshotV1,
    candidate: &ProfileSnapshotV1,
) -> ProfileDiffV1 {
    let (a, b) = (&baseline.submission, &candidate.submission);
    let counts = |x, y| ProfileDelta::new(Some(x), Some(y));
    let draws =
        |s: &ProfileSubmissionStats| s.direct_draw_calls.saturating_add(s.indirect_draw_calls);
    let gpu = |s: &ProfileSnapshotV1| s.gpu_total_ns.value().copied().filter(|_| s.matched());
    let gpu_total_ns = ProfileDelta::new(gpu(baseline), gpu(candidate));
    let passes = if gpu_total_ns.delta.is_some() {
        pass_deltas(&baseline.passes, &candidate.passes)
    } else {
        Vec::new()
    };
    ProfileDiffV1 {
        schema_version: PROFILE_SCHEMA_VERSION,
        baseline_label: baseline.label.clone(),
        candidate_label: candidate.label.clone(),
        cpu_total_ns: ProfileDelta::new(
            baseline.cpu_total_ns.value().copied(),
            candidate.cpu_total_ns.value().copied(),
        ),
        gpu_total_ns,
        draw_calls: counts(draws(a), draws(b)),
        pipeline_binds: counts(a.pipeline_binds, b.pipeline_binds),
        material_group_binds: counts(a.material_group_binds, b.material_group_binds),
        bindless_admitted: counts(a.bindless.admitted, b.bindless.admitted),
        bindless_fallbacks: counts(a.bindless.fallback_count(), b.bindless.fallback_count()),
        fallback_unsupported_device: counts(
            a.bindless.fallback_unsupported_device,
            b.bindless.fallback_unsupported_device,
        ),
        fallback_non_lean: counts(a.bindless.fallback_non_lean, b.bindless.fallback_non_lean),
        fallback_render_target: counts(
            a.bindless.fallback_render_target,
            b.bindless.fallback_render_target,
        ),
        fallback_texture_overflow: counts(
            a.bindless.fallback_texture_overflow,
            b.bindless.fallback_texture_overflow,
        ),
        fallback_sampler_overflow: counts(
            a.bindless.fallback_sampler_overflow,
            b.bindless.fallback_sampler_overflow,
        ),
        nara_tracked_bytes: ProfileDelta::new(
            baseline.vram.nara_tracked_bytes.value().copied(),
            candidate.vram.nara_tracked_bytes.value().copied(),
        ),
        passes,
    }
}

#[cfg(test)]
mod tests;

#[test]
fn sibling_reordering_preserves_draw_scope() {
    let tree = |roots: [(&str, u64); 2]| {
        roots
            .into_iter()
            .flat_map(|(root, ns)| {
                [
                    (root, None),
                    ("Lighting", Some(root)),
                    ("Draw", Some("Lighting")),
                ]
                .into_iter()
                .enumerate()
                .map(move |(depth, (name, parent))| ProfilePassTiming {
                    path: [root, "Lighting", "Draw"][..=depth]
                        .iter()
                        .map(|s| (s.to_string(), 0))
                        .collect(),
                    name: name.into(),
                    parent: parent.map(String::from),
                    depth: depth as u32,
                    gpu_ns: ns,
                })
            })
            .collect::<Vec<_>>()
    };
    let deltas = pass_deltas(&tree([("A", 10), ("B", 90)]), &tree([("B", 90), ("A", 10)]));
    assert_eq!(deltas.len(), 6);
    let draws: Vec<_> = deltas.iter().filter(|d| d.name == "Draw").collect();
    assert_eq!(draws.len(), 2);
    assert_ne!(draws[0].path, draws[1].path);
    assert!(deltas.iter().all(|d| d.gpu_ns.delta == Some(0)));
}
