use std::{
    cell::{Ref, RefCell, RefMut},
    collections::BTreeMap,
    rc::Rc,
};

use fret_core::UiAction;
use nara_asset::Handle;
use nara_core::{Mat4, Vec2};
use nara_ecs::bevy_ecs::{self, message::Message};
use nara_render_core::{Extent2d, RenderImage2d, RenderTarget};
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
        self.surfaces
            .borrow_mut()
            .remove(&id)
            .map(|surface| surface.document)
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
