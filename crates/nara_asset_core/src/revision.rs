use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_REVISION_ID: AtomicU64 = AtomicU64::new(1);

pub fn allocate_revision_id() -> NonZeroU64 {
    let id = NEXT_REVISION_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("asset revision identity space exhausted");
    NonZeroU64::new(id).expect("asset revision identities start at one")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RevisionIdentity {
    store: NonZeroU64,
    generation: Option<NonZeroU64>,
    revision: u64,
}

impl RevisionIdentity {
    pub fn is_resident(&self) -> bool {
        self.generation.is_some()
    }

    pub fn was_modified(&self) -> bool {
        self.revision != 0
    }

    pub fn same_generation(&self, other: &Self) -> bool {
        self.store == other.store && self.generation == other.generation
    }

    pub(crate) fn vacant(store: NonZeroU64, deletion: NonZeroU64) -> Self {
        Self {
            store,
            generation: None,
            revision: deletion.get(),
        }
    }

    pub fn capture(store: NonZeroU64, entry: Option<&RevisionCounter>) -> Self {
        let (generation, revision) =
            entry.map_or((None, 0), |entry| (Some(entry.generation), entry.revision));
        Self {
            store,
            generation,
            revision,
        }
    }
}

#[derive(Debug)]
pub struct RevisionCounter {
    generation: NonZeroU64,
    revision: u64,
}

impl Default for RevisionCounter {
    fn default() -> Self {
        Self {
            generation: allocate_revision_id(),
            revision: 0,
        }
    }
}

impl RevisionCounter {
    pub fn advance(&mut self) {
        if let Some(revision) = self.revision.checked_add(1) {
            self.revision = revision;
        } else {
            self.generation = allocate_revision_id();
            self.revision = 0;
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/revision_counter.rs"]
mod tests;
