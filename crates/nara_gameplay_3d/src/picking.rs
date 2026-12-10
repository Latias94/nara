use std::collections::{BTreeMap, HashMap};

use nara_app::{
    App, CoreStage::First, FrameIntent, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::{Ray3d, Vec2};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Local, Query, Res, ResMut, Resource, SystemParam,
    bevy_ecs::{self, message::Message},
};
use nara_input::{
    ButtonTransitionPhase, INPUT_PLUGIN_ID, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputSet, InputWindowEvent, MouseButton, TouchPhase,
};
#[cfg(feature = "physics")]
use nara_physics3d::{PhysicsQueryFilter3d, PhysicsWorld3d};
use nara_render_core::{
    PresentedRay3d, RenderPresentationStamp, RenderViewId, WorldPointer,
    runtime_integration::{PresentedDepthPanels, WorldPointerHits3d},
    scene3d::PresentedMeshDraw,
};
use nara_render_data::RenderLayers;
#[cfg(feature = "physics")]
use nara_scene::spatial::InheritedVisibility;
use nara_scene::{WorldOriginOffset3d, WorldOriginRebase, WorldOriginRebaseSet};
use nara_window::{Window, WindowId};

mod mesh;
mod pointer;

pub use mesh::Pickable3d;
pub use nara_render_core::WorldRayHit3d as RayPickHit3d;

use mesh::MeshPicker;
use pointer::{PointerRoutes, dispatch_scene_picks, rebase_pointer_routes};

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
    #[cfg(feature = "physics")]
    pub physics: Option<PhysicsQueryFilter3d>,
    /// Logical pixels of travel before a press becomes a drag instead of a click.
    pub drag_threshold: f32,
}

impl Default for RayPick3d {
    fn default() -> Self {
        Self {
            max_distance: 1_000.0,
            meshes: true,
            #[cfg(feature = "physics")]
            physics: Some(PhysicsQueryFilter3d::default()),
            drag_threshold: 4.0,
        }
    }
}

/// Direct 3D scene queries for tools and hosts that supply their own rays.
#[derive(SystemParam)]
pub struct RayPickQuery3d<'w, 's> {
    meshes: MeshPicker<'w, 's>,
    pointer: WorldPointer<'w, 's>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
    #[cfg(feature = "physics")]
    physics: Option<Res<'w, PhysicsWorld3d>>,
    #[cfg(feature = "physics")]
    colliders: Query<
        'w,
        's,
        (
            Option<&'static InheritedVisibility>,
            Option<&'static RenderLayers>,
        ),
    >,
}

impl RayPickQuery3d<'_, '_> {
    /// Finds the closest allowed collider or mesh. Equal distances prefer the first entity
    /// in entity order, then the collider when both hits belong to that entity.
    #[must_use]
    pub fn cast(&self, ray: Ray3d, options: RayPick3d) -> Option<RayPickHit3d> {
        self.cast_with_layers(ray, options, None, None)
    }

    /// Finds the closest hit through this exact presented view, including submitted RTT images.
    /// Hit points use the current local world origin, even when the presented ray uses an older one.
    ///
    /// Submitted views require [`nara_render_core::scene3d::PresentedMeshes3d`] to be initialized before the
    /// first render submission (automatically registered by [`RayPick3dPlugin`] and
    /// `DefaultPlugins`).
    #[must_use]
    pub fn cast_presented(
        &self,
        ray: PresentedRay3d,
        mut options: RayPick3d,
        layers: RenderLayers,
    ) -> Option<RayPickHit3d> {
        if let Some(far) = ray.far_distance
            && far < options.max_distance
        {
            options.max_distance = far;
        }
        self.with_presented_view(ray, |current_ray, draws| {
            self.cast_with_layers(current_ray, options, Some(layers), Some((ray, draws)))
        })?
    }

    fn with_presented_view<T>(
        &self,
        ray: PresentedRay3d,
        query: impl FnOnce(Ray3d, Option<&[PresentedMeshDraw]>) -> T,
    ) -> Option<T> {
        let current = self
            .origin
            .as_ref()
            .map_or([0.0; 3], |origin| origin.accumulated_offset);
        if ray.presentation.submission_id.is_some() {
            self.meshes.with_presented_draws(ray, |draws, presented| {
                Some(query(
                    ray.ray_in_world_origin(presented, current)?,
                    Some(draws),
                ))
            })?
        } else {
            let presented = self.pointer.world_origin_offset(ray)?;
            Some(query(ray.ray_in_world_origin(presented, current)?, None))
        }
    }

