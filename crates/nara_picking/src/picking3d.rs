use std::collections::BTreeMap;

use nara_app::{
    App, CoreStage::First, FrameIngress, FrameIntent, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_core::{Ray3d, Vec3};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, MessageWriter, Query, Res, ResMut, Resource,
    SystemParam,
    bevy_ecs::{
        entity::Entities,
        system::{ParamBuilder, SystemParamBuilder},
    },
};
use nara_input::{INPUT_PLUGIN_ID, InputEdgeKind, InputFrame, InputSet, InputWindowEvent};
#[cfg(feature = "physics-3d")]
use nara_physics3d::{PhysicsQueryFilter3d, PhysicsWorld3d, RayHit3d};
use nara_render_data::RenderLayers;
use nara_render_frame::{
    PresentedMeshDraw, PresentedMeshes3d, PresentedRay3d, RenderPresentationStamp, WorldPointer,
    WorldRayHit3d,
    runtime_integration::{PresentedDepthPanels, WorldPointerHits3d},
};
#[cfg(feature = "physics-3d")]
use nara_scene::spatial::InheritedVisibility;
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::OriginRebaseHandlerSet,
};
use nara_window::{Window, WindowId};

use crate::{
    focus::WindowFocus,
    origin::{self, CaptureRebase, OriginHistory, PresentationShift},
    pointer::{PickHit, PointerPick, PointerPickEvent, PointerRoutes, geometry_retired},
};

mod mesh;

use mesh::MeshPicker;
pub use mesh::bvh::{
    MeshBvhCacheStats, clear_mesh_bvh_cache, mesh_bvh_cache_stats, prepare_mesh_bvh,
    set_mesh_bvh_cache_budget_bytes,
};
pub use mesh::{Pickable3d, cast_multi_mesh_3d, cast_multi_mesh_occluder_3d};

/// A hit in world space, measured from the ray origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayPickHit3d {
    pub entity: Entity,
    /// Authored ordinal for direct and presented MultiMesh3d hits. Colliders and ordinary
    /// meshes have no instance index.
    pub instance_index: Option<usize>,
    /// Revision of the instance buffer that supplied this ordinal.
    pub instance_revision: Option<u64>,
    pub point: Vec3,
    pub normal: Vec3,
    pub distance: f32,
}

impl From<WorldRayHit3d> for RayPickHit3d {
    fn from(hit: WorldRayHit3d) -> Self {
        Self {
            entity: hit.entity,
            instance_index: None,
            instance_revision: None,
            point: hit.point,
            normal: hit.normal,
            distance: hit.distance,
        }
    }
}

impl From<RayPickHit3d> for WorldRayHit3d {
    fn from(hit: RayPickHit3d) -> Self {
        Self {
            entity: hit.entity,
            point: hit.point,
            normal: hit.normal,
            distance: hit.distance,
        }
    }
}

impl PickHit for RayPickHit3d {
    fn same_object(&self, other: &Self) -> bool {
        self.entity == other.entity
            && self.instance_index == other.instance_index
            && self.instance_revision == other.instance_revision
    }

    fn entity(&self) -> Entity {
        self.entity
    }
}

/// Opts a camera into scene picking. It acts only while this camera's view is presented.
/// Depth-tested world panels independently query visible solid colliders and opaque bind-pose
/// triangles on the camera's render layers through the presented view's far plane.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct RayPick3d {
    /// Maximum distance from the view's near plane, in world units.
    pub max_distance: f32,
    /// Consider meshes explicitly marked with [`Pickable3d`].
    pub meshes: bool,
    /// Include the latest fixed-step collider state. `None` skips physics.
    #[cfg(feature = "physics-3d")]
    pub physics: Option<PhysicsQueryFilter3d>,
    /// Logical pixels of travel before a press becomes a drag instead of a click.
    pub drag_threshold: f32,
}

impl Default for RayPick3d {
    fn default() -> Self {
        Self {
            max_distance: 1_000.0,
            meshes: true,
            #[cfg(feature = "physics-3d")]
            physics: Some(PhysicsQueryFilter3d::default()),
            drag_threshold: 4.0,
        }
    }
}

