use super::*;

struct PluginHookGuard<'a>(&'a mut App);

impl<'a> PluginHookGuard<'a> {
    fn enter(app: &'a mut App, id: PluginId) -> Self {
        debug_assert!(app.active_plugin_hook.is_none());
        app.active_plugin_hook = Some(id);
        Self(app)
    }
}

impl Drop for PluginHookGuard<'_> {
    fn drop(&mut self) {
        self.0.active_plugin_hook = None;
    }
}

impl App {
    pub const fn world(&self) -> &World {
        &self.world
    }

    pub fn world_mut(&mut self) -> Result<&mut World, PluginError> {
        self.check_open()?;
        // A caller can change structural resources or schedules through this borrow.
        if self.generation.is_none() {
            self.bump_configuration();
        }
        let labels: Vec<_> = self
            .world
            .get_resource::<Schedules>()
            .into_iter()
            .flat_map(|schedules| {
                schedules
                    .iter()
                    .filter(|(_, schedule)| !execution::ScheduleExecution::is_prepared(schedule))
                    .map(|(_, schedule)| schedule.label())
            })
            .collect();
        for label in labels {
            self.prepare_schedule(label);
        }
        Ok(&mut self.world)
    }

    /// Adds a cross-crate component requirement during plugin setup. An existing requirement
    /// is accepted, even if entities already use it.
    pub fn register_required_components<T: Component, R: Component + Default>(
        &mut self,
        plugin: PluginId,
    ) -> Result<(), PluginError> {
        let world = self.world_mut()?;
        let already_required = world.components().component_id::<R>().is_some_and(|id| {
            world
                .get_required_components::<T>()
                .is_some_and(|required| required.iter_ids().any(|required| required == id))
        });
        if already_required {
            return Ok(());
        }
        match world.try_register_required_components::<T, R>() {
            Ok(()) | Err(RequiredComponentsError::DuplicateRegistration(..)) => Ok(()),
            Err(error) => Err(PluginError::SetupFailed {
                plugin,
                message: format!(
                    "{} requires {}: {error}",
                    type_name::<T>(),
                    type_name::<R>()
                ),
            }),
        }
    }

    pub fn insert_resource<R: Resource>(&mut self, resource: R) -> Result<&mut Self, PluginError> {
        self.world_mut()?.insert_resource(resource);
        self.ambiguity.register_resource::<R>();
        Ok(self)
    }

    pub fn init_resource<R: Resource + FromWorld>(&mut self) -> Result<&mut Self, PluginError> {
        self.world_mut()?.init_resource::<R>();
        self.ambiguity.register_resource::<R>();
        Ok(self)
    }

