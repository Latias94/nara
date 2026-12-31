use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::gpu::cache) enum MigrationTarget {
    Image(ImageContentHash),
    Array(array::ImageArrayKey),
}

impl MigrationTarget {
    fn sort_key(self) -> (bool, [u8; 32], [u8; 32]) {
        match self {
            Self::Image(hash) => (false, hash.as_bytes(), [0; 32]),
            Self::Array(key) => (true, key.digest, key.first_layer.as_bytes()),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct MigrationCandidate {
    pub target: MigrationTarget,
    pub target_mip: u32,
    pub resident_mip: u32,
    pub resident_bytes: u64,
    pub pinned: bool,
    pub forced_budget: bool,
    priority: u32,
}

impl MigrationCandidate {
    pub fn promotion(&self) -> bool {
        self.target_mip < self.resident_mip
    }

    fn order(&self, other: &Self) -> std::cmp::Ordering {
        // Reclaim space before promoting. Within each phase the resource type only
        // participates in the final, canonical tie-break.
        self.promotion()
            .cmp(&other.promotion())
            .then_with(|| {
                if self.promotion() {
                    (other.pinned, other.priority).cmp(&(self.pinned, self.priority))
                } else {
                    (
                        Reverse(self.forced_budget),
                        self.priority,
                        Reverse(self.resident_bytes),
                    )
                        .cmp(&(
                            Reverse(other.forced_budget),
                            other.priority,
                            Reverse(other.resident_bytes),
                        ))
                }
            })
            .then_with(|| self.target.sort_key().cmp(&other.target.sort_key()))
    }
}

struct BudgetVictim {
    index: usize,
    last_demanded_frame: u64,
    base: u32,
    base_bytes: u64,
    tail: u32,
    savings: u64,
}

#[derive(Default)]
pub(super) struct Planner {
    pub candidates: Vec<MigrationCandidate>,
    victims: Vec<BudgetVictim>,
    excess: u64,
}

#[derive(Clone, Copy)]
pub(super) struct FramePolicy {
    pub config: MipStreamingConfig,
    pub pressure: MemoryPressureLevel,
    pub frame: u64,
}

impl FramePolicy {
    fn requested_mip(
        self,
        history: &mut DemandHistory,
        demand: Option<ImageMipDemand>,
        resident: u32,
        tail: u32,
    ) -> u32 {
        let critical = self.pressure == MemoryPressureLevel::Critical;
        let escalating = self.pressure > history.applied_pressure;
        if self.pressure < history.applied_pressure {
            history.applied_pressure = self.pressure;
        }
        let Some(demand) = demand else {
            history.coarse_demand_frames = 0;
            history.unused_frames = history.unused_frames.saturating_add(1);
            return if critical || history.unused_frames >= self.config.unused_evict_frames {
                resident.max(tail)
            } else {
                resident
            };
        };
        history.last_demanded_frame = self.frame;
        history.unused_frames = 0;
        let quarters = if demand.pinned {
            0
        } else {
            match self.pressure {
                MemoryPressureLevel::Nominal => demand.desired_quarter_mips(),
                MemoryPressureLevel::Elevated => demand.desired_quarter_mips().saturating_add(4),
                MemoryPressureLevel::Critical => u32::MAX,
            }
        };
        // Keep sub-mip evidence beyond the tail when testing the hysteresis band.
        let requested = (quarters / 4).min(tail);
        let threshold = resident
            .saturating_add(1)
            .saturating_mul(4)
            .saturating_add(u32::from(self.config.hysteresis_quarter_mips));
        // Only the first unpinned request after escalation bypasses the grace period.
        if !demand.pinned {
            history.applied_pressure = self.pressure;
        }
        if critical || escalating {
            history.coarse_demand_frames = 0;
            return requested;
        }
        if requested <= resident || quarters < threshold {
            history.coarse_demand_frames = 0;
            return requested.min(resident);
        }
        history.coarse_demand_frames = history.coarse_demand_frames.saturating_add(1);
        if history.coarse_demand_frames >= self.config.demote_grace_frames {
            requested
        } else {
            resident
        }
    }
}

pub(super) struct Residency {
    pub target: MigrationTarget,
    pub mip: u32,
    pub bytes: u64,
    pub tail: u32,
}

impl Planner {
    pub fn begin(&mut self, active: u64, budget: u64) {
        self.candidates.clear();
        self.victims.clear();
        self.excess = active.saturating_sub(budget);
    }

    pub fn consider(
        &mut self,
        policy: FramePolicy,
        resident: Residency,
        history: &mut DemandHistory,
        demand: Option<ImageMipDemand>,
        cost: impl Fn(u32) -> Option<(u32, u64)>,
    ) {
        let Residency {
            target,
            mip,
            bytes,
            tail,
        } = resident;
        let target_mip = policy.requested_mip(history, demand, mip, tail);
        let pinned = demand.is_some_and(|d| d.pinned);
        // One slot per target, including idle entries only while over budget.
        // Victims can overwrite a promotion or deepen an existing demotion in O(1).
        let mut victim = false;
        if self.excess > 0 && !pinned {
            let (base, base_bytes) = if target_mip > mip {
                cost(target_mip).unwrap_or((mip, bytes))
            } else {
                (mip, bytes)
            };
            self.excess = self.excess.saturating_sub(bytes.saturating_sub(base_bytes));
            if self.excess > 0
                && base < tail
                && let Some((tail, tail_bytes)) = cost(tail)
                && tail > base
                && tail_bytes < base_bytes
            {
                self.victims.push(BudgetVictim {
                    index: self.candidates.len(),
                    last_demanded_frame: history.last_demanded_frame,
                    base,
                    base_bytes,
                    tail,
                    savings: base_bytes - tail_bytes,
                });
                victim = true;
            }
        }
        if victim || target_mip != mip {
            self.candidates.push(MigrationCandidate {
                target,
                target_mip,
                resident_mip: mip,
                resident_bytes: bytes,
                pinned,
                priority: demand.map_or(0, |d| d.priority),
                forced_budget: false,
            });
        }
    }

    pub fn finish(&mut self, cost: impl Fn(MigrationTarget, u32) -> Option<(u32, u64)>) {
        if self.excess > 0 {
            let selected = victim_prefix(&mut self.victims, &self.candidates, self.excess);
            for victim in selected {
                let candidate = &mut self.candidates[victim.index];
                let mut chosen = (victim.tail, victim.savings);
                // Only the last selected victim may need less than its full tail savings.
                if victim.savings >= self.excess {
                    for mip in (victim.base + 1)..victim.tail {
                        if let Some((base, bytes)) = cost(candidate.target, mip)
                            && base > victim.base
                            && victim.base_bytes.saturating_sub(bytes) >= self.excess
                        {
                            chosen = (base, victim.base_bytes - bytes);
                            break;
                        }
                    }
                }
                candidate.target_mip = chosen.0;
                candidate.forced_budget = true;
                self.excess = self.excess.saturating_sub(chosen.1);
            }
        }
        self.candidates.retain(|c| c.target_mip != c.resident_mip);
        self.candidates.sort_unstable_by(MigrationCandidate::order);
    }
}

// Weighted selection in linear time. Partition around a median and recurse into
// at most half the remaining slice. The crossing victim stays last in the prefix.
fn victim_prefix<'a>(
    victims: &'a mut [BudgetVictim],
    candidates: &[MigrationCandidate],
    mut excess: u64,
) -> &'a [BudgetVictim] {
    let mut start = 0;
    let mut end = victims.len();
    while start < end {
        let mid = (end - start) / 2;
        let (lower, pivot, _) = victims[start..end].select_nth_unstable_by_key(mid, |v| {
            let c = &candidates[v.index];
            (
                c.priority,
                v.last_demanded_frame,
                Reverse(v.savings),
                c.target.sort_key(),
            )
        });
        let before = lower
            .iter()
            .fold(0u64, |sum, v| sum.saturating_add(v.savings));
        if before >= excess {
            end = start + mid;
        } else {
            start += mid + 1;
            excess = excess.saturating_sub(before).saturating_sub(pivot.savings);
            if excess == 0 {
                break;
            }
        }
    }
    &victims[..start]
}

#[cfg(test)]
mod tests;
