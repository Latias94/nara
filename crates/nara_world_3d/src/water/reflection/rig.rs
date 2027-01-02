use super::*;
/// Runtime binding to a mirrored camera's image target.
#[derive(Clone, Copy, Debug, Component)]
#[require(Water3d)]
pub struct WaterPlanarReflection(pub Handle<RenderImage2d>);

/// Attach to a managed rig when another consumer needs its image even without visible water.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct AlwaysRenderPlanarReflection;

// Water-2A (P0-2): Shared across nara_world_3d and nara_post_process_3d via nara_render_data_3d.
pub use nara_render_data_3d::PlanarReflectionGuard;

#[derive(Debug, Component)]
#[component(clone_behavior = Ignore)]
pub(super) struct OwnedPlanarReflectionCamera {
    pub(super) image: Handle<RenderImage2d>,
    pub(super) view_id: RenderViewId,
    pub(super) manual: Weak<()>,
    pub(super) managed: bool,
}

impl OwnedPlanarReflectionCamera {
    pub(super) fn matches(&self, image: Handle<RenderImage2d>, view_id: RenderViewId) -> bool {
        self.image == image && self.view_id == view_id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
#[component(clone_behavior = Ignore)]
pub(super) struct ReflectionConsumer {
    pub(super) camera: Entity,
    pub(super) view: RenderViewId,
    pub(super) target: RenderTarget,
}

/// A persistent camera and image target for one planar reflection.
///
/// Spawn this component in an [`App`] with [`crate::World3dRenderPlugin`] for automatic
/// single-submission HDR reflection extraction, or call [`Self::prepare_reflection_view`]
/// directly when assembling a custom [`nara_render_core::RenderFrameBuilder`] batch.
#[derive(Clone, Debug, Component)]
// Discard observes the outgoing value even if Mut<T> replaced it since the last extraction.
#[component(clone_behavior = Ignore, on_insert = manage_reflection_camera, on_discard = manage_reflection_camera)]
pub struct WaterPlanarReflectionRig3d {
    pub refresh_policy: PlanarReflectionRefreshPolicy,
    /// Keeps a newly created camera alive until ECS takes ownership.
    _producer_lease: Arc<()>,
    pub plane_origin: Vec3,
    /// Unit length is recovered when planning. The normal points to the retained half-space.
    pub plane_normal: Vec3,
    /// Additional layers to omit from the reflection.
    pub reflection_layer_exclude: RenderLayers,
    pub target: RenderImagePacket,
    pub camera_entity: Entity,
    pub view_id: RenderViewId,
}

/// Producer components to manage explicitly instead of inheriting them from the main camera.
/// An opted-out component can also be omitted to suppress that input on the producer.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct PlanarReflectionEnvironmentOverrides {
    pub atmospheric_sky: bool,
    /// Manage the producer's [`Skybox`] and [`ProceduralSky`] together.
    pub skybox: bool,
    /// Manage the producer's [`EnvironmentMap`] and [`EnvironmentMapSource`] together.
    pub environment_map: bool,
    pub environment_settings: bool,
    pub fog: bool,
}

impl WaterPlanarReflectionRig3d {
    /// Allocates a persistent HDR reflection target, auxiliary camera entity, and view ID.
    /// Inserting the rig as an ECS component transfers camera cleanup to the render plugin.
    /// Keep a manual rig alive while using its camera. The next extraction retires a producer
    /// abandoned by its last handle. Keep the allocated image, camera and view ID together.
    pub fn create(
        world: &mut World,
        plane_origin: Vec3,
        plane_normal: Vec3,
        extent: Extent2d,
    ) -> Result<Self, PlanarReflectionError> {
        let image = RenderImage2d::allocate_handle()
            .map_err(|_| PlanarReflectionError::TargetAllocation)?;
        let target = RenderImagePacket::new(image, extent)
            .map_err(|_| PlanarReflectionError::TargetAllocation)?
            .with_hdr()
            .with_post_process_mode(PostProcessMode::Disabled);
        let view_id = RenderViewId::try_acquire().ok_or(PlanarReflectionError::TargetAllocation)?;
        let producer_lease = Arc::new(());
        let camera_entity = world
            .spawn((
                Camera {
                    enabled: false,
                    ..Camera::pbr_3d()
                },
                nara_render_3d::CameraShadows3d::Reduced {
                    max_cascade_resolution: 512,
                    local_shadows: false,
                },
                PlanarReflectionGuard,
                nara_render_data::InternalViewProducer,
                OwnedPlanarReflectionCamera {
                    image,
                    view_id,
                    manual: Arc::downgrade(&producer_lease),
                    managed: false,
                },
            ))
            .id();
        Ok(Self {
            _producer_lease: producer_lease,
            refresh_policy: Default::default(),
            plane_origin,
            plane_normal,
            reflection_layer_exclude: RenderLayers::NONE,
            target,
            camera_entity,
            view_id,
        })
    }
    /// Wraps a caller-managed camera, target, and view ID for manual
    /// [`Self::prepare_reflection_view`] batches without spawning an owned producer camera.
    pub fn from_manual_camera(
        plane_origin: Vec3,
        plane_normal: Vec3,
        target: RenderImagePacket,
        camera_entity: Entity,
        view_id: RenderViewId,
    ) -> Self {
        Self {
            refresh_policy: Default::default(),
            _producer_lease: Arc::new(()),
            plane_origin,
            plane_normal,
            reflection_layer_exclude: RenderLayers::NONE,
            target,
            camera_entity,
            view_id,
        }
    }