    fn cast_with_layers(
        &self,
        ray: Ray3d,
        options: RayPick3d,
        layers: Option<RenderLayers>,
        presented: Option<(PresentedRay3d, Option<&[PresentedMeshDraw]>)>,
    ) -> Option<RayPickHit3d> {
        if !options.max_distance.is_finite() || options.max_distance < 0.0 {
            return None;
        }
        #[cfg(not(feature = "physics"))]
        let collider: Option<RayPickHit3d> = None;
        #[cfg(feature = "physics")]
        let collider = options
            .physics
            .and_then(|filter| self.cast_collider(ray, options.max_distance, filter));
        let mesh = if options.meshes {
            let distance = collider.map_or(options.max_distance, |hit| hit.distance);
            self.meshes.cast(ray, distance, layers, presented)
        } else {
            None
        };
        match (collider, mesh) {
            (Some(collider), Some(mesh))
                if mesh
                    .distance
                    .total_cmp(&collider.distance)
                    .then_with(|| mesh.entity.cmp(&collider.entity))
                    .is_lt() =>
            {
                Some(mesh)
            }
            (collider, mesh) => collider.or(mesh),
        }
    }

    /// Returns the nearest solid collider or opaque mesh that can obscure a depth-tested panel.
    ///
    /// Submitted views require [`nara_render_core::scene3d::PresentedMeshes3d`] to be initialized before the
    /// first render submission (automatically registered by [`RayPick3dPlugin`] and
    /// `DefaultPlugins`).
    #[must_use]
    pub fn occluder_distance(&self, ray: PresentedRay3d, layers: RenderLayers) -> Option<f32> {
        let far = ray.far_distance.unwrap_or(f32::MAX);
        self.with_presented_view(ray, |current_ray, draws| {
            #[cfg(feature = "physics")]
            {
                let solid = self.collider_occluder_distance(current_ray, far, layers);
                self.meshes
                    .occluder_distance(
                        current_ray,
                        solid.unwrap_or(far),
                        layers,
                        Some((ray, draws)),
                    )
                    .or(solid)
            }
            #[cfg(not(feature = "physics"))]
            {
                self.meshes
                    .occluder_distance(current_ray, far, layers, Some((ray, draws)))
            }
        })?
    }

    /// A visible solid collider can act as an occlusion proxy independently of mesh alpha.
    #[cfg(feature = "physics")]
    fn collider_occluder_distance(
        &self,
        ray: Ray3d,
        far: f32,
        layers: RenderLayers,
    ) -> Option<f32> {
        // Hits are ordered by distance. Keep looking past colliders outside the rendered view.
        self.physics
            .as_ref()?
            .cast_ray_all(
                ray.origin(),
                ray.direction(),
                far,
                PhysicsQueryFilter3d::default(),
            )
            .ok()?
            .into_iter()
            .find(|hit| {
                self.colliders
                    .get(hit.entity)
                    .is_ok_and(|(visibility, collider_layers)| {
                        visibility.is_none_or(|visibility| visibility.get())
                            && collider_layers
                                .copied()
                                .unwrap_or_default()
                                .intersects(layers)
                    })
            })
            .map(|hit| hit.distance)
    }

    #[cfg(feature = "physics")]
    fn cast_collider(
        &self,
        ray: Ray3d,
        distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Option<RayPickHit3d> {
        let hit = self
            .physics
            .as_ref()?
            .cast_ray(ray.origin(), ray.direction(), distance, filter)
            .ok()??;
        Some(RayPickHit3d {
            entity: hit.entity,
            point: hit.point,
            normal: hit.normal,
            distance: hit.distance,
        })
    }
}

/// The native pointer or contact associated with a scene pick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PickPointer3d {
    Pointer(InputPointerId),
    Touch(u64),
}

/// A pointer and its hit through a specific displayed camera view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerPick3d {
    pub window: WindowId,
    pub camera: Entity,
    pub view: RenderViewId,
    pub seat: InputSeatId,
    pub pointer: PickPointer3d,
    pub logical_position: Vec2,
    pub hit: RayPickHit3d,
}

/// Ordered scene pointer edges after UI arbitration. These events do not consume gameplay input.
/// A release or drag outside the press target retains the last hit on that target. Focus loss
/// and retirement cancel the press and emit `Out` for the old hover without synthesizing a click.
#[derive(Clone, Copy, Debug, PartialEq, Message)]
pub enum PointerPickEvent3d {
    Over(PointerPick3d),
    Out(PointerPick3d),
    Down {
        pick: PointerPick3d,
        button: MouseButton,
    },
    Up {
        pick: PointerPick3d,
        button: MouseButton,
    },
    Click {
        pick: PointerPick3d,
        button: MouseButton,
    },
    Drag {
        pick: PointerPick3d,
        button: MouseButton,
        delta: Vec2,
    },
}