/// Direct 3D scene queries for tools and hosts that supply their own rays.
/// Register custom disabling components before initializing the query. In such worlds
/// the default system parameter shares a per-world parent index for disabled ancestors.
#[derive(SystemParam)]
#[system_param(builder)]
pub struct RayPickQuery3d<'w, 's> {
    submitted: Option<Res<'w, nara_render_data_3d::PresentedSpriteQuads<RenderPresentationStamp>>>,
    sprites: Option<Res<'w, nara_render_data_3d::Sprite3dPickSnapshot>>,
    meshes: MeshPicker<'w, 's>,
    pointer: WorldPointer<'w, 's>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
    history: Option<Res<'w, OriginHistory>>,
    #[cfg(feature = "physics-3d")]
    physics: Option<Res<'w, PhysicsWorld3d>>,
    #[cfg(feature = "physics-3d")]
    colliders: Query<
        'w,
        's,
        (
            Option<&'static InheritedVisibility>,
            Option<&'static RenderLayers>,
        ),
    >,
}

#[derive(Clone, Copy)]
struct PresentedSceneView<'a> {
    ray: PresentedRay3d,
    draws: Option<&'a [PresentedMeshDraw]>,
    stale_instances: Option<Entity>,
    sprites: Option<&'a nara_render_data_3d::Sprite3dPickBatch>,
    shift: PresentationShift<'a>,
}

// Round only after the large presentation coordinate and the shift cancel.
fn shifted_point(ray: Ray3d, distance: f64, shift: [f64; 3]) -> Vec3 {
    let point = ray.origin().as_dvec3() + ray.direction().as_dvec3() * distance;
    Vec3::from_array(origin::add(point.to_array(), shift).map(|axis| axis as f32))
}

#[cfg(feature = "physics-3d")]
fn merge_collider_hits(
    physics: &PhysicsWorld3d,
    hits: impl IntoIterator<Item = RayHit3d>,
) -> Option<RayHit3d> {
    hits.into_iter()
        .min_by(|a, b| physics.compare_ray_hits(a, b))
}

impl RayPickQuery3d<'_, '_> {
    fn builder() -> impl SystemParamBuilder<RayPickQuery3d<'static, 'static>> + Send + Sync {
        RayPickQuery3dBuilder {
            submitted: ParamBuilder,
            sprites: ParamBuilder,
            meshes: MeshPicker::builder(),
            pointer: ParamBuilder,
            origin: ParamBuilder,
            history: ParamBuilder,
            #[cfg(feature = "physics-3d")]
            physics: ParamBuilder,
            #[cfg(feature = "physics-3d")]
            colliders: ParamBuilder,
        }
    }

    /// Finds the closest allowed collider, mesh or alpha-tested sprite. Tied sprites prefer the largest
    /// sort key. Collider ties use the physics world's support normal and committed order.
    /// Remaining equal distances prefer the first entity
    /// in entity order, then the collider when both hits belong to that entity. Tied
    /// instances on the same host prefer the lowest visible record index.
    #[must_use]
    pub fn cast(&self, ray: Ray3d, options: RayPick3d) -> Option<RayPickHit3d> {
        self.cast_with_layers(ray, options, None, None)
    }

    /// Cast a direct world ray restricted to the supplied render layers.
    pub fn cast_on_layers(
        &self,
        ray: Ray3d,
        options: RayPick3d,
        layers: RenderLayers,
    ) -> Option<RayPickHit3d> {
        self.cast_with_layers(ray, options, Some(layers), None)
    }