    #[must_use]
    pub fn with_reflection_layer_exclude(mut self, exclude: RenderLayers) -> Self {
        self.reflection_layer_exclude = exclude;
        self
    }

    #[must_use]
    pub fn with_refresh_policy(mut self, policy: PlanarReflectionRefreshPolicy) -> Self {
        self.refresh_policy = policy;
        self
    }
    pub fn set_refresh_policy(&mut self, policy: PlanarReflectionRefreshPolicy) {
        self.refresh_policy = policy;
    }
    pub fn refresh_policy(&self) -> PlanarReflectionRefreshPolicy {
        self.refresh_policy
    }

    /// Configures a receiver. Insert the returned binding on the water entity to exclude it
    /// from the producer view.
    pub fn bind_water(&mut self, water: &mut Water3d) -> WaterPlanarReflection {
        water.planar_reflection_flip_x = true;
        WaterPlanarReflection(self.target.image())
    }

    /// Configures the producer camera and records the exposure for the specified frame.
    /// Add the returned view, image target, and dependency to the same batch as `main`.
    /// On failure, omit all three from the batch so water falls back to its environment.
    pub fn prepare_reflection_view(
        &self,
        world: &mut World,
        main: &ExtractedView,
        generation: RenderFrameSourceGeneration,
        frame_index: u64,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        let plan = self.configure_producer_camera(world, main)?;
        world.resource_mut::<WaterPlanarReflections>().0.insert(
            plan.target.image(),
            PlanarReflection::Frame {
                consumer: main.id,
                generation,
                frame_index,
                exposure: plan.exposure_ev.exp2(),
            },
        );
        Ok(plan)
    }

    pub(super) fn prepare_extracted_reflection_view(
        &self,
        world: &mut World,
        main: &ExtractedView,
        plan: PlanarReflectionView3d,
        exclusions: CameraEntityExclusions3d,
        cache_history: bool,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        world
            .get_resource_or_init::<WaterPlanarReflections>()
            .remove(self.target.image());
        let plan = self.configure_producer_camera_with(world, main, plan, exclusions)?;
        world.resource_mut::<WaterPlanarReflections>().0.insert(
            plan.target.image(),
            PlanarReflection::Extracted {
                consumer: main.id,
                exposure: plan.exposure_ev.exp2(),
                cache_history,
            },
        );
        Ok(plan)
    }