    /// Registers a message resource and advances its buffers in [`FrameCleanupSet::AdvanceMessages`].
    pub fn add_message<M: Message>(&mut self) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        let message_type = TypeId::of::<M>();
        if self.fixed_message_types.contains(&message_type) {
            return Err(PluginError::MessageCadenceConflict {
                message: type_name::<M>(),
            });
        }
        let first = self.message_types.is_empty();
        if self.message_types.insert(message_type) {
            MessageRegistry::register_message::<M>(&mut self.world);
            if first {
                self.add_systems(
                    FrameCleanup,
                    message_update_system.in_set(FrameCleanupSet::AdvanceMessages),
                )?;
            }
        }
        Ok(self)
    }

    /// Registers a message resource whose buffers advance after each fixed tick.
    /// A message written during a tick remains readable through the next tick, and each
    /// `MessageReader` delivers it once. Use one cadence per message type.
    pub fn add_fixed_message<M: Message>(&mut self) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        let message_type = TypeId::of::<M>();
        if self.message_types.contains(&message_type) {
            return Err(PluginError::MessageCadenceConflict {
                message: type_name::<M>(),
            });
        }
        if self.fixed_message_types.insert(message_type) {
            self.world.init_resource::<Messages<M>>();
            self.fixed_registration_generation += 1;
            self.clear_fixed_messages.push(|world| {
                if let Some(mut messages) = world.get_resource_mut::<Messages<M>>() {
                    messages.clear();
                }
            });
            self.add_systems(
                FixedMessageCleanup,
                (|messages: Option<ResMut<Messages<M>>>| {
                    if let Some(mut messages) = messages.filter(|messages| !messages.is_empty()) {
                        messages.bypass_change_detection().update();
                    }
                })
                .in_set(FixedMessageCommit::Rotate),
            )?;
        }
        Ok(self)
    }

    pub fn add_systems<M>(
        &mut self,
        schedule: impl ScheduleLabel,
        systems: impl IntoScheduleConfigs<ScheduleSystem, M>,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        let label = schedule.intern();
        let names = ambiguity::Registration::new::<M>(&systems);
        self.add_registered_systems(label, systems.into_configs(), names);
        Ok(self)
    }

    pub fn configure_sets<M>(
        &mut self,
        schedule: impl ScheduleLabel,
        sets: impl IntoScheduleConfigs<InternedSystemSet, M>,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        let label = schedule.intern();
        self.schedule_entry(label).configure_sets(sets);
        Ok(self)
    }

    /// Registers an [`IntoAppObserver`]. Use a typed observer system for nested direct
    /// `world.trigger` calls across apps. Raw `Observer` values do not support this nesting.
    pub fn add_observer<M>(
        &mut self,
        observer: impl IntoAppObserver<M>,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        self.observers
            .push(observer.into_app_observer(self.reporter.clone()));
        Ok(self)
    }

    pub fn init_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        self.schedule_entry(schedule.intern());
        Ok(self)
    }

    /// Initializes this schedule's systems and run conditions without default entity filters.
    /// Explicit query filters still apply, and other schedules retain their default filters.
    pub fn include_disabled_entities_in_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        let label = schedule.intern();
        self.world
            .get_resource_or_init::<IncludeDisabledSchedules>()
            .0
            .insert(label);
        self.schedule_entry(label);
        Ok(self)
    }

    pub fn set_schedule_build_settings(
        &mut self,
        schedule: impl ScheduleLabel,
        settings: ScheduleBuildSettings,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        ambiguity::set_settings(self.schedule_entry(schedule.intern()), settings);
        Ok(self)
    }

    pub fn set_schedule_apply_final_deferred(
        &mut self,
        schedule: impl ScheduleLabel,
        apply: bool,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        let schedule = schedule.intern();
        self.final_deferred.insert(schedule, apply);
        self.schedule_entry(schedule)
            .set_apply_final_deferred(apply);
        Ok(self)
    }

    pub fn get_schedule(&self, schedule: impl ScheduleLabel) -> Option<&Schedule> {
        self.world.get_resource::<Schedules>()?.get(schedule)
    }

    pub fn get_schedule_mut(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<Option<&mut Schedule>, PluginError> {
        self.begin_configuration_edit()?;
        Ok(self.schedules_mut().get_mut(schedule))
    }

    pub(super) fn schedules_mut(&mut self) -> &mut Schedules {
        self.world.get_resource_or_init::<Schedules>().into_inner()
    }

    pub(super) fn prepare_schedule(&mut self, label: InternedScheduleLabel) {
        let execution = self.schedule_execution.entry(label).or_insert_with(|| {
            execution::ScheduleExecution::new(
                self.reporter.clone(),
                states::is_state_schedule(&self.state_drivers, label),
            )
        });
        if let Some(mut schedules) = self.world.get_resource_mut::<Schedules>()
            && let Some(schedule) = schedules.get_mut(label)
        {
            execution.prepare(schedule);
            if execution.is_lifecycle() {
                self.execution_profile
                    .configure_executor(schedule, execution.clone());
                if let Some(&apply) = self.final_deferred.get(&label) {
                    schedule.set_apply_final_deferred(apply);
                }
            }
        }
    }

    /// Plans and builds a batch of plugins. Ordering considers this batch and installed plugins.
    ///
    /// Optional plugins with missing prerequisites are skipped for this installation. Group an
    /// optional plugin and its prerequisites in one call to activate them together. Adding a
    /// plugin that was required to run before an already built plugin returns a planning error.
    pub fn add_plugins<M>(
        &mut self,
        inputs: impl Plugins<M>,
    ) -> Result<&mut Self, AddPluginsError> {
        let plan = plugin::plan(self, inputs)?;
        self.commit_plan(plan)
    }

    /// Resolves groups and dependencies without running factories, preflight or build.
    pub fn plan_plugins<M>(
        &self,
        plugins: impl PluginSource<M>,
    ) -> Result<PluginPlan, PluginError> {
        Ok(plugin::plan(self, plugins)?)
    }

    /// Consumes a plan. A foreign or stale plan is rejected before any factory runs.
    pub fn install_plan(&mut self, plan: PluginPlan) -> Result<&mut Self, PluginError> {
        Ok(self.commit_plan(plan)?)
    }

    fn commit_plan(&mut self, plan: PluginPlan) -> Result<&mut Self, AddPluginsError> {
        let plugins = plan.prepare(self)?;
        let entries: Vec<_> = self
            .plugins
            .iter()
            .chain(&plugins)
            .map(|installed| installed.entry)
            .collect();
        for (index, installed) in plugins.into_iter().enumerate() {
            let id = installed.entry.plugin_id();
            let context = PluginPreflightContext {
                entries: &entries,
                world: &self.world,
            };
            if let Err(error) = plugin::run_hook(id, PluginHook::Preflight, || {
                installed.plugin.preflight(&context)
            }) {
                if index == 0 {
                    return Err(error.into());
                }
                let error = PluginError::CommittedPreflightRejected {
                    plugin: id,
                    source: Box::new(error),
                };
                return Err(self.fail_configuration(error).into());
            }
            let plugin = installed.plugin.clone();
            self.bump_configuration();
            self.plugins.push(installed);
            let result = plugin::run_hook(id, PluginHook::Build, || {
                let guard = PluginHookGuard::enter(self, id);
                plugin.build(guard.0)
            });
            if let Err(error) = result {
                return Err(self.fail_configuration(error).into());
            }
        }
        Ok(self)
    }

    pub fn add_plugin<P: Plugin>(&mut self, plugin: P) -> Result<&mut Self, AddPluginsError> {
        self.add_plugins(plugin)
    }

    pub fn has_plugin(&self, id: PluginId) -> bool {
        self.plugins
            .iter()
            .any(|plugin| plugin.entry.plugin_id() == id)
    }

    pub fn installed_plugins(&self) -> impl Iterator<Item = PluginDeclaration> + '_ {
        self.plugins
            .iter()
            .map(|plugin| *plugin.entry.declaration())
    }

    pub fn register_runtime_validator(
        &mut self,
        plugin: PluginId,
        validator: Arc<RuntimeValidator>,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        if self.validators.iter().any(|(owner, _)| *owner == plugin) {
            return Err(PluginError::SetupFailed {
                plugin,
                message: "a runtime validator is already registered for this plugin".to_owned(),
            });
        }
        self.validators.push((plugin, validator));
        Ok(self)
    }

    pub fn register_close_participant(
        &mut self,
        id: RuntimeCloseParticipantId,
        participant: impl RuntimeCloseParticipant,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        self.close.register(id, participant)?;
        Ok(self)
    }

    pub const fn execution_profile(&self) -> ExecutionProfile {
        self.execution_profile
    }

    /// Selects the executor for startup, frame, and registered state lifecycle schedules.
    pub fn set_execution_profile(
        &mut self,
        profile: ExecutionProfile,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        self.execution_profile = profile;
        Ok(self)
    }

    pub fn finish(self) -> Result<RuntimeCloseEvidence, RuntimeRetirement> {
        RuntimeRetirement::new(self, true).finish()
    }

    pub(super) fn check_open(&self) -> Result<(), PluginError> {
        if let Some(error) = &self.configuration_error {
            return Err(error.clone());
        }
        if !self.close.is_open() {
            return Err(PluginError::LifecycleShutdown);
        }
        Ok(())
    }

    pub(super) fn bump_configuration(&mut self) {
        self.config_generation += 1;
    }

    pub(super) fn begin_configuration_edit(&mut self) -> Result<(), PluginError> {
        self.check_configuration()?;
        self.bump_configuration();
        Ok(())
    }

    pub(super) fn check_configuration(&self) -> Result<(), PluginError> {
        self.check_open()?;
        if self.generation.is_some() {
            return Err(PluginError::AppSealed);
        }
        Ok(())
    }

    pub(super) fn fail_configuration(&mut self, error: PluginError) -> PluginError {
        self.configuration_error = Some(error.clone());
        self.close.begin();
        self.drive_close();
        error
    }

    pub(super) fn finish_configuration(&mut self) -> Result<(), PluginError> {
        for index in 0..self.plugins.len() {
            let installed = &self.plugins[index];
            let plugin = installed.plugin.clone();
            let id = installed.entry.plugin_id();
            let result = plugin::run_hook(id, PluginHook::Finish, || {
                let guard = PluginHookGuard::enter(self, id);
                plugin.finish(guard.0)
            });
            result?;
        }
        self.execution_profile.validate()?;
        self.world
            .insert_resource(FallbackErrorHandler(runtime::handle_execution_error));
        let _scope = self.reporter.scope();
        for stage in [CoreStage::FixedUpdate, CoreStage::Cleanup] {
            let schedule = self
                .get_schedule(stage)
                .ok_or(ScheduleGraphError::Missing {
                    schedule: stage.intern(),
                })?;
            if !schedule.get_build_settings().auto_insert_apply_deferred {
                return Err(PluginError::ScheduleCompatibility { schedule: stage });
            }
        }
        let labels: Vec<_> = self
            .schedules_mut()
            .iter()
            .map(|(_, schedule)| schedule.label())
            .collect();
        for label in labels {
            self.prepare_schedule(label);
            let profile = self.execution_profile;
            let execution = self.schedule_execution[&label].clone();
            let apply_deferred = if label == CoreStage::FixedUpdate.intern()
                || label == CoreStage::Cleanup.intern()
            {
                Some(true)
            } else {
                self.final_deferred.get(&label).copied()
            };
            if let Ok(initialized) = self.world.try_schedule_scope(label, |world, schedule| {
                if execution.is_lifecycle() {
                    profile.configure_executor(schedule, execution);
                    if let Some(apply) = apply_deferred {
                        schedule.set_apply_final_deferred(apply);
                    }
                }
                initialize_disabled_queries(world, schedule);
                let result =
                    schedule
                        .initialize(world)
                        .map_err(|error| ScheduleGraphError::BuildFailed {
                            schedule: label,
                            message: self.ambiguity.build_error(&error, world, schedule),
                        });
                if !world.contains_resource::<Schedules>() {
                    world.init_resource::<Schedules>();
                    self.reporter.record(RuntimeFault::engine(
                        RuntimeFaultKind::RuntimeAuthority,
                        "nara.app.schedules-removed",
                    ));
                }
                result
            }) {
                initialized?;
            }
            if self.reporter.fault_ref().is_some() {
                break;
            }
        }
        Ok(())
    }
}