    /// Finds the closest hit through this exact presented view, including submitted RTT images.
    /// Submitted meshes retain their captured pick precision and layers until the next frame.
    /// Despawned meshes and instance indices with changed revisions or hidden ordinals are skipped.
    /// Collider queries still use the latest fixed step.
    /// Hit points use the current local world origin, even when the presented ray uses an older one.
    ///
    /// Submitted views require [`nara_render_frame::PresentedMeshes3d`] to be initialized before the
    /// first render submission (automatically registered by [`RayPick3dPlugin`] and
    /// `DefaultPlugins`).
    #[must_use]
    pub fn cast_presented(
        &self,
        ray: PresentedRay3d,
        options: RayPick3d,
        layers: RenderLayers,
    ) -> Option<RayPickHit3d> {
        self.try_cast_presented(ray, options, layers).ok().flatten()
    }
    pub fn try_cast_presented(
        &self,
        ray: PresentedRay3d,
        options: RayPick3d,
        layers: RenderLayers,
    ) -> Result<Option<RayPickHit3d>, crate::PickUnavailable> {
        self.cast_presented_excluding(ray, options, layers, None)
    }

    fn cast_presented_excluding(
        &self,
        ray: PresentedRay3d,
        mut options: RayPick3d,
        layers: RenderLayers,
        stale_instances: Option<Entity>,
    ) -> Result<Option<RayPickHit3d>, crate::PickUnavailable> {
        let layers = layers.intersection(ray.view_layers.into());
        if let Some(far) = ray.far_distance
            && far < options.max_distance
        {
            options.max_distance = far;
        }
        self.with_presented_view(ray, |mut view| {
            view.stale_instances = stale_instances;
            self.cast_with_layers(ray.ray, options, Some(layers), Some(view))
        })
    }

    fn with_presented_view<T>(
        &self,
        ray: PresentedRay3d,
        query: impl FnOnce(PresentedSceneView) -> T,
    ) -> Result<T, crate::PickUnavailable> {
        use crate::PickUnavailable::MissingPresentation;
        let current = self
            .origin
            .as_ref()
            .map_or([0.0; 3], |origin| origin.accumulated_offset);
        let shift = |presented| {
            self.history.as_ref().map_or_else(
                || Ok(PresentationShift::without_history(presented, current)),
                |history| history.for_packet(ray, presented, current),
            )
        };
        if ray.presentation.submission_id.is_some() {
            self.meshes
                .with_presented_draws(ray, |draws, presented| {
                    let sprites = match &self.submitted {
                        Some(table) => {
                            table.confirm(ray.target, ray.presentation);
                            Some(
                                table
                                    .snapshot(ray.target, ray.view, ray.presentation)
                                    .ok_or(MissingPresentation)?,
                            )
                        }
                        None if self.sprites.as_ref().is_some_and(|s| !s.is_empty()) => {
                            return Err(MissingPresentation);
                        }
                        None => None,
                    };
                    Ok(query(PresentedSceneView {
                        stale_instances: None,
                        ray,
                        draws: Some(draws),
                        sprites: sprites.as_deref(),
                        shift: shift(presented)?,
                    }))
                })
                .ok_or(MissingPresentation)?
        } else {
            let presented = self
                .pointer
                .world_origin_offset(ray)
                .ok_or(MissingPresentation)?;
            let sprites = self.submitted.as_ref().and_then(|table| {
                table.confirm(ray.target, ray.presentation);
                table.snapshot(ray.target, ray.view, ray.presentation)
            });
            Ok(query(PresentedSceneView {
                stale_instances: None,
                ray,
                draws: None,
                sprites: sprites.as_deref(),
                shift: shift(presented)?,
            }))
        }
    }

    fn cast_with_layers(
        &self,
        ray: Ray3d,
        options: RayPick3d,
        layers: Option<RenderLayers>,
        presented: Option<PresentedSceneView>,
    ) -> Option<RayPickHit3d> {
        if !options.max_distance.is_finite() || options.max_distance < 0.0 {
            return None;
        }
        #[cfg(not(feature = "physics-3d"))]
        let collider: Option<RayPickHit3d> = None;
        #[cfg(feature = "physics-3d")]
        let collider = options.physics.and_then(|filter| {
            self.cast_collider(ray, presented, options.max_distance, filter, layers)
        });
        let mesh = if options.meshes {
            let distance = collider.map_or(options.max_distance, |hit| hit.distance);
            self.meshes.cast(ray, distance, layers, presented)
        } else {
            None
        };
        let limit = mesh
            .or(collider)
            .map_or(options.max_distance, |hit| hit.distance);
        let sprite = self.cast_sprite(ray, limit, layers, presented);
        [collider, mesh, sprite]
            .into_iter()
            .flatten()
            .min_by(|a, b| {
                a.distance
                    .total_cmp(&b.distance)
                    .then_with(|| a.entity.cmp(&b.entity))
            })
    }