    fn configure_producer_camera(
        &self,
        world: &mut World,
        main: &ExtractedView,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        world
            .get_resource_or_init::<WaterPlanarReflections>()
            .remove(self.target.image());
        let plan = plan_planar_reflection_view(world, main, self)?;
        let mut queries = world
            .remove_resource::<ManualReceivers>()
            .unwrap_or_default();
        let exclusions = reflection_exclusions(
            world,
            main,
            queries
                .0
                .iter(world)
                .filter_map(|(e, _, binding)| (binding.0 == self.target.image()).then_some(e)),
        );
        world.insert_resource(queries);
        let plan = self.configure_producer_camera_with(world, main, plan, exclusions)?;
        // Standalone packets bypass PublishViews. Only this manual path needs a component copy.
        let explicit = world
            .get::<PlanarReflectionEnvironmentOverrides>(self.camera_entity)
            .is_some_and(|overrides| overrides.fog);
        EnvironmentInheritance {
            world,
            main: main.camera_entity,
            producer: self.camera_entity,
        }
        .component::<Fog3d>(explicit);
        Ok(plan)
    }

    pub(super) fn configure_producer_camera_with(
        &self,
        world: &mut World,
        main: &ExtractedView,
        plan: PlanarReflectionView3d,
        exclusions: CameraEntityExclusions3d,
    ) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
        let main_camera = world
            .get::<Camera>(main.camera_entity)
            .filter(|c| c.pbr().is_some())
            .copied()
            .unwrap_or_else(Camera::pbr_3d);
        let config = main_camera.pbr().copied().unwrap_or_default();
        let geometry_cut = config
            .history_cut
            .into_iter()
            .chain(world.get::<CameraCut3d>(main.camera_entity).copied())
            .max_by_key(|cut| cut.revision());
        let lighting_cut = world
            .get::<CameraLightingCut3d>(main.camera_entity)
            .copied();
        let consumer = ReflectionConsumer {
            camera: main.camera_entity,
            view: main.id,
            target: main.target,
        };
        let mut producer = world
            .get_entity_mut(self.camera_entity)
            .map_err(|_| PlanarReflectionError::MissingCamera)?;
        let consumer_changed = producer
            .get::<ReflectionConsumer>()
            .is_some_and(|previous| *previous != consumer);
        let camera = Camera {
            enabled: false,
            target: plan.view.target,
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    exposure: plan.exposure_ev,
                    history_cut: None,
                    ..config
                },
            ),
            viewport: None,
            normalized_viewport: None,
            render_layers: plan.layers,
            ..main_camera
        };
        if let Some(projection) = main.mapping_3d().and_then(|m| m.view_to_clip_matrix()) {
            let range = crate::gpu::CameraDepthRange::along(projection, Vec3::NEG_Z);
            if producer.get::<crate::gpu::CameraDepthRange>() != Some(&range) {
                producer.insert(range);
            }
        }
        if producer.get::<Camera>() != Some(&camera) {
            producer.insert(camera);
        }
        if !producer.contains::<PlanarReflectionGuard>() {
            producer.insert(PlanarReflectionGuard);
        }
        if producer.get::<ReflectionConsumer>() != Some(&consumer) {
            producer.insert(consumer);
        }
        if producer.get::<CameraEntityExclusions3d>() != Some(&exclusions) {
            producer.insert(exclusions);
        }
        if consumer_changed {
            producer.insert((CameraCut3d::default(), CameraLightingCut3d::default()));
        } else {
            // Keep the last forwarded revisions as watermarks across extraction retries.
            if let Some(cut) = geometry_cut
                && producer
                    .get::<CameraCut3d>()
                    .is_none_or(|previous| previous.revision() < cut.revision())
            {
                producer.insert(cut);
            }
            if let Some(cut) = lighting_cut
                && producer
                    .get::<CameraLightingCut3d>()
                    .is_none_or(|previous| previous.revision() < cut.revision())
            {
                producer.insert(cut);
            }
        }
        if producer.contains::<AutoExposure3d>() || producer.contains::<TemporalJitter3d>() {
            producer.remove::<(AutoExposure3d, TemporalJitter3d)>();
        }
        let overrides = producer
            .get::<PlanarReflectionEnvironmentOverrides>()
            .copied()
            .unwrap_or_default();
        if producer
            .get::<nara_render_3d::PbrViewInheritance>()
            .is_none_or(|p| {
                p.consumer != main.id
                    || p.camera != main.camera_entity
                    || p.override_fog != overrides.fog
            })
        {
            producer.insert(nara_render_3d::PbrViewInheritance {
                consumer: main.id,
                camera: main.camera_entity,
                override_fog: overrides.fog,
            });
        }
        let mut inherit = EnvironmentInheritance {
            world,
            main: main.camera_entity,
            producer: self.camera_entity,
        };
        inherit.component::<AtmosphericSky3d>(overrides.atmospheric_sky);
        inherit.component::<Skybox>(overrides.skybox);
        inherit.component::<ProceduralSky>(overrides.skybox);
        inherit.component_by::<EnvironmentMap>(overrides.environment_map, |a, b| {
            a.image_slot() == b.image_slot()
                && a.radiance().map(|m| m.content_hash()) == b.radiance().map(|m| m.content_hash())
        });
        inherit.component::<EnvironmentMapSource>(overrides.environment_map);
        inherit.component::<EnvironmentSettings3d>(overrides.environment_settings);
        Ok(plan)
    }
}

