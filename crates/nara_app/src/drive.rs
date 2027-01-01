use super::*;

impl App {
    pub fn set_runner(
        &mut self,
        runner: impl FnOnce(App) -> Result<AppExit, AppRunError> + 'static,
    ) -> &mut Self {
        self.bump_configuration();
        self.runner = Some(Box::new(runner));
        self
    }

    /// Runs the selected platform runner or one frame when no runner is installed.
    pub fn run(&mut self) -> Result<AppExit, AppRunError> {
        if self.active_plugin_hook.is_some() {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        if let Some(runner) = self.runner.take() {
            return runner(std::mem::take(self));
        }
        Ok(self.update()?.exit.unwrap_or_default())
    }

    pub fn update(&mut self) -> Result<AppFrameOutcome, AppRunError> {
        let now = Instant::now();
        let delta = self
            .previous_update
            .replace(now)
            .map_or(Duration::ZERO, |previous| {
                now.saturating_duration_since(previous)
            });
        self.update_with_delta(delta)
    }

    pub fn update_with_delta(&mut self, delta: Duration) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(delta, FrameDrive::Elapsed { paused: false }, true)
    }

    /// Runs a display frame with zero elapsed time and preserves any fixed-step debt.
    /// `paused` selects the display schedules for this frame independently of the time settings.
    pub fn update_display_boundary(
        &mut self,
        paused: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(Duration::ZERO, FrameDrive::DisplayBoundary { paused }, true)
    }

    /// Runs a presentation-only display frame advancing `RealTime` and `VirtualTime` by `delta`
    /// without stepping `FixedUpdate` or mutating `FixedTime` debt or remainder.
    ///
    /// Use this for rollback/networked hosts where fixed simulation ticks are stepped explicitly
    /// by the session runner while local presentation systems (camera blends, UI, VFX) still
    /// advance at display cadence.
    pub fn update_display_frame(
        &mut self,
        delta: Duration,
        paused: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(delta, FrameDrive::Presentation { paused }, true)
    }

    /// Runs one fixed tick with service polling, intent, state transitions, and frame cleanup.
    /// Any elapsed-time debt is preserved.
    pub fn step_fixed(&mut self, delta: Duration) -> Result<AppFrameOutcome, AppRunError> {
        self.step_fixed_batch(delta, NonZeroU32::MIN)
    }

    /// Runs exact fixed steps as one headless frame, preserving elapsed-time debt.
    /// [`CoreStage::TaskUpdate`], frame intent, frame state transitions, and frame cleanup
    /// run once. Fixed states and messages advance per tick. An exit request stops the batch
    /// after the current tick. A closed fixed-tick gate returns a paused status with the
    /// completed prefix. Retry the remaining steps once the gate opens.
    ///
    /// The batch runs [`FixedPreStep`] and [`CoreStage::FixedUpdate`] without `PreUpdate` or
    /// `Update`. Use [`Self::add_fixed_message`] and [`Self::insert_fixed_state`] for gameplay
    /// that must remain deterministic across display frame rates or rollback.
    pub fn step_fixed_batch(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_fixed_batch(delta, steps, true)
    }

    /// Replays an exact recorded frame, including frame intent, transitions, and cleanup.
    /// Live service updates are reserved for [`Self::step_fixed_batch`] and display frames.
    pub fn replay_fixed_frame(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_fixed_batch(delta, steps, false)
    }

    /// Reproduces an empty frame boundary with zero elapsed time and no live services.
    pub fn advance_simulation_frame_boundary(
        &mut self,
        paused: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(
            Duration::ZERO,
            FrameDrive::DisplayBoundary { paused },
            false,
        )
    }

    fn drive_fixed_batch(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        if delta.is_zero() {
            return Err(FixedTimeError::ZeroStep.into());
        }
        self.drive_headless(
            delta,
            FrameDrive::Exact {
                step: delta,
                count: steps,
            },
            poll_services,
        )
    }

