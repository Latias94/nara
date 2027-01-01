//! Optional guest adapters own their VM, compilation and CPU/fuel policy. This host only
//! lends a value client for the duration of one exclusive, metered world step.
use std::{cmp::Reverse, collections::btree_map::Entry, fmt, time::Duration};

use super::*;

mod client;
mod grants;
mod runner;

pub use client::ScriptBridgeClient;
use grants::GrantRevision;
pub use grants::ScriptGrantRequirements;
pub use runner::ScriptHostRunner;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptStepLimits {
    pub max_batches: u32,
    pub max_ops_per_step: u32,
    pub max_response_bytes: usize,
}

impl Default for ScriptStepLimits {
    fn default() -> Self {
        Self {
            max_batches: 16,
            max_ops_per_step: 256,
            max_response_bytes: MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GuestScriptError {
    #[error("guest failed: {0}")]
    Guest(String),
    #[error("guest operation {0} is outside declared grants")]
    UndeclaredOperation(usize),
    #[error("guest step exceeded {0}")]
    BudgetExceeded(&'static str),
    #[error("guest wire codec failed: {0}")]
    Codec(String),
    #[error(transparent)]
    Bridge(#[from] RuntimeBridgeError),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScriptHostError {
    #[error("capability {0} was not granted by the game")]
    UnauthorizedCapability(String),
    #[error("a script module ID cannot be blank")]
    InvalidModuleId,
    #[error("script module {0} is already registered")]
    DuplicateModule(ScriptModuleId),
    #[error("unknown script module {0}")]
    UnknownModule(ScriptModuleId),
    #[error(transparent)]
    Guest(#[from] GuestScriptError),
    #[error(transparent)]
    Bridge(#[from] RuntimeBridgeError),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScriptModuleId(String);

impl ScriptModuleId {
    pub fn new(id: impl Into<String>) -> Result<Self, ScriptHostError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(ScriptHostError::InvalidModuleId);
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ScriptModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptModuleFault {
    pub id: ScriptModuleId,
    pub error: ScriptHostError,
}

/// A committed replacement. The initially registered module has generation zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptReloadOutcome {
    pub module_id: ScriptModuleId,
    pub snapshot_bytes: usize,
    pub generation: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScriptHostMetrics {
    /// Current number of registered modules, including those awaiting first dispatch.
    pub modules_loaded: usize,
    /// Committed replacements across all modules.
    pub total_reloads: u64,
    pub failed_reloads: u64,
    pub fixed_steps: u64,
    pub update_steps: u64,
    /// Confirmed component writes, insertions and removals. A bulk write counts once.
    /// Actions have opaque side effects and are excluded.
    pub total_applied_mutations: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct ScriptBatchReport {
    pub faults: Vec<ScriptModuleFault>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptLifecycleEvent {
    EntitySpawned { entity: Entity },
    EntityDespawned { entity: Entity },
    AnimationEvent { entity: Entity, name: String },
    UiAction { name: String },
    Custom { topic: String, payload: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScriptActionIntercept {
    Continue,
    Override(ComponentValue),
    Reject(String),
}

#[derive(Debug, PartialEq)]
#[must_use]
pub struct ScriptActionReport {
    pub result: Result<ComponentValue, RuntimeActionError>,
    pub faults: Vec<ScriptModuleFault>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GuestStepContext {
    pub tick: u64,
    pub expected_revision: Option<u64>,
}

pub trait GuestScriptModule {
    fn declared_grants(&self) -> ScriptGrantRequirements;
    /// Compile and initialize candidate-local state without access to the live world.
    fn initialize(&mut self) -> Result<(), GuestScriptError> {
        Ok(())
    }
    fn step(
        &mut self,
        ctx: &GuestStepContext,
        bridge: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError>;

    fn on_spawn(
        &mut self,
        _entity: Entity,
        _client: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        Ok(())
    }

    fn on_despawn(
        &mut self,
        _entity: Entity,
        _client: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        Ok(())
    }

    fn on_event(
        &mut self,
        _event: &ScriptLifecycleEvent,
        _client: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        Ok(())
    }

    fn on_update(
        &mut self,
        _delta: Duration,
        _client: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        Ok(())
    }

    fn on_shutdown(&mut self) {}

    /// Must leave the live guest unchanged, including on failure.
    fn snapshot_state(&self) -> Result<Vec<u8>, GuestScriptError> {
        Ok(Vec::new())
    }

    fn restore_state(&mut self, _state: &[u8]) -> Result<(), GuestScriptError> {
        Ok(())
    }

    fn intercept_action(
        &mut self,
        _action: &RuntimeActionId,
        _args: &BTreeMap<String, ComponentValue>,
        _client: &mut ScriptBridgeClient<'_>,
    ) -> Result<ScriptActionIntercept, GuestScriptError> {
        Ok(ScriptActionIntercept::Continue)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub enum ScriptTransport {
    #[default]
    Value,
    #[cfg(feature = "serde")]
    Json,
    #[cfg(feature = "postcard")]
    Postcard,
}

fn guest<T>(call: impl FnOnce() -> Result<T, GuestScriptError>) -> Result<T, GuestScriptError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(call))
        .unwrap_or_else(|_| Err(GuestScriptError::Guest("guest callback panicked".into())))
}

struct ScriptModuleEntry {
    needs_shutdown: bool,
    verified: Option<GrantRevision>,
    module: Option<Box<dyn GuestScriptModule>>,
    grants: ScriptGrantRequirements,
    limits: ScriptStepLimits,
    priority: i32,
    initialized: bool,
    generation: u64,
}

impl ScriptModuleEntry {
    fn new(module: Box<dyn GuestScriptModule>, limits: ScriptStepLimits, priority: i32) -> Self {
        // Own even queued or rejected candidates before any fallible host checks.
        Self {
            grants: ScriptGrantRequirements::default(),
            needs_shutdown: false,
            verified: None,
            module: Some(module),
            limits,
            priority,
            initialized: false,
            generation: 0,
        }
    }

    fn declare(&mut self) -> Result<(), GuestScriptError> {
        self.needs_shutdown = true;
        self.grants = guest(|| Ok(self.module().declared_grants()))?;
        Ok(())
    }

    fn module(&mut self) -> &mut dyn GuestScriptModule {
        self.module.as_deref_mut().expect("live module")
    }

    fn shutdown(&mut self) {
        if std::mem::take(&mut self.needs_shutdown) {
            let _ = guest(|| {
                self.module().on_shutdown();
                Ok(())
            });
        }
    }
    fn bind(&mut self, world: &World) -> Result<(), ScriptHostError> {
        let revision = GrantRevision::stable(world);
        if revision.is_none() || self.verified != revision {
            self.verified = None;
            self.grants.verify(world)?;
            self.verified = revision;
        }
        if !self.initialized {
            guest(|| self.module().initialize())?;
            self.initialized = true;
        }
        Ok(())
    }

    fn budget(&self, cap: ScriptStepLimits) -> ScriptStepLimits {
        ScriptStepLimits {
            max_batches: self.limits.max_batches.min(cap.max_batches),
            max_ops_per_step: self.limits.max_ops_per_step.min(cap.max_ops_per_step),
            max_response_bytes: self.limits.max_response_bytes.min(cap.max_response_bytes),
        }
    }
}

impl Drop for ScriptModuleEntry {
    fn drop(&mut self) {
        self.shutdown();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(self.module.take())));
    }
}

/// Modules share one live session. Opening a new session invalidates this host.
pub struct GuestScriptHost {
    session: u64,
    transport: ScriptTransport,
    modules: BTreeMap<ScriptModuleId, ScriptModuleEntry>,
    order: BTreeSet<(Reverse<i32>, ScriptModuleId)>,
    metrics: ScriptHostMetrics,
}

impl GuestScriptHost {
    pub fn new(world: &World, transport: ScriptTransport) -> Result<Self, ScriptHostError> {
        let session = RuntimeBridgeSession::current(world)
            .ok_or(RuntimeBridgeError::SessionClosed)?
            .session_id();
        Ok(Self {
            session,
            transport,
            modules: BTreeMap::new(),
            order: BTreeSet::new(),
            metrics: ScriptHostMetrics::default(),
        })
    }

    /// Grants are verified against the live world before initialization on first dispatch.
    pub fn register_module(
        &mut self,
        id: ScriptModuleId,
        module: Box<dyn GuestScriptModule>,
        limits: ScriptStepLimits,
        priority: i32,
    ) -> Result<(), ScriptHostError> {
        let mut module = ScriptModuleEntry::new(module, limits, priority);
        match self.modules.entry(id) {
            Entry::Occupied(entry) => Err(ScriptHostError::DuplicateModule(entry.key().clone())),
            Entry::Vacant(entry) => {
                module.declare()?;
                self.order.insert((Reverse(priority), entry.key().clone()));
                entry.insert(module);
                Ok(())
            }
        }
    }

    pub fn unregister_module(
        &mut self,
        id: &ScriptModuleId,
        world: &mut World,
    ) -> Result<bool, ScriptHostError> {
        check_stamp(world, self.session, None)?;
        let Some(mut entry) = self.modules.remove(id) else {
            return Ok(false);
        };
        self.order.remove(&(Reverse(entry.priority), id.clone()));
        entry.shutdown();
        Ok(true)
    }

    pub fn module_ids(&self) -> Vec<&ScriptModuleId> {
        self.modules.keys().collect()
    }

    pub fn has_module(&self, id: &ScriptModuleId) -> bool {
        self.modules.contains_key(id)
    }

    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    pub fn metrics(&self) -> ScriptHostMetrics {
        ScriptHostMetrics {
            modules_loaded: self.modules.len(),
            ..self.metrics
        }
    }

    pub fn generation(&self, id: &ScriptModuleId) -> Option<u64> {
        self.modules.get(id).map(|entry| entry.generation)
    }

    pub fn reload_module(
        &mut self,
        id: &ScriptModuleId,
        replacement: Box<dyn GuestScriptModule>,
        limits: ScriptStepLimits,
        priority: i32,
        world: &World,
    ) -> Result<(), ScriptHostError> {
        self.reload_module_atomic(id, replacement, limits, priority, world)
            .map(|_| ())
    }

    /// Bind and restore a private candidate before replacing the live module, grants and limits.
    pub fn reload_module_atomic(
        &mut self,
        id: &ScriptModuleId,
        replacement: Box<dyn GuestScriptModule>,
        limits: ScriptStepLimits,
        priority: i32,
        world: &World,
    ) -> Result<ScriptReloadOutcome, ScriptHostError> {
        self.reload_entry(
            id,
            ScriptModuleEntry::new(replacement, limits, priority),
            world,
        )
    }

    fn reload_entry(
        &mut self,
        id: &ScriptModuleId,
        mut candidate: ScriptModuleEntry,
        world: &World,
    ) -> Result<ScriptReloadOutcome, ScriptHostError> {
        let result = (|| {
            check_stamp(world, self.session, None)?;
            let current = self
                .modules
                .get_mut(id)
                .ok_or_else(|| ScriptHostError::UnknownModule(id.clone()))?;
            candidate.declare()?;
            candidate.bind(world)?;
            let snapshot = guest(|| current.module().snapshot_state())?;
            guest(|| candidate.module().restore_state(&snapshot))?;
            candidate.generation = current.generation.saturating_add(1);
            self.order.remove(&(Reverse(current.priority), id.clone()));
            self.order.insert((Reverse(candidate.priority), id.clone()));
            std::mem::replace(current, candidate).shutdown();
            Ok(ScriptReloadOutcome {
                module_id: id.clone(),
                snapshot_bytes: snapshot.len(),
                generation: current.generation,
            })
        })();
        if result.is_ok() {
            self.metrics.total_reloads += 1;
        } else {
            self.metrics.failed_reloads += 1;
        }
        result
    }

    pub fn step_fixed(
        &mut self,
        world: &mut World,
        ctx: &GuestStepContext,
    ) -> Result<ScriptBatchReport, ScriptHostError> {
        let report = self.run(world, ctx.expected_revision, |module, client| {
            module.step(ctx, client)
        })?;
        self.metrics.fixed_steps += 1;
        Ok(report)
    }

    pub fn step_update(
        &mut self,
        world: &mut World,
        delta: Duration,
    ) -> Result<ScriptBatchReport, ScriptHostError> {
        let report = self.run(world, None, |module, client| {
            module.on_update(delta, client)
        })?;
        self.metrics.update_steps += 1;
        Ok(report)
    }

    pub fn dispatch_event(
        &mut self,
        world: &mut World,
        event: &ScriptLifecycleEvent,
    ) -> Result<ScriptBatchReport, ScriptHostError> {
        self.run(world, None, |module, client| match event {
            ScriptLifecycleEvent::EntitySpawned { entity } => module.on_spawn(*entity, client),
            ScriptLifecycleEvent::EntityDespawned { entity } => module.on_despawn(*entity, client),
            _ => module.on_event(event, client),
        })
    }

    /// Only modules granted this action see its arguments. A fault continues the chain.
    /// The native handler runs once if no healthy interceptor overrides or rejects the call.
    pub fn invoke_action_with_intercepts(
        &mut self,
        world: &mut World,
        action: &RuntimeActionId,
        args: BTreeMap<String, ComponentValue>,
    ) -> Result<ScriptActionReport, ScriptHostError> {
        let (report, decision) = self.visit(world, None, Some(action), |module, client| {
            module.intercept_action(action, &args, client)
        })?;
        let result = match decision {
            ScriptActionIntercept::Continue => {
                check_stamp(world, self.session, None)?;
                RuntimeActionRegistry::invoke_action(world, action, args)
            }
            ScriptActionIntercept::Override(value) => Ok(value),
            ScriptActionIntercept::Reject(reason) => Err(RuntimeActionError::Handler(reason)),
        };
        Ok(ScriptActionReport {
            result,
            faults: report.faults,
        })
    }

    fn run(
        &mut self,
        world: &mut World,
        expected_revision: Option<u64>,
        mut callback: impl FnMut(
            &mut dyn GuestScriptModule,
            &mut ScriptBridgeClient<'_>,
        ) -> Result<(), GuestScriptError>,
    ) -> Result<ScriptBatchReport, ScriptHostError> {
        self.visit(world, expected_revision, None, |module, client| {
            callback(module, client)?;
            Ok(ScriptActionIntercept::Continue)
        })
        .map(|(report, _)| report)
    }

    fn visit(
        &mut self,
        world: &mut World,
        expected_revision: Option<u64>,
        action: Option<&RuntimeActionId>,
        mut callback: impl FnMut(
            &mut dyn GuestScriptModule,
            &mut ScriptBridgeClient<'_>,
        ) -> Result<ScriptActionIntercept, GuestScriptError>,
    ) -> Result<(ScriptBatchReport, ScriptActionIntercept), ScriptHostError> {
        let limits = check_stamp(world, self.session, expected_revision)?;
        let mut report = ScriptBatchReport::default();
        for (_, id) in &self.order {
            let Some(entry) = self.modules.get_mut(id) else {
                continue;
            };
            if action.is_some_and(|id| !entry.grants.actions.contains(id)) {
                continue;
            }
            let result = check_stamp(world, self.session, expected_revision)
                .map_err(ScriptHostError::from)
                .and_then(|_| entry.bind(world))
                .and_then(|()| {
                    let mut client = ScriptBridgeClient {
                        world,
                        session: self.session,
                        expected_revision,
                        grants: &entry.grants,
                        transport: self.transport,
                        limits,
                        remaining: entry.budget(limits.script),
                        mutations: &mut self.metrics.total_applied_mutations,
                        failure: None,
                    };
                    let result = guest(|| {
                        callback(
                            entry.module.as_deref_mut().expect("live module"),
                            &mut client,
                        )
                    });
                    client.failure.map_or(result, Err).map_err(Into::into)
                });
            match result {
                Ok(ScriptActionIntercept::Continue) => {}
                Ok(decision) => return Ok((report, decision)),
                Err(error) => report.faults.push(ScriptModuleFault {
                    id: id.clone(),
                    error,
                }),
            }
        }
        Ok((report, ScriptActionIntercept::Continue))
    }
}