    fn cast_sprite(
        &self,
        ray: Ray3d,
        limit: f32,
        layers: Option<RenderLayers>,
        presented: Option<PresentedSceneView>,
    ) -> Option<RayPickHit3d> {
        let batch = match presented {
            Some(view) => view.sprites?,
            None => self.sprites.as_ref()?.batch(None)?,
        };
        batch
            .quads()
            .iter()
            .enumerate()
            .filter_map(|(index, quad)| {
                if layers.is_some_and(|mask| !mask.intersects(quad.render_layers))
                    || !self.meshes.enabled.contains(quad.entity)
                {
                    return None;
                }
                let hit = batch.intersect(index, ray, limit)?;
                let point = if let Some(view) = presented {
                    let shift = view.shift.for_entity(quad.entity, &self.meshes.origins);
                    shifted_point(ray, f64::from(hit.distance), shift)
                } else {
                    hit.point
                };
                point.is_finite().then_some((hit, point))
            })
            .min_by(|(a, _), (b, _)| {
                a.distance
                    .total_cmp(&b.distance)
                    .then_with(|| b.sort_key.total_cmp(&a.sort_key))
                    .then_with(|| a.entity.cmp(&b.entity))
            })
            .map(|(hit, point)| RayPickHit3d {
                entity: hit.entity,
                instance_index: None,
                instance_revision: None,
                point,
                normal: hit.normal,
                distance: hit.distance,
            })
    }

    /// Returns the nearest solid collider, opaque mesh or covered sprite that can obscure a depth-tested panel.
    ///
    /// Submitted views require [`nara_render_frame::PresentedMeshes3d`] to be initialized before the
    /// first render submission (automatically registered by [`RayPick3dPlugin`] and
    /// `DefaultPlugins`).
    #[must_use]
    pub fn occluder_distance(&self, ray: PresentedRay3d, layers: RenderLayers) -> Option<f32> {
        self.try_occluder_distance(ray, layers).ok().flatten()
    }
    pub fn try_occluder_distance(
        &self,
        ray: PresentedRay3d,
        layers: RenderLayers,
    ) -> Result<Option<f32>, crate::PickUnavailable> {
        let layers = layers.intersection(ray.view_layers.into());
        let far = ray.far_distance.unwrap_or(f32::MAX);
        self.with_presented_view(ray, |view| {
            let sprite = self
                .cast_sprite(ray.ray, far, Some(layers), Some(view))
                .map(|hit| hit.distance);
            let far = sprite.unwrap_or(far);
            #[cfg(feature = "physics-3d")]
            {
                let solid = self
                    .cast_collider(
                        ray.ray,
                        Some(view),
                        far,
                        PhysicsQueryFilter3d::default(),
                        Some(layers),
                    )
                    .map(|hit| hit.distance);
                self.meshes
                    .occluder_distance(ray.ray, solid.unwrap_or(far), layers, Some(view))
                    .or(solid)
                    .or(sprite)
            }
            #[cfg(not(feature = "physics-3d"))]
            {
                self.meshes
                    .occluder_distance(ray.ray, far, layers, Some(view))
                    .or(sprite)
            }
        })
    }