impl PointerPickEvent3d {
    #[must_use]
    pub const fn pick(&self) -> &PointerPick3d {
        match self {
            Self::Over(pick)
            | Self::Out(pick)
            | Self::Down { pick, .. }
            | Self::Up { pick, .. }
            | Self::Click { pick, .. }
            | Self::Drag { pick, .. } => pick,
        }
    }
}

/// Connects camera picking to native and exact-step input.
#[derive(Clone, Copy, Debug, Default)]
pub struct RayPick3dPlugin;

impl Plugin for RayPick3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.picking-3d"), PluginCategory::Input)
                .requires_plugins(&[INPUT_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<nara_render_core::scene3d::PresentedMeshes3d>()?
            .init_resource::<WorldPointerHits3d>()?
            .init_resource::<StaleWindows>()?
            .init_resource::<PointerRoutes>()?
            .add_message::<PointerPickEvent3d>()?
            .add_systems(
                WorldOriginRebase,
                rebase_pointer_routes.in_set(WorldOriginRebaseSet),
            )?
            .add_systems(
                First,
                (
                    query_world_pointer.in_set(InputSet::QueryWorldPointer),
                    dispatch_scene_picks.in_set(InputSet::PickWorld),
                ),
            )?
            .add_systems(
                FrameIntent,
                (
                    query_world_pointer.in_set(InputSet::QueryWorldPointer),
                    dispatch_scene_picks.in_set(InputSet::PickWorld),
                ),
            )?;
        Ok(())
    }
}

#[derive(Default, Resource)]
struct StaleWindows(BTreeMap<WindowId, RenderPresentationStamp>);

#[derive(SystemParam)]
struct PresentedScene<'w, 's> {
    cameras: Query<'w, 's, (Option<&'static RayPick3d>, Option<&'static RenderLayers>)>,
    panels: Option<Res<'w, PresentedDepthPanels>>,
    query: RayPickQuery3d<'w, 's>,
}

impl PresentedScene<'_, '_> {
    fn intersections(&self, ray: PresentedRay3d) -> (Option<RayPickHit3d>, Option<f32>) {
        let (pick_options, view_layers) = self
            .cameras
            .get(ray.camera)
            .map(|(pick, layers)| (pick.copied(), layers.copied().unwrap_or_default()))
            .unwrap_or((None, RenderLayers::DEFAULT));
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
    windows: Query<&Window>,
    scene: PresentedScene<'_, '_>,
    mut focus: Local<HashMap<WindowId, bool>>,
    mut stale: ResMut<StaleWindows>,
    mut hits: ResMut<WorldPointerHits3d>,
) {
    if input.is_resolved() {
        return;
    }
    stale
        .0
        .retain(|window, stamp| pointer.presentation_stamp(*window) == Some(*stamp));
    hits.begin_batch(input.edges().len());
    focus.clear();
    let mut previous = None;
    for (index, edge) in input.edges().iter().enumerate() {
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if geometry_retired(event)
                && let Some(stamp) = pointer.presentation_stamp(window)
            {
                stale.0.insert(window, stamp);
            }
            if let InputWindowEvent::Focused(value) = event {
                focus.insert(window, value);
            }
            continue;
        }
        if input.is_consumed(index) || stale.0.contains_key(&window) {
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
        if !*focus.entry(window).or_insert_with(|| {
            windows
                .iter()
                .any(|candidate| candidate.id == window && candidate.focused)
        }) {
            continue;
        }
        let key = (window, position);
        let (ray, scene_hit, occluder_distance) = if let Some((last, result)) = previous
            && last == key
        {
            result
        } else {
            let Some(ray) = pointer.ray_3d(window, position) else {
                continue;
            };
            let (scene_hit, occluder_distance) = scene.intersections(ray);
            let result = (ray, scene_hit, occluder_distance);
            previous = Some((key, result));
            result
        };
        hits.set_with_occluder(index, ray, scene_hit, occluder_distance);
    }
}

fn geometry_retired(event: InputWindowEvent) -> bool {
    matches!(
        event,
        InputWindowEvent::Resized { .. }
            | InputWindowEvent::ScaleFactorChanged { .. }
            | InputWindowEvent::CloseRequested
            | InputWindowEvent::SurfaceRetired
    )
}

#[cfg(test)]
#[path = "../tests/unit/picking/tests.rs"]
mod tests;
