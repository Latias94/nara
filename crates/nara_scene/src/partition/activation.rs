//! Ownership of asynchronous chunk work for one scene manager and one payload layer.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use super::PartitionResidencySnapshot;
use crate::{RegionId, SceneActivationKey, WorldPartitionBounds3d};

type Coord = [i32; 3];

/// Return this exact ticket to the issuing ledger. Even retries of one visit get distinct tickets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartitionAttemptToken {
    activation: SceneActivationKey,
    coord: Coord,
    attempt: u64,
}

impl PartitionAttemptToken {
    pub fn attempt(self) -> u64 {
        self.attempt
    }
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "release the rejected or displaced payload"]
pub enum PartitionCommitOutcome<T> {
    Published { replaced: Option<T> },
    Rejected(T),
}

struct Chunk<T> {
    token: PartitionAttemptToken,
    bounds: WorldPartitionBounds3d,
    payload: T,
}

struct Visit {
    key: SceneActivationKey,
    retired: bool,
}

struct Residency {
    snapshot: PartitionResidencySnapshot,
}

impl Residency {
    fn retains<T>(&self, chunk: &Chunk<T>, latest: &BTreeMap<RegionId, Visit>) -> bool {
        let key = chunk.token.activation;
        if latest
            .get(&key.region)
            .is_some_and(|v| v.key != key || v.retired)
        {
            return false;
        }
        let (min, max) = (chunk.bounds.min(), chunk.bounds.max());
        let mut any_covered = false;
        let mut owner_covered = false;
        let mut owner_retained = false;
        let mut owner_has_any_cell = false;
        for row in self.snapshot.cells() {
            let same_scene =
                row.cell.scene == key.region.scene || row.cell.hlod_scene == Some(key.region.scene);
            owner_has_any_cell |= same_scene;
            let overlaps =
                (0..3).all(|i| min[i].max(row.bounds.min()[i]) < max[i].min(row.bounds.max()[i]));
            if !overlaps {
                continue;
            }
            any_covered = true;
            if same_scene {
                owner_covered = true;
                if row.activation == Some(key) || (row.pinned && row.activation.is_none()) {
                    owner_retained = true;
                }
            }
        }
        if owner_covered {
            return owner_retained;
        }
        // Unmanaged footprints (no cells in snapshot at all) stay live, matching
        // `PartitionResidencySnapshot::is_released`. If the snapshot covers this footprint
        // under another scene or tracks other cells for this scene, this chunk is released.
        !any_covered && !owner_has_any_cell
    }
}

/// One published owner per absolute grid coordinate. A prepare leaves the previous payload
/// mounted until replacement or explicit retirement. Feed snapshots in manager update order,
/// before accepting completions. Once supplied, the last snapshot also gates new attempts.
/// Retire visits on unload even when the replacement covers only part of the old region.
pub struct PartitionActivationLedger<T> {
    latest: BTreeMap<RegionId, Visit>,
    pending: BTreeMap<Coord, Chunk<()>>,
    mounted: BTreeMap<Coord, Chunk<T>>,
    residency: Option<Residency>,
}

impl<T> Default for PartitionActivationLedger<T> {
    fn default() -> Self {
        Self {
            latest: BTreeMap::new(),
            pending: BTreeMap::new(),
            mounted: BTreeMap::new(),
            residency: None,
        }
    }
}

impl<T> PartitionActivationLedger<T> {
    pub fn published(&self, coord: Coord) -> Option<(SceneActivationKey, &T)> {
        self.mounted
            .get(&coord)
            .map(|c| (c.token.activation, &c.payload))
    }

    fn observe(&mut self, key: SceneActivationKey) -> &mut Visit {
        let latest = self.latest.entry(key.region).or_insert(Visit {
            key,
            retired: false,
        });
        if latest.key.generation < key.generation {
            *latest = Visit {
                key,
                retired: false,
            };
        }
        latest
    }

    /// A delayed prepare from an older visit cannot supersede current work.
    #[must_use]
    pub fn begin_prepare(
        &mut self,
        activation: SceneActivationKey,
        coord: Coord,
        bounds: WorldPartitionBounds3d,
    ) -> PartitionAttemptToken {
        // A completion can outlive the ledger itself (world teardown or scene-manager reset).
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let attempt = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("partition attempts exhausted");
        let token = PartitionAttemptToken {
            activation,
            coord,
            attempt,
        };
        let chunk = Chunk {
            token,
            bounds,
            payload: (),
        };
        if activation.generation != 0
            && self
                .residency
                .as_ref()
                .is_none_or(|r| r.retains(&chunk, &self.latest))
        {
            let visit = self.observe(activation);
            if visit.key == activation && !visit.retired {
                self.pending.insert(coord, chunk);
            }
        }
        token
    }

    pub fn commit_ready(
        &mut self,
        token: PartitionAttemptToken,
        payload: T,
    ) -> PartitionCommitOutcome<T> {
        let Some(chunk) = self.pending.get(&token.coord).filter(|c| c.token == token) else {
            return PartitionCommitOutcome::Rejected(payload);
        };
        let bounds = chunk.bounds;
        self.pending.remove(&token.coord);
        if self.latest[&token.activation.region].key != token.activation {
            return PartitionCommitOutcome::Rejected(payload);
        }
        let old = self.mounted.insert(
            token.coord,
            Chunk {
                token,
                bounds,
                payload,
            },
        );
        PartitionCommitOutcome::Published {
            replaced: old.map(|c| c.payload),
        }
    }

    /// Roll back this visit, including any completed chunks, while allowing a fresh retry.
    pub fn cancel_activation(&mut self, activation: SceneActivationKey) -> Vec<T> {
        self.pending.retain(|_, c| c.token.activation != activation);
        self.mounted
            .extract_if(.., |_, c| c.token.activation == activation)
            .map(|(_, c)| c.payload)
            .collect()
    }

    /// Close the matching visit permanently. Late prepares cannot reopen it before reload.
    pub fn retire_activation(&mut self, activation: SceneActivationKey) -> Vec<T> {
        let visit = self.observe(activation);
        if visit.key == activation {
            visit.retired = true;
        }
        self.cancel_activation(activation)
    }

    /// Losing either spatial coverage or the owning visit invalidates work permanently,
    /// even if another snapshot restores coverage before a late completion arrives.
    pub fn reconcile_snapshot(&mut self, snapshot: &PartitionResidencySnapshot) -> Vec<T> {
        for key in snapshot.resident_cells().filter_map(|row| row.activation) {
            self.observe(key);
        }
        let residency = Residency {
            snapshot: snapshot.clone(),
        };
        let latest = &self.latest;
        self.pending.retain(|_, c| residency.retains(c, latest));
        let retired = self
            .mounted
            .extract_if(.., |_, c| !residency.retains(c, latest))
            .map(|(_, c)| c.payload)
            .collect();
        self.residency = Some(residency);
        retired
    }
}