    #[cfg(feature = "physics-3d")]
    fn cast_collider(
        &self,
        ray: Ray3d,
        presented: Option<PresentedSceneView>,
        distance: f32,
        filter: PhysicsQueryFilter3d,
        layers: Option<RenderLayers>,
    ) -> Option<RayPickHit3d> {
        let physics = self.physics.as_ref()?;
        let entity_shift = |entity| {
            presented.map_or([0.0; 3], |view| {
                view.shift.for_entity(entity, &self.meshes.origins)
            })
        };
        let cast = |ray: Ray3d, shift: [f64; 3]| {
            physics
                .cast_ray_with_predicate(
                    ray.origin(),
                    ray.direction(),
                    distance,
                    filter,
                    |entity| {
                        self.colliders
                            .get(entity)
                            .is_ok_and(|(visibility, collider_layers)| {
                                visibility.is_none_or(|visibility| visibility.get())
                                    && entity_shift(entity) == shift
                                    && layers.is_none_or(|view| {
                                        view.intersects(
                                            collider_layers.copied().unwrap_or_default(),
                                        )
                                    })
                            })
                    },
                )
                .ok()
                .flatten()
        };
        let hit = if let Some(view) = presented {
            let mut shifts = vec![[0.0; 3], view.shift.movable()];
            shifts.extend(view.shift.exceptions().map(entity_shift));
            shifts.sort_unstable_by_key(|shift| shift.map(|axis| (axis + 0.0).to_bits()));
            shifts.dedup();
            let hits = shifts
                .into_iter()
                .filter_map(|shift| cast(view.ray.ray_in_world_origin(shift, [0.0; 3])?, shift));
            merge_collider_hits(physics, hits)
        } else {
            cast(ray, [0.0; 3])
        }?;
        Some(RayPickHit3d {
            entity: hit.entity,
            instance_index: None,
            instance_revision: None,
            point: hit.point,
            normal: hit.normal,
            distance: hit.distance,
        })
    }
}

/// A pointer and its 3D hit through a specific displayed camera view.
pub type PointerPick3d = PointerPick<RayPickHit3d>;

/// Ordered 3D scene pointer and drag-and-drop events after UI and topmost-view arbitration.
pub type PointerPickEvent3d = PointerPickEvent<RayPickHit3d>;

pub const RAY_PICK_3D_PLUGIN_ID: PluginId = PluginId::new("nara.picking-3d");

/// Connects camera picking to native and exact-step input.
#[derive(Clone, Copy, Debug, Default)]
pub struct RayPick3dPlugin;

impl Plugin for RayPick3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(RAY_PICK_3D_PLUGIN_ID, PluginCategory::Input)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[INPUT_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        origin::install(app)?;
        let query = || {
            (
                ParamBuilder,
                ParamBuilder,
                PresentedScene::builder(),
                ParamBuilder,
                ParamBuilder,
            )
                .build_system(query_world_pointer)
        };
        let dispatch = || {
            (
                ParamBuilder,
                ParamBuilder,
                PresentedScene::builder(),
                ParamBuilder,
                ParamBuilder,
                ParamBuilder,
                ParamBuilder,
            )
                .build_system(dispatch_scene_picks)
        };
        app.init_resource::<PresentedMeshes3d>()?
            .init_resource::<WorldPointerHits3d>()?
            .init_resource::<PickWindows3d>()?
            .init_resource::<PointerRoutes<RayPickHit3d>>()?
            .add_message::<PointerPickEvent3d>()?
            .add_systems(
                WorldOriginRebase,
                rebase_pointer_routes
                    .after(CaptureRebase)
                    .in_set(OriginRebaseHandlerSet::Picking)
                    .after(crate::PickRebase2d),
            )?
            .add_systems(
                First,
                (
                    capture_window_focus
                        .before(FrameIngress)
                        .before(InputSet::ProjectInput),
                    query().in_set(InputSet::QueryWorldPointer),
                    dispatch().in_set(InputSet::PickWorld),
                ),
            )?
            .add_systems(
                FrameIntent,
                (
                    capture_window_focus.before(InputSet::ProjectInput),
                    query().in_set(InputSet::QueryWorldPointer),
                    dispatch().in_set(InputSet::PickWorld),
                ),
            )?;
        Ok(())
    }
}

fn rebase_pointer_routes(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut routes: ResMut<PointerRoutes<RayPickHit3d>>,
) {
    routes.for_each_pick_mut(|pick| {
        pick.hit.point = poses.translate_position(pick.hit.entity, pick.hit.point, -event.delta);
    });
}

