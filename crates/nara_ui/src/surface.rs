use std::{
    cell::{Ref, RefCell, RefMut},
    collections::BTreeMap,
    rc::Rc,
};

use fret_core::{UiAction, WorldUiHit};
use nara_asset::Handle;
use nara_core::{Mat4, Ray3d, Vec2, Vec3};
use nara_ecs::bevy_ecs::{self, message::Message};
use nara_render_core::{Extent2d, RenderImage2d, RenderTarget};
#[cfg(feature = "wgpu")]
use nara_render_core::{PresentedRay3d, RenderViewId};
use nara_window::WindowId;

use crate::UiDocument;

/// Identity of a mounted UI document in an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiId(u64);

/// The destination and coordinate space of an authored UI document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiSurfaceMode {
    ScreenOverlay {
        target: RenderTarget,
    },
    Offscreen(Handle<RenderImage2d>),
    WorldSpace3d {
        transform: Mat4,
        size_meters: Vec2,
        resolution: Extent2d,
        double_sided: bool,
        depth_test: bool,
    },
}

impl UiSurfaceMode {
    /// Intersects a world-space panel in the same coordinate space used for painting.
    /// The result contains the document's logical point and the distance along the ray.
    /// Use that distance to resolve occlusion against the scene's picking results.
    #[must_use]
    pub fn intersect_world_ray(self, ray: Ray3d) -> Option<WorldUiHit> {
        self.project_world_ray(ray, true)
    }

    pub(crate) fn project_world_ray(self, ray: Ray3d, clipped: bool) -> Option<WorldUiHit> {
        let Self::WorldSpace3d {
            transform,
            size_meters,
            resolution,
            double_sided,
            ..
        } = self
        else {
            return None;
        };
        let model = world_panel_model(transform, size_meters, resolution)?;
        let right = model.x_axis.truncate().as_dvec3();
        let down = -model.y_axis.truncate().as_dvec3();
        let normal = right.cross(down);
        let normal_squared = normal.length_squared();
        let direction = ray.direction().as_dvec3();
        let denominator = normal.dot(direction);
        let front_facing = denominator > 0.0;
        if (!double_sided && !front_facing) || denominator.abs() <= 1e-6 * normal_squared.sqrt() {
            return None;
        }
        let origin = ray.origin().as_dvec3() - model.w_axis.truncate().as_dvec3();
        let distance = -origin.dot(normal) / denominator;
        let local = origin + direction * distance;
        let x = local.cross(down).dot(normal) / normal_squared + f64::from(resolution.width) * 0.5;
        let y =
            right.cross(local).dot(normal) / normal_squared + f64::from(resolution.height) * 0.5;
        let (x, y, distance) = (x as f32, y as f32, distance as f32);
        (distance.is_finite()
            && distance >= 0.0
            && x.is_finite()
            && y.is_finite()
            && (!clipped
                || ((0.0..=resolution.width as f32).contains(&x)
                    && (0.0..=resolution.height as f32).contains(&y))))
        .then_some(WorldUiHit {
            x,
            y,
            distance,
            front_facing,
        })
    }
}

pub(crate) fn world_panel_model(
    transform: Mat4,
    size_meters: Vec2,
    resolution: Extent2d,
) -> Option<Mat4> {
    if !size_meters.is_finite()
        || size_meters.min_element() <= 0.0
        || !transform.is_finite()
        || resolution.is_empty()
    {
        return None;
    }
    let scale = Vec3::new(
        size_meters.x / resolution.width as f32,
        size_meters.y / resolution.height as f32,
        1.0,
    );
    Some(transform * Mat4::from_scale(scale))
}

/// The GPU work attributed to one UI surface.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UiFrameWork {
    pub new_buffers: isize,
    pub new_textures: isize,
    pub instance_upload_bytes: u64,
    pub atlas_upload_bytes: u64,
    pub draw_calls: u32,
    pub glyphs: usize,
}

/// The window and frame that presented this surface's current input geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiPresentation {
    pub window: WindowId,
    pub frame_index: u64,
    pub work: UiFrameWork,
}

/// An action emitted by a specific document. `name` identifies a trigger or host data path.
#[derive(Debug, Clone, Message)]
pub struct UiActionEvent {
    pub ui: UiId,
    pub name: Option<String>,
    pub action: UiAction,
}

/// The game UI service, installed as a main-thread ECS resource by the UI plugin.
#[derive(Default)]
pub struct Ui {
    pub(crate) surfaces: Rc<RefCell<BTreeMap<UiId, Surface>>>,
    #[cfg(feature = "wgpu")]
    pub(crate) detached_routes: RefCell<std::collections::BTreeSet<WindowId>>,
    next: u64,
}