#[derive(Resource, Default)]
pub(super) struct ManualReceivers(
    CachedQuery<(Entity, &'static Water3d, &'static WaterPlanarReflection)>,
);
pub(super) fn reflection_exclusions(
    world: &World,
    view: &ExtractedView,
    receivers: impl IntoIterator<Item = Entity>,
) -> CameraEntityExclusions3d {
    let mut exclusions = world
        .get::<CameraEntityExclusions3d>(view.camera_entity)
        .cloned()
        .unwrap_or_default();
    exclusions.0.extend(receivers);
    exclusions
}
pub(super) fn manage_reflection_camera(mut world: DeferredWorld<'_>, context: HookContext) {
    let Some(rig) = world.get::<WaterPlanarReflectionRig3d>(context.entity) else {
        return;
    };
    // Retirement waits for extraction so another owner (including a disabled one) can keep it.
    let (camera, image, view) = (rig.camera_entity, rig.target.image(), rig.view_id);
    if let Some(mut owned) = world.get_mut::<OwnedPlanarReflectionCamera>(camera)
        && owned.matches(image, view)
    {
        owned.managed = true;
    }
}

pub(super) fn valid_producer(world: &World, rig: &WaterPlanarReflectionRig3d) -> bool {
    world
        .get::<OwnedPlanarReflectionCamera>(rig.camera_entity)
        .is_some_and(|owned| owned.matches(rig.target.image(), rig.view_id))
}

pub(super) struct EnvironmentInheritance<'a> {
    pub(super) world: &'a mut World,
    pub(super) main: Entity,
    pub(super) producer: Entity,
}

impl EnvironmentInheritance<'_> {
    fn component<T: Component + Clone + PartialEq>(&mut self, overridden: bool) {
        self.component_by(overridden, T::eq);
    }
    fn component_by<T: Component + Clone>(
        &mut self,
        overridden: bool,
        eq: impl FnOnce(&T, &T) -> bool,
    ) {
        if !overridden {
            match (
                self.world.get::<T>(self.main),
                self.world.get::<T>(self.producer),
            ) {
                (None, None) => return,
                (Some(a), Some(b)) if eq(a, b) => return,
                _ => {}
            }
            let inherited = self.world.get::<T>(self.main).cloned();
            let mut producer = self.world.entity_mut(self.producer);
            if let Some(value) = inherited {
                producer.insert(value);
            } else {
                producer.remove::<T>();
            }
        }
    }
}