fn dispatch_scene_picks(
    input: Res<InputFrame>,
    pointer: WorldPointer<'_, '_>,
    scene: PresentedScene,
    entities: &Entities,
    (hits, windows): (Res<WorldPointerHits3d>, Res<PickWindows3d>),
    mut routes: ResMut<PointerRoutes<RayPickHit3d>>,
    mut events: MessageWriter<PointerPickEvent3d>,
) {
    if input.is_resolved() {
        return;
    }
    routes.prune(
        entities,
        &scene.query.meshes.enabled,
        |window, pick| {
            scene.camera(pick.camera).is_some()
                && pointer.is_3d_view_presented(window, pick.view)
                && pick.hit.instance_index.is_none_or(|ordinal| {
                    scene
                        .query
                        .meshes
                        .instance_revision(pick.hit.entity, ordinal)
                        == pick.hit.instance_revision
                })
        },
        &mut events,
    );
    routes.dispatch_edges(
        &input,
        &mut (),
        |_, _, _| {},
        |_, index, (window, seat, source), logical_position| {
            let (ray, hit) = hits.get(index)?;
            // The edge batch retains the full presented ray, including its camera,
            // view and stamp. UI routing can replace the presentation before dispatch.
            let current = pointer.topmost_ray_3d(window, logical_position)?;
            if current.presentation != ray.presentation
                || current.view != ray.view
                || current.camera != ray.camera
                || current.target != ray.target
            {
                return None;
            }
            let hit = hit?;
            let options = scene.camera(ray.camera)?;
            let identity = windows.instances.get(index).copied().flatten();
            let hit = if scene.query.meshes.enabled.contains(hit.entity)
                && identity.is_none_or(|(ordinal, revision)| {
                    scene.query.meshes.instance_revision(hit.entity, ordinal) == Some(revision)
                }) {
                RayPickHit3d {
                    instance_index: identity.map(|(ordinal, _)| ordinal),
                    instance_revision: identity.map(|(_, revision)| revision),
                    ..hit.into()
                }
            } else {
                scene
                    .query
                    .cast_presented_excluding(
                        ray,
                        options,
                        ray.view_layers.into(),
                        identity.map(|_| hit.entity),
                    )
                    .ok()
                    .flatten()?
            };
            Some(PointerPick3d {
                window,
                camera: ray.camera,
                view: ray.view,
                seat,
                pointer: source,
                logical_position,
                hit,
            })
        },
        |camera| {
            scene
                .camera(camera)
                .map_or(4.0, |camera| camera.drag_threshold)
        },
        &mut events,
    );
    routes.refresh_hover(
        |(window, seat, source), logical_position| {
            if windows.stale.contains_key(&window) || !windows.focus.is_focused(window) {
                return None;
            }
            let ray = pointer.topmost_ray_3d(window, logical_position)?;
            let options = scene.camera(ray.camera);
            Some(PointerPick3d {
                window,
                camera: ray.camera,
                view: ray.view,
                seat,
                pointer: source,
                logical_position,
                hit: scene
                    .query
                    .cast_presented(ray, options?, ray.view_layers.into())?,
            })
        },
        &mut events,
    );
}

#[derive(Default, Resource)]
struct PickWindows3d {
    // Parallel to the renderer's edge batch, which carries entity-level hits for UI.
    instances: Vec<Option<(usize, u64)>>,
    focus: WindowFocus,
    stale: BTreeMap<WindowId, RenderPresentationStamp>,
}

fn capture_window_focus(
    input: Res<InputFrame>,
    windows: Query<(Entity, &Window)>,
    mut state: ResMut<PickWindows3d>,
    mut routes: ResMut<PointerRoutes<RayPickHit3d>>,
    mut events: MessageWriter<PointerPickEvent3d>,
) {
    if !input.is_resolved() {
        let retired = state.focus.capture(&windows);
        routes.cancel_windows(&retired, &mut events);
    }
}