    /// Checks the restored clocks for an elapsed or exact frame and returns the next fixed tick.
    /// This check leaves the app and its fault reporter untouched.
    pub fn validate_fixed_frame_resume(
        &self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<u64, AppRunError> {
        self.check_open()?;
        let time = time::FrameTime::resume(&self.world, delta, steps)?;
        Ok(time.next_fixed_tick())
    }

    /// Finishes a checkpointed elapsed or exact frame with the requested ticks and frame cleanup.
    /// Restore the clocks and simulation from a completed fixed tick before frame cleanup.
    /// Elapsed ticks consume the frame's pending time. Exact ticks advance the frame's clocks
    /// using the original batch step and preserve elapsed-time debt. Both skip frame intent,
    /// frame-scoped state transitions and variable-rate schedules. An incompatible checkpoint
    /// returns a time error before any resume schedules run.
    pub fn resume_fixed_frame(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.check_open()?;
        let mut time = time::FrameTime::resume(&self.world, delta, steps)?;
        let starting = self.generation.is_none();
        self.start()?;
        if starting {
            time = time::FrameTime::resume(&self.world, delta, steps)?;
        }
        self.run_planned_frame(time, Instant::now(), None, |_, _| {})
            .map_err(|error| {
                AppRunError::managed_runtime_fault(&self.reporter.record(RuntimeFault::app(error)))
            })
    }

    fn drive_headless(
        &mut self,
        delta: Duration,
        drive: FrameDrive,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.start()?;
        self.run_frame(delta, drive, poll_services)
            .map_err(|error| {
                AppRunError::managed_runtime_fault(&self.reporter.record(RuntimeFault::app(error)))
            })
    }

    pub(super) fn start(&mut self) -> Result<RuntimeGeneration, AppRunError> {
        if self.active_plugin_hook.is_some() {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        self.check_open()?;
        if let Some(fault) = self.reporter.fault_ref() {
            return Err(AppRunError::managed_runtime_fault(fault));
        }
        if let Some(generation) = self.generation {
            self.check_health()
                .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
            return Ok(generation);
        }
        if let Err(error) = self.finish_configuration() {
            return Err(self.fail_configuration(error).into());
        }
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        let generation = RuntimeGeneration::allocate()?;
        self.bump_configuration();
        self.generation = Some(generation);
        self.world.insert_resource(generation);
        {
            let _scope = self.reporter.scope();
            for observer in std::mem::take(&mut self.observers) {
                self.world.spawn(observer);
                if self.reporter.fault_ref().is_some() {
                    break;
                }
            }
            self.world.flush();
        }
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        for stage in StartupStage::ALL {
            self.run_schedule(stage)
                .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        }
        self.enter_initial_states()?;
        crate::pause::project(&mut self.world);
        time::FrameTime::plan(
            &self.world,
            Duration::ZERO,
            FrameDrive::Elapsed { paused: false },
        )
        .map_err(|error| self.reporter.record(RuntimeFault::app(error.into())))
        .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        Ok(generation)
    }

    pub(super) fn check_health(&self) -> Result<(), RuntimeFault> {
        if let Some(fault) = self.reporter.fault() {
            return Err(fault);
        }
        for (_, validate) in &self.validators {
            validate(&self.world, self.generation).map_err(|fault| self.reporter.record(fault))?;
        }
        match self.reporter.fault() {
            Some(fault) => Err(fault),
            None => Ok(()),
        }
    }

    pub(super) fn run_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<(), RuntimeFault> {
        self.with_runtime_schedule(schedule, |app, schedule| {
            execute_runtime_schedule(&mut app.world, schedule)
        })
    }

    pub(super) fn with_runtime_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
        run: impl FnOnce(&mut Self, &mut Schedule) -> Result<(), RuntimeFault>,
    ) -> Result<(), RuntimeFault> {
        self.check_health()?;
        let label = schedule.intern();
        if self
            .get_schedule(label)
            .is_some_and(|schedule| !execution::ScheduleExecution::is_prepared(schedule))
        {
            self.prepare_schedule(label);
        }
        let lifecycle = self
            .schedule_execution
            .get(&label)
            .filter(|execution| execution.is_lifecycle())
            .cloned();
        let _scope = self.reporter.scope();
        let Some(schedule) = self
            .world
            .get_resource_mut::<Schedules>()
            .and_then(|mut schedules| schedules.remove_temporarily(label))
        else {
            if lifecycle.is_some() && !self.is_state_schedule(label) {
                return Err(self.reporter.record(RuntimeFault::app(
                    PluginError::from(ScheduleGraphError::Missing { schedule: label }).into(),
                )));
            }
            return self.check_health();
        };
        let mut scope = RuntimeScheduleScope {
            app: self,
            schedule: None,
        };
        let result = (|| {
            let _permit = lifecycle
                .as_ref()
                .map(execution::ScheduleExecution::enter_lifecycle);
            let schedule = scope.schedule.insert(schedule);
            initialize_runtime_schedule(&mut scope.app.world, schedule, label)?;
            scope.app.check_health()?;
            run(scope.app, schedule)
        })();
        drop(scope);
        result.map_err(|fault| self.reporter.record(fault))?;
        self.check_health()
    }

    pub(super) fn run_frame(
        &mut self,
        delta: Duration,
        drive: FrameDrive,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.run_frame_with_start(delta, drive, poll_services, |_, _| {})
    }

    pub(super) fn run_frame_with_start(
        &mut self,
        delta: Duration,
        drive: FrameDrive,
        poll_services: bool,
        on_start: impl FnOnce(&mut World, &time::FrameTime),
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        let started_at = Instant::now();
        crate::pause::project(&mut self.world);
        let time = time::FrameTime::plan(&self.world, delta, drive)?;
        self.run_planned_frame(
            time,
            started_at,
            poll_services.then_some((delta, drive)),
            on_start,
        )
    }

    fn run_planned_frame(
        &mut self,
        mut time: time::FrameTime,
        started_at: Instant,
        service_sample: Option<(Duration, FrameDrive)>,
        on_start: impl FnOnce(&mut World, &time::FrameTime),
    ) -> Result<AppFrameOutcome, AppRunError> {
        let poll_services = service_sample.is_some();
        let mut run_services = poll_services;
        if time.steps > 0 && !self.fixed_tick_admitted() {
            if let Some((delta, drive)) = service_sample {
                // Services consume this drive's host sample even when simulation stays blocked.
                time.sample_services(&mut self.world)?;
                self.frame_schedule(CoreStage::TaskUpdate)?;
                run_services = false;
                time = time::FrameTime::plan_sample(&self.world, delta, drive, true)?;
            }
            if !self.fixed_tick_admitted() {
                let mut outcome = self.blocked_fixed_outcome()?;
                if poll_services {
                    outcome.exit = time::get_mut::<AppExitRequests>(&mut self.world)?.0.take();
                }
                return Ok(outcome);
            }
        }
        time.start(&mut self.world, started_at, !poll_services)?;
        on_start(&mut self.world, &time);
        #[cfg(feature = "telemetry")]
        crate::RuntimeTelemetry::open(&mut self.world);
        #[cfg(feature = "profiling")]
        let _profile = profiling::frame_span(&self.world).entered();
        let status = if time.resuming {
            self.run_fixed_ticks(&mut time, false)?
        } else if time.is_exact() {
            let intent = (|| {
                if run_services {
                    self.frame_schedule(CoreStage::TaskUpdate)?;
                }
                self.frame_schedule(FrameIntent)
            })();
            if let Err(error) = intent {
                let _ = time.settle(&mut self.world);
                return Err(error);
            }
            self.run_fixed_ticks(&mut time, true)?
        } else {
            let mut status = RuntimeFrameStatus::default();
            for stage in CoreStage::ALL {
                if !run_services && stage == CoreStage::TaskUpdate {
                    continue;
                }
                if stage == CoreStage::FixedUpdate {
                    status = self.run_fixed_ticks(&mut time, true)?;
                } else if !time.paused || stage.runs_while_paused() {
                    #[cfg(feature = "profiling")]
                    let _phase = match stage {
                        CoreStage::Update => tracing::info_span!("nara.runtime.update"),
                        CoreStage::PostUpdate => tracing::info_span!("nara.runtime.post_update"),
                        CoreStage::Extract => tracing::info_span!("nara.runtime.extract"),
                        _ => tracing::Span::none(),
                    }
                    .entered();
                    self.frame_schedule(stage)?;
                    if stage == CoreStage::PreUpdate {
                        self.frame_schedule(FrameIntent)?;
                    }
                }
            }
            status
        };
        *time::get_mut::<RuntimeFrameStatus>(&mut self.world)? = status;
        self.frame_schedule(FrameCleanup)?;
        #[cfg(feature = "telemetry")]
        crate::RuntimeTelemetry::finish(&mut self.world, started_at);
        let exit = time::get_mut::<AppExitRequests>(&mut self.world)?.0.take();
        let _scope = self.reporter.scope();
        self.world.clear_trackers();
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        Ok(AppFrameOutcome { exit, status })
    }

    fn run_fixed_ticks(
        &mut self,
        time: &mut time::FrameTime,
        transition_frame: bool,
    ) -> Result<RuntimeFrameStatus, AppRunError> {
        let result = (|| {
            if transition_frame && !time.paused {
                self.frame_schedule(StateTransition)?;
                self.transition_states(StateCadence::Frame)?;
            }
            for _ in 0..time.steps {
                if !self.fixed_tick_admitted() {
                    time.paused = true;
                    break;
                }
                if time::get::<AppExitRequests>(&self.world)?
                    .requested()
                    .is_some()
                {
                    break;
                }
                self.run_fixed_tick(|world| time.advance_fixed(world))?;
            }
            Ok::<(), AppRunError>(())
        })();
        let settled = time.settle(&mut self.world);
        result?;
        Ok(settled?)
    }

    pub(super) fn run_fixed_tick(
        &mut self,
        advance: impl FnOnce(&mut World) -> Result<(), TimeFrameError>,
    ) -> Result<(), AppRunError> {
        #[cfg(feature = "telemetry")]
        let fixed_start = Instant::now();
        // Hold the validated schedule before publishing the clock and across tick hooks.
        self.with_runtime_schedule(CoreStage::FixedUpdate, |app, fixed_update| {
            app.with_runtime_schedule(FixedPreStep, |app, schedule| {
                advance(&mut app.world).map_err(|error| RuntimeFault::app(error.into()))?;
                #[cfg(feature = "telemetry")]
                crate::RuntimeTelemetry::step(&mut app.world);
                execute_runtime_schedule(&mut app.world, schedule)
            })?;
            app.transition_states(StateCadence::Fixed)
                .map_err(RuntimeFault::app)?;
            crate::profile_scope!("nara.runtime.fixed_update");
            execute_runtime_schedule(&mut app.world, fixed_update)
        })
        .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        if !self.fixed_message_types.is_empty() {
            self.frame_schedule(FixedMessageCleanup)?;
        }
        for commit in &self.fixed_commits {
            commit(&mut self.world);
        }
        #[cfg(feature = "telemetry")]
        crate::RuntimeTelemetry::end_step(&mut self.world, fixed_start);
        Ok(())
    }

    /// Register a read-only capacity check before clock advancement and fixed input.
    /// A blocked boundary ends the batch with only completed steps counted.
    pub fn add_fixed_tick_gate(&mut self, gate: fn(&World) -> bool) {
        self.bump_configuration();
        self.fixed_gates.push(gate);
    }

    pub fn fixed_tick_admitted(&self) -> bool {
        self.fixed_gates.iter().all(|gate| gate(&self.world))
    }

    pub(super) fn frame_schedule(&mut self, stage: impl ScheduleLabel) -> Result<(), AppRunError> {
        self.run_schedule(stage)
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))
    }

    pub(super) fn drive_close(&mut self) {
        let _scope = self.reporter.scope();
        self.close.drive(&mut self.world, &self.plugins);
    }

    pub(super) fn finish_close(&mut self) {
        let _scope = self.reporter.scope();
        self.close.finish(&mut self.world, &self.plugins);
    }
}

