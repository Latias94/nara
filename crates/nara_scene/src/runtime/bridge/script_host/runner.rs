use super::*;
use nara_app::{App, CoreStage, FixedSimSet, FixedTime, PluginError, VirtualTime};
use nara_ecs::IntoScheduleConfigs;
use std::collections::VecDeque;

struct PendingReload {
    id: ScriptModuleId,
    candidate: ScriptModuleEntry,
}

const MAX_RELOAD_RESULTS: usize = 256;

/// Main-thread owner for guest VMs, including guests with non-Send state.
/// Access through `world.non_send_mut::<ScriptHostRunner>()` between steps.
pub struct ScriptHostRunner {
    host: GuestScriptHost,
    pending: VecDeque<PendingReload>,
    completed: VecDeque<Result<ScriptReloadOutcome, ScriptModuleFault>>,
    pub last_fixed: Option<Result<ScriptBatchReport, ScriptHostError>>,
    pub last_update: Option<Result<ScriptBatchReport, ScriptHostError>>,
}

impl ScriptHostRunner {
    /// Installs one runner in the host's session. Fixed scripts run in GameplayIntent.
    pub fn install(app: &mut App, host: GuestScriptHost) -> Result<(), PluginError> {
        let setup_error = |message| PluginError::SetupFailed {
            plugin: crate::SCENE_PLUGIN_ID,
            message,
        };
        if app.world().contains_non_send::<Self>() {
            return Err(setup_error(
                "a script host runner is already installed".into(),
            ));
        }
        check_stamp(app.world(), host.session, None).map_err(|e| setup_error(e.to_string()))?;
        app.add_systems(
            CoreStage::FixedUpdate,
            Self::fixed.in_set(FixedSimSet::GameplayIntent),
        )?
        .add_systems(CoreStage::Update, Self::update)?;
        app.world_mut()?.insert_non_send(Self {
            host,
            pending: VecDeque::new(),
            completed: VecDeque::new(),
            last_fixed: None,
            last_update: None,
        });
        Ok(())
    }

    pub fn host(&self) -> &GuestScriptHost {
        &self.host
    }

    /// Requests are processed in submission order before the next fixed or display step.
    pub fn queue_reload(
        &mut self,
        id: ScriptModuleId,
        module: Box<dyn GuestScriptModule>,
        limits: ScriptStepLimits,
        priority: i32,
    ) {
        self.pending.push_back(PendingReload {
            id,
            candidate: ScriptModuleEntry::new(module, limits, priority),
        });
    }

    /// Collect up to the latest 256 reload results, in completion order.
    pub fn drain_reload_results(
        &mut self,
    ) -> impl Iterator<Item = Result<ScriptReloadOutcome, ScriptModuleFault>> + '_ {
        self.completed.drain(..)
    }

    fn fixed(world: &mut World) {
        Self::dispatch(world, |runner, world| {
            let ctx = GuestStepContext {
                tick: world.resource::<FixedTime>().tick(),
                expected_revision: None,
            };
            runner.last_fixed = Some(runner.host.step_fixed(world, &ctx));
        });
    }

    fn update(world: &mut World) {
        Self::dispatch(world, |runner, world| {
            let delta = world.resource::<VirtualTime>().delta();
            runner.last_update = Some(runner.host.step_update(world, delta));
        });
    }

    fn dispatch(world: &mut World, step: impl FnOnce(&mut Self, &mut World)) {
        let Some(runner) = world.remove_non_send::<Self>() else {
            return;
        };
        struct Restore<'a> {
            world: &'a mut World,
            runner: Option<ScriptHostRunner>,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                if let Some(runner) = self.runner.take() {
                    self.world.insert_non_send(runner);
                }
            }
        }
        let mut guard = Restore {
            world,
            runner: Some(runner),
        };
        let Some(runner) = guard.runner.as_mut() else {
            return;
        };
        let world = &mut *guard.world;
        while let Some(request) = runner.pending.pop_front() {
            let result = runner
                .host
                .reload_entry(&request.id, request.candidate, world);
            if runner.completed.len() == MAX_RELOAD_RESULTS {
                runner.completed.pop_front();
            }
            runner
                .completed
                .push_back(result.map_err(|error| ScriptModuleFault {
                    id: request.id,
                    error,
                }));
        }
        step(runner, world);
    }
}

#[cfg(all(test, panic = "unwind"))]
#[test]
fn dispatch_restores_runner_on_host_unwind() {
    let mut app = App::new();
    RuntimeBridgeSession::open(app.world_mut().unwrap(), Default::default()).unwrap();
    let host = GuestScriptHost::new(app.world(), ScriptTransport::Value).unwrap();
    ScriptHostRunner::install(&mut app, host).unwrap();
    let world = app.world_mut().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ScriptHostRunner::dispatch(world, |_, _| panic!("host step failed"));
    }));
    assert!(result.is_err());
    assert!(world.contains_non_send::<ScriptHostRunner>());
}

#[cfg(all(test, panic = "unwind"))]
#[test]
fn guest_drop_panics_are_contained_and_reload_results_drop_oldest() {
    struct Guest(bool);
    impl GuestScriptModule for Guest {
        fn declared_grants(&self) -> ScriptGrantRequirements {
            Default::default()
        }
        fn step(
            &mut self,
            _: &GuestStepContext,
            _: &mut ScriptBridgeClient<'_>,
        ) -> Result<(), GuestScriptError> {
            Ok(())
        }
    }
    impl Drop for Guest {
        fn drop(&mut self) {
            assert!(!self.0, "guest destructor failed");
        }
    }
    let mut guest = ScriptModuleEntry::new(Box::new(Guest(true)), Default::default(), 0);
    guest.declare().unwrap();
    drop(guest);
    let mut app = App::new();
    RuntimeBridgeSession::open(app.world_mut().unwrap(), Default::default()).unwrap();
    let host = GuestScriptHost::new(app.world(), ScriptTransport::Value).unwrap();
    ScriptHostRunner::install(&mut app, host).unwrap();
    let world = app.world_mut().unwrap();
    for i in 0..=MAX_RELOAD_RESULTS {
        world.non_send_mut::<ScriptHostRunner>().queue_reload(
            ScriptModuleId::new(format!("guest{i}")).unwrap(),
            Box::new(Guest(i == 0)),
            Default::default(),
            0,
        );
    }
    ScriptHostRunner::dispatch(world, |runner, _| {
        let results: Vec<_> = runner.drain_reload_results().collect();
        assert_eq!(results.len(), MAX_RELOAD_RESULTS);
        assert_eq!(results[0].as_ref().unwrap_err().id.as_str(), "guest1");
    });
}