#[derive(SystemParam)]
#[system_param(builder)]
struct PresentedScene<'w, 's> {
    cameras: Query<
        'w,
        's,
        (
            &'static RayPick3d,
            Option<&'static nara_render_data::Camera>,
        ),
    >,
    panels: Option<Res<'w, PresentedDepthPanels>>,
    query: RayPickQuery3d<'w, 's>,
}

impl PresentedScene<'_, '_> {
    fn builder() -> impl SystemParamBuilder<PresentedScene<'static, 'static>> + Send + Sync {
        PresentedSceneBuilder {
            cameras: ParamBuilder,
            panels: ParamBuilder,
            query: RayPickQuery3d::builder(),
        }
    }

    fn camera(&self, entity: Entity) -> Option<RayPick3d> {
        let (options, camera) = self.cameras.get(entity).ok()?;
        // Manual views may have a producer without a physical camera.
        camera.is_none_or(|c| c.pbr().is_some()).then_some(*options)
    }

    fn intersections(&self, ray: PresentedRay3d) -> (Option<RayPickHit3d>, Option<f32>) {
        let pick_options = self.camera(ray.camera);
        let view_layers = ray.view_layers.into();
        let scene_hit =
            pick_options.and_then(|options| self.query.cast_presented(ray, options, view_layers));
        let occluder_distance = self
            .panels
            .as_ref()
            .filter(|panels| panels.contains(ray.window, ray.presentation, ray.view))
            .and_then(|_| self.query.occluder_distance(ray, view_layers));
        (scene_hit, occluder_distance)
    }
}

fn query_world_pointer(
    input: Res<InputFrame>,
    pointer: WorldPointer<'_, '_>,
    scene: PresentedScene<'_, '_>,
    mut windows: ResMut<PickWindows3d>,
    mut hits: ResMut<WorldPointerHits3d>,
) {
    if input.is_resolved() {
        return;
    }
    windows
        .stale
        .retain(|window, stamp| pointer.presentation_stamp(*window) == Some(*stamp));
    hits.begin_batch(input.edges().len());
    windows.instances.clear();
    windows.instances.resize(input.edges().len(), None);
    let mut previous = None;
    for (index, edge) in input.edges().iter().enumerate() {
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if geometry_retired(event) {
                previous = None;
                if let Some(stamp) = pointer.presentation_stamp(window) {
                    windows.stale.insert(window, stamp);
                }
            }
            match event {
                InputWindowEvent::Focused(value) => windows.focus.set(window, value),
                InputWindowEvent::ApplicationSuspended => {
                    let PickWindows3d { focus, stale, .. } = &mut *windows;
                    focus.suspend(|id| {
                        if let Some(stamp) = pointer.presentation_stamp(id) {
                            stale.insert(id, stamp);
                        }
                    });
                }
                _ => {}
            }
            continue;
        }
        if input.is_consumed(index) || windows.stale.contains_key(&window) {
            continue;
        }
        let position = match edge.kind {
            InputEdgeKind::PointerMoved { position, .. }
            | InputEdgeKind::Touch { position, .. } => position,
            InputEdgeKind::PointerButton {
                position: Some(position),
                ..
            }
            | InputEdgeKind::Wheel {
                position: Some(position),
                ..
            } => position,
            _ => continue,
        };
        if !windows.focus.is_focused(window) {
            continue;
        }
        let key = (window, position);
        let (ray, scene_hit, occluder_distance) = if let Some((last, result)) = previous
            && last == key
        {
            result
        } else {
            let Some(ray) = pointer.topmost_ray_3d(window, position) else {
                continue;
            };
            let (scene_hit, occluder_distance) = scene.intersections(ray);
            let result = (ray, scene_hit, occluder_distance);
            previous = Some((key, result));
            result
        };
        windows.instances[index] =
            scene_hit.and_then(|hit| hit.instance_index.zip(hit.instance_revision));
        hits.set_with_occluder(index, ray, scene_hit.map(Into::into), occluder_distance);
    }
}

#[cfg(test)]
#[path = "../tests/unit/picking3d/tests.rs"]
mod tests;