fn execute_runtime_schedule(
    world: &mut World,
    schedule: &mut Schedule,
) -> Result<(), RuntimeFault> {
    #[cfg(feature = "profiling")]
    let _profile = profiling::stage_span(world, schedule.label()).entered();
    schedule.run(world);
    require_runtime_schedules(world)
}

fn initialize_runtime_schedule(
    world: &mut World,
    schedule: &mut Schedule,
    label: InternedScheduleLabel,
) -> Result<(), RuntimeFault> {
    initialize_disabled_queries(world, schedule);
    let initialized = schedule.initialize(world).map_err(|error| {
        RuntimeFault::app(
            PluginError::from(ScheduleGraphError::BuildFailed {
                schedule: label,
                message: error.to_string(schedule.graph(), world),
            })
            .into(),
        )
    });
    require_runtime_schedules(world)?;
    initialized.map(|_| ())
}

fn require_runtime_schedules(world: &mut World) -> Result<(), RuntimeFault> {
    if world.contains_resource::<Schedules>() {
        return Ok(());
    }
    world.init_resource::<Schedules>();
    Err(RuntimeFault::engine(
        RuntimeFaultKind::RuntimeAuthority,
        "nara.app.schedules-removed",
    ))
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::{
        AppExit, FixedCatchUpPolicy, FixedTime, RuntimeTimeContinuation, RuntimeTimeSettings,
    };
    #[derive(nara_ecs::Resource, Default)]
    struct Pump(usize);
    #[test]
    fn blocked_live_drives_pump_once_and_deliver_exit() {
        for release in [false, true] {
            let mut app = App::new();
            app.init_resource::<Pump>().unwrap();
            app.add_systems(CoreStage::TaskUpdate, |mut p: nara_ecs::ResMut<Pump>| {
                p.0 += 1
            })
            .unwrap();
            if release {
                app.add_fixed_tick_gate(|w| w.resource::<Pump>().0 > 0);
            } else {
                app.add_fixed_tick_gate(|_| false);
                app.world.resource_mut::<AppExitRequests>().request_exit();
            }
            let outcome = app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            assert_eq!(outcome.status.fixed_steps, u32::from(release));
            assert_eq!(outcome.exit, (!release).then_some(AppExit::Requested));
            assert_eq!(app.world.resource::<Pump>().0, 1);
        }
    }
    #[test]
    fn replay_bypasses_the_service_pump_and_elapsed_gate_rechecks_it_once() {
        let mut app = App::new();
        app.init_resource::<Pump>().unwrap();
        app.add_systems(CoreStage::TaskUpdate, |mut p: nara_ecs::ResMut<Pump>| {
            p.0 += 1
        })
        .unwrap();
        app.add_fixed_tick_gate(|w| w.resource::<Pump>().0 > 0);
        let step = FixedTime::DEFAULT_TIMESTEP;
        assert_eq!(
            app.replay_fixed_frame(step, NonZeroU32::MIN)
                .unwrap()
                .status
                .fixed_steps,
            0
        );
        assert_eq!(app.world.resource::<Pump>().0, 0);
        assert_eq!(app.update_with_delta(step).unwrap().status.fixed_steps, 1);
        assert_eq!(app.world.resource::<Pump>().0, 1);
    }
    #[test]
    fn interrupted_batch_is_resumable_without_charging_settled_debt() {
        let mut app = App::new();
        let step = Duration::from_millis(10);
        app.world.insert_resource(
            FixedTime::new(step)
                .unwrap()
                .with_max_steps_per_frame(4)
                .unwrap()
                .with_max_debt_steps(1)
                .unwrap()
                .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
        );
        app.add_fixed_tick_gate(|w| {
            w.resource::<FixedTime>().tick() != 1 || w.contains_resource::<Pump>()
        });
        let outcome = app.update_with_delta(step * 5).unwrap();
        assert_eq!(outcome.status.fixed_steps, 1);
        let fixed = app.world.resource::<FixedTime>();
        let continuation = RuntimeTimeContinuation::from_clocks(
            app.world.resource::<RuntimeTimeSettings>(),
            fixed,
        )
        .unwrap();
        assert_eq!(continuation.debt(), step);
        assert_eq!(continuation.unfinished_steps(), 3);
        let clock = app.capture_fixed_clock().unwrap();
        assert_eq!(
            crate::FixedClockSnapshot::try_from_parts(clock.parts()).unwrap(),
            clock
        );
        continuation.apply(&mut app.world).unwrap();
        app.world.insert_resource(Pump::default());
        assert_eq!(
            app.update_with_delta(step * 2).unwrap().status.fixed_steps,
            4
        );
        assert_eq!(
            app.update_with_delta(Duration::ZERO)
                .unwrap()
                .status
                .fixed_tick,
            7
        );
    }

    #[test]
    fn service_samples_are_fresh_and_unlock_does_not_advance_twice() {
        #[derive(Default, nara_ecs::Resource)]
        struct Samples(Vec<(u64, Duration)>);
        let mut app = App::new();
        app.init_resource::<Samples>().unwrap();
        app.add_fixed_tick_gate(|w| w.resource::<Samples>().0.len() >= 3);
        app.add_systems(
            CoreStage::TaskUpdate,
            |t: nara_ecs::Res<RealTime>, mut samples: nara_ecs::ResMut<Samples>| {
                samples.0.push((t.frame, t.delta))
            },
        )
        .unwrap();
        let dt = FixedTime::DEFAULT_TIMESTEP;
        for i in 1..=3 {
            let status = app.update_with_delta(dt * i).unwrap().status;
            assert_eq!(status.fixed_steps, if i == 3 { 3 } else { 0 });
            assert_eq!(
                app.world.resource::<VirtualTime>().elapsed,
                if i == 3 { dt * 3 } else { Duration::ZERO }
            );
        }
        assert_eq!(
            app.world.resource::<Samples>().0,
            [(1, dt), (2, dt * 2), (3, dt * 3)]
        );
        assert_eq!(app.world.resource::<RealTime>().elapsed, dt * 6);
    }
    #[test]
    fn opening_gate_replans_replaced_clocks_and_reports_missing_clocks() {
        for remove in 0..4 {
            let mut app = App::new();
            app.add_fixed_tick_gate(|w| w.contains_resource::<Pump>());
            let dt = FixedTime::DEFAULT_TIMESTEP;
            app.add_systems(CoreStage::TaskUpdate, move |w: &mut World| {
                w.init_resource::<Pump>();
                match remove {
                    0 => {
                        w.remove_resource::<RealTime>();
                    }
                    1 => {
                        w.remove_resource::<VirtualTime>();
                    }
                    2 => {
                        w.remove_resource::<FixedTime>();
                    }
                    _ => w.insert_resource(FixedTime::new(dt * 2).unwrap()),
                }
            })
            .unwrap();
            let outcome = app.update_with_delta(dt * 2);
            if remove == 3 {
                assert_eq!(outcome.unwrap().status.fixed_steps, 1);
            } else {
                assert!(matches!(
                    outcome,
                    Err(AppRunError::ManagedRuntime {
                        kind: RuntimeFaultKind::AppFrame,
                        ..
                    })
                ));
                let fault = app.reporter.fault_ref().unwrap();
                let expected = [
                    std::any::type_name::<RealTime>(),
                    std::any::type_name::<VirtualTime>(),
                    std::any::type_name::<FixedTime>(),
                ][remove];
                assert!(
                    matches!(fault.app_error(),Some(AppRunError::Time{error:TimeFrameError::MissingResource{resource}}) if *resource==expected)
                );
            }
        }
    }
    #[test]
    fn paused_exact_and_repeated_interruptions_round_trip_reservations() {
        let mut app = App::new();
        let dt = Duration::from_millis(10);
        app.world.insert_resource(
            FixedTime::new(dt)
                .unwrap()
                .with_max_steps_per_frame(4)
                .unwrap()
                .with_max_debt_steps(4)
                .unwrap()
                .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
        );
        app.init_resource::<Pump>().unwrap();
        app.add_fixed_tick_gate(|w| {
            w.resource::<FixedTime>().tick() < w.resource::<Pump>().0 as u64
        });
        let verify = |app: &App, unfinished, debt| {
            let snapshot = app.capture_fixed_clock().unwrap();
            assert_eq!(snapshot.time().unfinished_steps(), unfinished);
            assert_eq!(snapshot.time().debt(), debt);
            assert_eq!(
                crate::FixedClockSnapshot::try_from_parts(snapshot.parts()).unwrap(),
                snapshot
            );
        };
        for tick in 1..=2 {
            app.world.resource_mut::<Pump>().0 = tick;
            app.update_with_delta(if tick == 1 { dt * 3 } else { dt })
                .unwrap();
            verify(&app, 2, Duration::ZERO);
            app.run_frame(
                Duration::ZERO,
                FrameDrive::DisplayBoundary { paused: true },
                true,
            )
            .unwrap();
            verify(&app, 2, Duration::ZERO);
        }
        app.world.resource_mut::<Pump>().0 = 20;
        app.update_with_delta(dt * 4).unwrap();
        verify(&app, 0, dt * 2);
        app.step_fixed(dt).unwrap();
        verify(&app, 0, dt * 2);
    }
}
