use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use nara_reflect::runtime_wire::encode_postcard_to_writer;

use super::{
    BTreeMap, BTreeSet, ComponentValue, MAX_RUNTIME_BRIDGE_RESPONSE_BYTES, ResponseBudget,
    RuntimeActionId, RuntimeActionRegistry, RuntimeBridgeError, RuntimeBridgeSession,
    RuntimeOpResult, World,
};

const RECEIPTS: usize = 256;
const VALUE_BYTES: usize = 2 * MAX_RUNTIME_BRIDGE_RESPONSE_BYTES;

#[derive(Debug, Default)]
pub(super) struct ActionCache {
    pending: BTreeSet<u64>,
    committed: VecDeque<Committed>,
    retained: usize,
    faulted: bool,
}

#[derive(Debug)]
struct Committed {
    id: u64,
    digest: blake3::Hash,
    bytes: usize,
    value: Option<ComponentValue>,
}

impl ActionCache {
    fn insert(&mut self, record: Committed) {
        if self.committed.len() == RECEIPTS
            && let Some(old) = self.committed.pop_front()
            && old.value.is_some()
        {
            self.retained -= old.bytes;
        }
        if record.value.is_some() {
            self.retained += record.bytes;
            // Keep the full deduplication window even when large values exhaust the cache.
            for old in &mut self.committed {
                if self.retained <= VALUE_BYTES {
                    break;
                }
                if old.value.take().is_some() {
                    self.retained -= old.bytes;
                }
            }
        }
        self.committed.push_back(record);
    }
}

// A handler can flush commands, replace the session or reenter the bridge. Never hold a world
// borrow or cache lock through invocation, and only publish to the session that admitted it.
struct Pending {
    cache: Arc<Mutex<ActionCache>>,
    id: u64,
    digest: blake3::Hash,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Ok(mut state) = self.cache.lock() {
            state.faulted |= std::thread::panicking();
            state.pending.remove(&self.id);
        }
    }
}

pub(super) fn invoke(
    world: &mut World,
    action: RuntimeActionId,
    args: BTreeMap<String, ComponentValue>,
    operation_id: Option<u64>,
    budget: &mut ResponseBudget,
    measure: &mut impl FnMut(Option<&RuntimeOpResult>) -> bool,
) -> Result<RuntimeOpResult, RuntimeBridgeError> {
    // execute_metered already charged the entire inline RuntimeOpResult, including all receipt
    // fields. Check the independent wire allowance before the handler can mutate the world.
    if !measure(None) {
        return Err(RuntimeBridgeError::ResponseBudgetExceeded);
    }
    let mut pending = None;
    if let Some(id) = operation_id {
        let session =
            RuntimeBridgeSession::current(world).ok_or(RuntimeBridgeError::SessionClosed)?;
        let cache = Arc::clone(&session.actions);
        // Ordered argument keys and tagged Postcard values give every transport the same key.
        let mut hash = blake3::Hasher::new();
        encode_postcard_to_writer(&(action.as_str(), &args), &mut hash)
            .map_err(|_| RuntimeBridgeError::InvalidActionArguments)?;
        let digest = hash.finalize();
        let mut state = cache
            .lock()
            .map_err(|_| RuntimeBridgeError::ActionCacheFault)?;
        if state.faulted {
            return Err(RuntimeBridgeError::ActionCacheFault);
        }
        if let Some(old) = state.committed.iter().find(|record| record.id == id) {
            if old.digest != digest {
                return Err(RuntimeBridgeError::OperationConflict { operation_id: id });
            }
            let bytes = old.bytes;
            let value = old.value.as_ref().filter(|_| bytes <= budget.0).cloned();
            drop(state);
            return Ok(confirm(operation_id, bytes, value, budget, measure));
        }
        if !state.pending.insert(id) {
            return Err(RuntimeBridgeError::OperationInProgress { operation_id: id });
        }
        drop(state);
        pending = Some(Pending { cache, id, digest });
    }
    let value = RuntimeActionRegistry::invoke_action(world, &action, args)?;
    let bytes = ResponseBudget::value_bytes(&value);
    // Release arbitrary spare capacity before retaining or caching the response.
    let compact = (bytes <= budget.0).then(|| value.clone());
    drop(value);
    let result = confirm(operation_id, bytes, compact, budget, measure);
    if let Some(pending) = pending
        && let RuntimeOpResult::ActionReceipt { value, .. } = &result
    {
        let record = Committed {
            id: pending.id,
            digest: pending.digest,
            bytes,
            value: value.clone(),
        };
        pending
            .cache
            .lock()
            .map_err(|_| RuntimeBridgeError::ActionCacheFault)?
            .insert(record);
    }
    Ok(result)
}

fn confirm(
    operation_id: Option<u64>,
    bytes: usize,
    value: Option<ComponentValue>,
    budget: &mut ResponseBudget,
    measure: &mut impl FnMut(Option<&RuntimeOpResult>) -> bool,
) -> RuntimeOpResult {
    let result_bytes = bytes as u64;
    if let Some(value) = value {
        let result = if operation_id.is_some() {
            RuntimeOpResult::ActionReceipt {
                operation_id,
                result_bytes,
                result_truncated: false,
                value: Some(value),
            }
        } else {
            RuntimeOpResult::Value(value)
        };
        if measure(Some(&result)) {
            budget.0 -= bytes;
            return result;
        }
    }
    let receipt = RuntimeOpResult::ActionReceipt {
        operation_id,
        result_bytes,
        result_truncated: true,
        value: None,
    };
    let fits = measure(Some(&receipt));
    debug_assert!(fits, "fixed receipt was reserved before invocation");
    receipt
}

#[cfg(all(test, panic = "unwind"))]
#[test]
fn poisoned_action_receipts_close_the_idempotency_window() {
    let mut world = World::new();
    RuntimeBridgeSession::open(&mut world, Default::default()).unwrap();
    let cache = RuntimeBridgeSession::current(&world)
        .unwrap()
        .actions
        .clone();
    assert!(
        std::panic::catch_unwind(|| {
            let _guard = cache.lock().unwrap();
            panic!("interrupted receipt update");
        })
        .is_err()
    );
    for _ in 0..2 {
        let result = invoke(
            &mut world,
            RuntimeActionId::new("test.action").unwrap(),
            BTreeMap::new(),
            Some(17),
            &mut ResponseBudget(VALUE_BYTES),
            &mut |_| true,
        );
        assert!(matches!(result, Err(RuntimeBridgeError::ActionCacheFault)));
    }
}