impl Ui {
    pub fn mount(&mut self, document: UiDocument, mode: UiSurfaceMode) -> UiId {
        let mut surfaces = self.surfaces.borrow_mut();
        loop {
            self.next = self.next.wrapping_add(1);
            let id = UiId(self.next);
            if let std::collections::btree_map::Entry::Vacant(entry) = surfaces.entry(id) {
                entry.insert(Surface {
                    document,
                    mode,
                    presented: None,
                    #[cfg(feature = "wgpu")]
                    world_presented: BTreeMap::new(),
                    work: UiFrameWork::default(),
                    asset: None,
                    reload_error: None,
                    #[cfg(feature = "wgpu")]
                    pending_patch: None,
                    #[cfg(feature = "wgpu")]
                    routing: Default::default(),
                    #[cfg(feature = "wgpu")]
                    route_owner: None,
                });
                return id;
            }
        }
    }

    pub fn unmount(&mut self, id: UiId) -> Option<UiDocument> {
        let surface = self.surfaces.borrow_mut().remove(&id)?;
        #[cfg(feature = "wgpu")]
        if let Some((window, _)) = surface.route_owner {
            self.detached_routes.get_mut().insert(window);
        }
        Some(surface.document)
    }

    pub fn document(&self, id: UiId) -> Option<Ref<'_, UiDocument>> {
        Ref::filter_map(self.surfaces.borrow(), |surfaces| {
            surfaces.get(&id).map(|surface| &surface.document)
        })
        .ok()
    }

    pub fn document_mut(&mut self, id: UiId) -> Option<RefMut<'_, UiDocument>> {
        RefMut::filter_map(self.surfaces.borrow_mut(), |surfaces| {
            surfaces.get_mut(&id).map(|surface| &mut surface.document)
        })
        .ok()
    }

    pub fn presentation(&self, id: UiId) -> Option<UiPresentation> {
        self.surfaces.borrow().get(&id)?.presented
    }

    pub fn work(&self, id: UiId) -> Option<UiFrameWork> {
        Some(self.surfaces.borrow().get(&id)?.work)
    }

    pub fn reload_error(&self, id: UiId) -> Option<Ref<'_, str>> {
        Ref::filter_map(self.surfaces.borrow(), |surfaces| {
            surfaces.get(&id)?.reload_error.as_deref()
        })
        .ok()
    }

    pub fn set_surface(&mut self, id: UiId, mode: UiSurfaceMode) -> bool {
        let mut surfaces = self.surfaces.borrow_mut();
        let Some(surface) = surfaces.get_mut(&id) else {
            return false;
        };
        if mode != surface.mode {
            #[cfg(feature = "wgpu")]
            if !matches!(mode, UiSurfaceMode::WorldSpace3d { .. })
                || !matches!(surface.mode, UiSurfaceMode::WorldSpace3d { .. })
            {
                surface.world_presented.clear();
            }
            surface.mode = mode;
            surface.presented = None;
        }
        true
    }
}

pub(crate) struct Surface {
    pub(crate) document: UiDocument,
    pub(crate) mode: UiSurfaceMode,
    pub(crate) presented: Option<UiPresentation>,
    #[cfg(feature = "wgpu")]
    pub(crate) world_presented: BTreeMap<WindowId, WorldUiPresentation>,
    pub(crate) work: UiFrameWork,
    pub(crate) asset: Option<crate::mounted_asset::MountedAsset>,
    pub(crate) reload_error: Option<String>,
    #[cfg(feature = "wgpu")]
    pub(crate) pending_patch: Option<crate::mounted_asset::UiBundlePatch>,
    #[cfg(feature = "wgpu")]
    pub(crate) routing: crate::input_route::RouteState,
    #[cfg(feature = "wgpu")]
    pub(crate) route_owner: Option<(WindowId, nara_input::InputSeatId)>,
}

#[cfg(feature = "wgpu")]
pub(crate) struct WorldUiPresentation {
    pub(crate) frame_index: u64,
    pub(crate) layout_revision: u64,
    pub(crate) mode: UiSurfaceMode,
    pub(crate) views: Vec<RenderViewId>,
}

#[cfg(feature = "wgpu")]
impl Surface {
    pub(crate) fn presented_world_mode(&self, ray: PresentedRay3d) -> Option<UiSurfaceMode> {
        self.world_mode_for(ray.window, ray.frame_index, ray.view)
    }

    pub(crate) fn world_mode_for(
        &self,
        window: WindowId,
        frame_index: u64,
        view: RenderViewId,
    ) -> Option<UiSurfaceMode> {
        let presented = self.world_presented.get(&window)?;
        (presented.frame_index == frame_index
            && presented.layout_revision == self.document.prepared_revision()
            && presented.views.contains(&view))
        .then_some(presented.mode)
    }
}
