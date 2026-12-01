use std::collections::BTreeMap;

use nara_app::{
    App, CoreStage::First, FrameIntent, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::{Ray3d, Vec2};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam,
    bevy_ecs::{self, message::Message},
};
use nara_input::{
    ButtonTransitionPhase, INPUT_PLUGIN_ID, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputSet, InputWindowEvent, MouseButton, TouchPhase,
};
#[cfg(feature = "physics")]
use nara_physics3d::{PhysicsQueryFilter3d, PhysicsWorld3d};
use nara_render_core::{
    PresentedRay3d, RenderViewId, WorldPointer, runtime_integration::WorldPointerHits3d,
};
use nara_window::{Window, WindowId};

mod mesh;
mod pointer;

pub use mesh::Pickable3d;
pub use nara_render_core::WorldRayHit3d as RayPickHit3d;

use mesh::MeshPicker;
use pointer::{PointerRoutes, dispatch_scene_picks};

/// Opts a camera into scene picking. It acts only while this camera's view is presented.
/// Screen and world UI can still receive input on cameras without this component.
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
    #[cfg(feature = "physics")]
    physics: Option<Res<'w, PhysicsWorld3d>>,
}

impl RayPickQuery3d<'_, '_> {
    /// Finds the closest allowed collider or mesh. Equal distances prefer the first entity
    /// in entity order, then the collider when both hits belong to that entity.
    #[must_use]
    pub fn cast(&self, ray: Ray3d, options: RayPick3d) -> Option<RayPickHit3d> {
        if !options.max_distance.is_finite() || options.max_distance < 0.0 {
            return None;
        }
        #[cfg(not(feature = "physics"))]
        let collider: Option<RayPickHit3d> = None;
        #[cfg(feature = "physics")]
        let collider = self
            .physics
            .as_ref()
            .zip(options.physics)
            .and_then(|(physics, filter)| {
                physics
                    .cast_ray(ray.origin(), ray.direction(), options.max_distance, filter)
                    .ok()
                    .flatten()
            })
            .map(|hit| RayPickHit3d {
                entity: hit.entity,
                point: hit.point,
                normal: hit.normal,
                distance: hit.distance,
            });
        let mesh = if options.meshes {
            let distance = collider.map_or(options.max_distance, |hit| hit.distance);
            self.meshes.cast(ray, distance)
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
                .requires_plugins(&[INPUT_PLUGIN_ID, crate::RENDER_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<WorldPointerHits3d>()?
            .init_resource::<StaleWindows>()?
            .init_resource::<PointerRoutes>()?
            .add_message::<PointerPickEvent3d>()?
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
struct StaleWindows(BTreeMap<WindowId, u64>);

fn query_world_pointer(
    input: Res<InputFrame>,
    pointer: WorldPointer<'_, '_>,
    windows: Query<&Window>,
    cameras: Query<&RayPick3d>,
    scene: RayPickQuery3d<'_, '_>,
    mut stale: ResMut<StaleWindows>,
    mut hits: ResMut<WorldPointerHits3d>,
) {
    if input.is_resolved() {
        return;
    }
    stale
        .0
        .retain(|window, frame| pointer.frame_index(*window) == Some(*frame));
    hits.begin_batch(input.edges().len());
    let mut focus = BTreeMap::new();
    let mut previous = None::<(Vec2, PresentedRay3d, Option<RayPickHit3d>)>;
    for (index, edge) in input.edges().iter().enumerate() {
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if geometry_retired(event)
                && let Some(frame) = pointer.frame_index(window)
            {
                stale.0.insert(window, frame);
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
        if let Some((last_position, ray, hit)) = previous
            && ray.window == window
            && last_position == position
        {
            hits.set(index, ray, hit);
            continue;
        }
        let Some(ray) = pointer.ray_3d(window, position) else {
            continue;
        };
        let hit = cameras.get(ray.camera).ok().and_then(|options| {
            let mut options = *options;
            if let Some(far) = ray.far_distance
                && far < options.max_distance
            {
                options.max_distance = far;
            }
            scene.cast(ray.ray, options)
        });
        hits.set(index, ray, hit);
        previous = Some((position, ray, hit));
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
mod tests;
